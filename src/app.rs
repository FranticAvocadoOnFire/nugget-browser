//! GTK3 + WebKitGTK browser shell (blueprint §7.3 v1 scope).
//!
//! Engine note: the buildable WebKitGTK here is the 4.1/GTK3 API
//! (`webkit2gtk-4.1` 2.54.x); the GTK4 `webkitgtk-6.0` Rust bindings are
//! not yet usable (§7.2 Phase-2 migration). The shell/engine boundary is
//! kept clean in `filter_ffi.rs` + this file so that migration stays a
//! Phase-2 engine swap, not a UI rewrite.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use webkit2gtk::{
    DownloadExt, FindControllerExt, HitTestResultExt, LoadEvent, PolicyDecisionType, SettingsExt,
    URIRequestExt, UserContentManagerExt, WebContext, WebContextExt, WebView,
    PolicyDecisionExt, ResponsePolicyDecisionExt,
    WebViewExt,
};

use nugget_browser::adblock::engine::{FilterEngine, ResourceType};
use nugget_browser::adblock::webkit::{compile, CompileOptions, CompileReport};
use nugget_browser::settings::{resolve_input, Config};
use nugget_browser::store::Store;

use crate::dialogs;
use crate::filter_ffi;

// ---------------------------------------------------------------- state ---

pub struct DownloadItem {
    pub id: i64,
    pub filename: String,
    pub state: String,
    pub download: webkit2gtk::Download,
}

pub struct AppState {
    pub config: Rc<RefCell<Config>>,
    pub store: Rc<RefCell<Store>>,
    pub engine: Rc<RefCell<FilterEngine>>,
    pub report: Rc<RefCell<CompileReport>>,
    pub warnings: Rc<RefCell<Vec<String>>>,
    /// Raw WebKitUserContentFilter* (kept alive for process lifetime).
    pub filter_ptr: Cell<*mut webkit2gtk::ffi::WebKitUserContentFilter>,
    pub style_sheets: Rc<RefCell<Vec<webkit2gtk::UserStyleSheet>>>,
    pub default_context: WebContext,
    pub downloads: Rc<RefCell<Vec<DownloadItem>>>,
    /// Strong owners for every open window (signal closures hold only
    /// Weak<WindowState>, so without this the state would be freed as
    /// soon as build_window returns and tab signals would go dead).
    pub windows: Rc<RefCell<Vec<Rc<WindowState>>>>,
}

pub struct TabInner {
    pub webview: WebView,
    pub title_label: gtk::Label,
    pub favicon: gtk::Image,
    pub matched: Cell<usize>,
    pub cosmetic: Cell<usize>,
    pub url: RefCell<String>,
    pub ephemeral: bool,
}

pub struct WindowState {
    pub window: gtk::ApplicationWindow,
    pub notebook: gtk::Notebook,
    pub entry: gtk::Entry,
    pub back_btn: gtk::Button,
    pub fwd_btn: gtk::Button,
    pub reload_btn: gtk::Button,
    pub star_btn: gtk::Button,
    pub shield_btn: gtk::Button,
    pub find_bar: gtk::Box,
    pub find_entry: gtk::Entry,
    pub find_label: gtk::Label,
    pub status_label: gtk::Label,
    pub progress: gtk::ProgressBar,
    pub tabs: RefCell<Vec<Rc<TabInner>>>,
    /// Tracked manually: GtkNotebook::current_page() can still report
    /// None right after append_page/set_current_page during startup.
    pub active_page: Cell<usize>,
    pub ephemeral: bool,
    /// Guards feedback loops when we set toggle/entry state ourselves.
    pub updating: Cell<bool>,
}

impl WindowState {
    pub fn active_tab(&self) -> Option<Rc<TabInner>> {
        let tabs = self.tabs.borrow();
        if tabs.is_empty() {
            return None;
        }
        let page = self.active_page.get().min(tabs.len() - 1);
        tabs.get(page).cloned()
    }
    pub fn active_webview(&self) -> Option<WebView> {
        self.active_tab().map(|t| t.webview.clone())
    }
    pub fn tab_index_of(&self, webview: &WebView) -> Option<usize> {
        let ptr = webview.as_ptr();
        self.tabs
            .borrow()
            .iter()
            .position(|t| t.webview.as_ptr() == ptr)
    }
}

fn is_active_tab(ws: &WindowState, tab: &Rc<TabInner>) -> bool {
    ws.active_tab().map(|t| Rc::ptr_eq(&t, tab)).unwrap_or(false)
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

// ------------------------------------------------------------- filtering ---

pub fn build_state() -> Rc<AppState> {
    let config = Config::load();
    let _ = std::fs::create_dir_all(Config::filters_dir());
    let _ = std::fs::create_dir_all(nugget_browser::settings::cache_root());
    let _ = std::fs::create_dir_all(nugget_browser::settings::data_root());

    let store = Store::open(&Config::db_path()).unwrap_or_else(|e| {
        eprintln!("nugget-browser: cannot open database ({e}); history/bookmarks disabled");
        Store::in_memory().expect("in-memory store")
    });

    let (engine, warnings) = nugget_browser::adblock::load_engine(&config, &Config::filters_dir());
    let state = Rc::new(AppState {
        config: Rc::new(RefCell::new(config)),
        store: Rc::new(RefCell::new(store)),
        engine: Rc::new(RefCell::new(engine)),
        report: Rc::new(RefCell::new(CompileReport::default())),
        warnings: Rc::new(RefCell::new(warnings)),
        filter_ptr: Cell::new(std::ptr::null_mut()),
        style_sheets: Rc::new(RefCell::new(Vec::new())),
        default_context: WebContext::new(),
        downloads: Rc::new(RefCell::new(Vec::new())),
        windows: Rc::new(RefCell::new(Vec::new())),
    });
    rebuild_filter(&state);
    connect_downloads(&state.default_context, state.clone());
    state
}

/// Rebuild engine json -> compiled WebKit filter; re-apply to all tabs of
/// all windows is handled by callers via `apply_filter_to_webview`.
pub fn rebuild_filter(state: &AppState) {
    let cfg = state.config.borrow().clone();
    let (engine, warnings) = nugget_browser::adblock::load_engine(&cfg, &Config::filters_dir());
    let opts = CompileOptions {
        cosmetic_enabled: cfg.cosmetic_enabled,
        ..CompileOptions::default()
    };
    let store_dir = nugget_browser::settings::cache_root().join("filter-store");
    let json_path = nugget_browser::settings::cache_root().join("content-blocker.json");

    // Retry ladder if WebKit rejects the list (rule-cap / regex flavour):
    // full -> half cap -> small cap -> small cap without regex rules.
    let ladder: Vec<(usize, bool)> = vec![
        (60_000, false),
        (30_000, false),
        (10_000, false),
        (10_000, true),
    ];
    let mut last_err = String::new();
    let mut compiled: Option<(*mut webkit2gtk::ffi::WebKitUserContentFilter, CompileReport)> = None;
    for (cap, drop_regex) in ladder {
        let mut o = opts.clone();
        o.max_rules = cap;
        o.drop_regex_rules = drop_regex;
        let (json, report) = compile(&engine, &o);
        if std::fs::write(&json_path, &json).is_err() {
            last_err = format!("cannot write {}", json_path.display());
            continue;
        }
        match filter_ffi::load_or_compile(&json_path, &store_dir) {
            Ok(ptr) => {
                compiled = Some((ptr, report));
                break;
            }
            Err(e) => last_err = e,
        }
    }
    match compiled {
        Some((ptr, report)) => {
            state.filter_ptr.set(ptr);
            *state.report.borrow_mut() = report;
            if !last_err.is_empty() {
                // Succeeded on a retry; note it for the settings page.
                let mut w = state.warnings.borrow_mut();
                w.push(format!("filter list needed fallback compile ({last_err})"));
            }
        }
        None => {
            eprintln!("nugget-browser: adblock compile failed, continuing unblocked: {last_err}");
            state.filter_ptr.set(std::ptr::null_mut());
            *state.report.borrow_mut() = CompileReport::default();
            let mut w = state.warnings.borrow_mut();
            w.push(format!("adblock failed to compile: {last_err}"));
        }
    }
    *state.engine.borrow_mut() = engine;
    *state.warnings.borrow_mut() = warnings;
    rebuild_style_sheets(state);
}

fn rebuild_style_sheets(state: &AppState) {
    // `#$#` / `##sel:style(…)` rules have no WebKit content-blocker
    // action; inject them as user style sheets grouped by domain scope.
    let engine = state.engine.borrow();
    let mut groups: Vec<(Vec<String>, Vec<String>, String)> = Vec::new();
    for rule in &engine.cosmetic {
        if let nugget_browser::adblock::engine::CosmeticKind::Style(css) = &rule.kind {
            if let Some(g) = groups
                .iter_mut()
                .find(|g| g.0 == rule.domains && g.1 == rule.exclusions)
            {
                g.2.push_str(css);
                g.2.push('\n');
            } else {
                groups.push((rule.domains.clone(), rule.exclusions.clone(), format!("{css}\n")));
            }
        }
    }
    let mut sheets = Vec::new();
    for (domains, exclusions, css) in groups {
        let allow: Vec<String> = domains.iter().map(|d| format!("*{d}*")).collect();
        let block: Vec<String> = exclusions.iter().map(|d| format!("*{d}*")).collect();
        let allow_refs: Vec<&str> = allow.iter().map(|s| s.as_str()).collect();
        let block_refs: Vec<&str> = block.iter().map(|s| s.as_str()).collect();
        sheets.push(webkit2gtk::UserStyleSheet::new(
            &css,
            webkit2gtk::UserContentInjectedFrames::AllFrames,
            webkit2gtk::UserStyleLevel::User,
            &allow_refs,
            &block_refs,
        ));
    }
    *state.style_sheets.borrow_mut() = sheets;
}

pub fn apply_filter_to_webview(state: &AppState, webview: &WebView) {
    if let Some(manager) = webview.user_content_manager() {
        manager.remove_all_filters();
        filter_ffi::add_filter_to_manager(&manager, state.filter_ptr.get());
        // Re-add style sheets (remove_all_filters does not touch them,
        // but after a rebuild the set may have changed).
        manager.remove_all_style_sheets();
        for sheet in state.style_sheets.borrow().iter() {
            manager.add_style_sheet(sheet);
        }
    }
}


// -------------------------------------------------------------- downloads ---

fn downloads_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Downloads")
}

fn unique_destination(dir: &std::path::Path, filename: &str) -> PathBuf {
    let _ = std::fs::create_dir_all(dir);
    let mut candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = candidate.file_stem().and_then(|s| s.to_str()).unwrap_or("download").to_string();
    let ext = candidate.extension().and_then(|s| s.to_str()).unwrap_or("").to_string();
    for i in 1..1000 {
        let name = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    candidate
}

fn suggested_filename(download: &webkit2gtk::Download, suggested_uri: &str) -> String {
    if let Some(req) = download.request() {
        if let Some(uri) = req.uri() {
            if let Ok(u) = url::Url::parse(&uri) {
                if let Some(last) = u.path_segments().and_then(|mut s| s.next_back()) {
                    if !last.is_empty() {
                        if let Ok(decoded) = percent_decode(last) {
                            return decoded;
                        }
                    }
                }
            }
        }
    }
    let base = suggested_uri.rsplit('/').next().unwrap_or("download");
    if base.is_empty() {
        "download".to_string()
    } else {
        base.to_string()
    }
}

fn percent_decode(s: &str) -> Result<String, ()> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|_| ())?;
            let v = u8::from_str_radix(hex, 16).map_err(|_| ())?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn connect_downloads(context: &WebContext, state: Rc<AppState>) {
    context.connect_download_started(move |_ctx, download| {
        let state1 = state.clone();
        let dl = download.clone();
        download.connect_decide_destination(move |dl, suggested| {
            let filename = suggested_filename(dl, suggested);
            let dest = unique_destination(&downloads_dir(), &filename);
            let dest_uri = format!("file://{}", dest.display());
            dl.set_destination(&dest_uri);
            let url = dl
                .request()
                .and_then(|r| r.uri())
                .map(|u| u.to_string())
                .unwrap_or_default();
            let id = state1
                .store
                .borrow()
                .record_download(&url, &filename, &dest.display().to_string(), "started");
            state1.downloads.borrow_mut().push(DownloadItem {
                id,
                filename,
                state: "downloading".to_string(),
                download: dl.clone(),
            });
            true
        });

        let state2 = state.clone();
        let dl2 = dl.clone();
        download.connect_finished(move |_| {
            let mut items = state2.downloads.borrow_mut();
            if let Some(item) = items.iter_mut().find(|i| i.download == dl2) {
                item.state = "completed".to_string();
                let path = item
                    .download
                    .destination()
                    .map(|d| d.trim_start_matches("file://").to_string())
                    .unwrap_or_default();
                state2.store.borrow().update_download_state(item.id, "completed", &path);
            }
        });
        let state3 = state.clone();
        let dl3 = dl;
        download.connect_failed(move |_, err| {
            let mut items = state3.downloads.borrow_mut();
            if let Some(item) = items.iter_mut().find(|i| i.download == dl3) {
                item.state = format!("failed: {err}");
                state3.store.borrow().update_download_state(item.id, "failed", "");
            }
        });
    });
}

// ------------------------------------------------------------------ tabs ---

pub fn navigate(state: &AppState, ws: &WindowState, webview: &WebView, url: &str) {
    // Keep the tab's logical URL in sync for internal pages (load_html
    // would otherwise report about:blank in the address bar).
    if url == "about:nugget" || url == "about:config" {
        if let Some(idx) = ws.tab_index_of(webview) {
            if let Some(tab) = ws.tabs.borrow().get(idx).cloned() {
                *tab.url.borrow_mut() = url.to_string();
            }
        }
    }
    if url == "about:nugget" {
        let bookmarks: Vec<(String, String)> = state
            .store
            .borrow()
            .bookmarks()
            .into_iter()
            .map(|b| (b.url, b.title))
            .collect();
        let total = state.report.borrow().total_emitted;
        let html = nugget_browser::new_tab_html(&bookmarks, total);
        webview.load_html(&html, None);
    } else if url == "about:config" {
        webview.load_html(ABOUT_CONFIG_HTML, None);
    } else {
        webview.load_uri(url);
    }
    let _ = ws;
}

const ABOUT_CONFIG_HTML: &str = "<!DOCTYPE html><meta charset=utf-8><title>About Nugget</title>\
<style>body{font-family:system-ui;background:#0b1512;color:#e6f4ee;padding:40px}code{background:#10211a;padding:2px 6px;border-radius:4px}</style>\
<h1>Nugget Browser</h1><p>Settings and filter lists live in <code>~/.config/nugget-browser/config.json</code>.</p>\
<p>Use the &#9776; menu &rarr; Settings &rarr; Privacy &amp; Adblocking to manage lists.</p>";

fn icon_button(name: &str, tooltip: &str) -> gtk::Button {
    let btn = gtk::Button::from_icon_name(Some(name), gtk::IconSize::Button);
    btn.set_tooltip_text(Some(tooltip));
    btn.set_relief(gtk::ReliefStyle::None);
    btn
}

fn refresh_toolbar(state: &AppState, ws: &WindowState) {
    let Some(tab) = ws.active_tab() else { return };
    ws.updating.set(true);
    ws.back_btn.set_sensitive(tab.webview.can_go_back());
    ws.fwd_btn.set_sensitive(tab.webview.can_go_forward());
    let url = tab.url.borrow().clone();
    if !ws.entry.is_focus() {
        ws.entry.set_text(if url == "about:nugget" { "" } else { &url });
    }
    // reload <-> stop icon
    let icon = if tab.webview.is_loading() {
        "process-stop-symbolic"
    } else {
        "view-refresh-symbolic"
    };
    let img = gtk::Image::from_icon_name(Some(icon), gtk::IconSize::Button);
    ws.reload_btn.set_image(Some(&img));
    // bookmark star
    let bookmarked = !url.is_empty()
        && url != "about:nugget"
        && state.store.borrow().is_bookmarked(&url);
    let star = if bookmarked {
        "starred-symbolic"
    } else {
        "non-starred-symbolic"
    };
    let img = gtk::Image::from_icon_name(Some(star), gtk::IconSize::Button);
    ws.star_btn.set_image(Some(&img));
    ws.updating.set(false);
}

fn update_tab_label(tab: &TabInner, title: &str) {
    let display = if title.is_empty() { "New Tab" } else { title };
    tab.title_label.set_text(display);
}

pub fn new_tab(
    state: Rc<AppState>,
    ws: Rc<WindowState>,
    url: Option<&str>,
) -> Rc<TabInner> {
    let manager = webkit2gtk::UserContentManager::new();
    let context = if ws.ephemeral {
        WebContext::new_ephemeral()
    } else {
        state.default_context.clone()
    };
    let webview = WebView::builder()
        .web_context(&context)
        .user_content_manager(&manager)
        .build();
    apply_filter_to_webview(&state, &webview);

    if let Some(settings) = WebViewExt::settings(&webview) {
        let cfg = state.config.borrow();
        settings.set_enable_javascript(cfg.javascript_enabled);
        settings.set_enable_webrtc(cfg.webrtc_enabled);
        settings.set_enable_media_stream(false);
        settings.set_enable_webgl(true);
        settings.set_enable_developer_extras(false);
        // NOTE: HW acceleration (Always/OnDemand) rendered black frames on
        // Mesa/Wayland in testing; software rendering is correct, if slower.
        settings.set_hardware_acceleration_policy(webkit2gtk::HardwareAccelerationPolicy::Never);
    }

    // Favicon + title label widgets for the tab bar.
    let favicon = gtk::Image::from_icon_name(Some("web-browser-symbolic"), gtk::IconSize::Menu);
    let title_label = gtk::Label::new(Some("New Tab"));
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    // width_chars sets the *minimum* allocation; without it an
    // ellipsized label collapses to the width of "..." in the tab bar.
    title_label.set_width_chars(26);
    title_label.set_max_width_chars(26);
    let close_btn = gtk::Button::from_icon_name(Some("window-close-symbolic"), gtk::IconSize::Menu);
    close_btn.set_relief(gtk::ReliefStyle::None);
    close_btn.set_tooltip_text(Some("Close tab"));

    let tab_label_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tab_label_box.pack_start(&favicon, false, false, 0);
    tab_label_box.pack_start(&title_label, false, false, 0);
    tab_label_box.pack_start(&close_btn, false, false, 0);
    tab_label_box.show_all();

    let page_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    page_box.pack_start(&webview, true, true, 0);
    page_box.show_all();

    let tab = Rc::new(TabInner {
        webview: webview.clone(),
        title_label,
        favicon,
        matched: Cell::new(0),
        cosmetic: Cell::new(0),
        url: RefCell::new(String::new()),
        ephemeral: ws.ephemeral,
    });

    // close (x) on the tab label
    {
        let ws_weak = Rc::downgrade(&ws);
        let wv_for_close = webview.clone();
        close_btn.connect_clicked(move |_| {
            if let Some(ws) = ws_weak.upgrade() {
                close_tab_by_webview(&ws, &wv_for_close);
            }
        });
    }

    // NOTE: do not hold the borrow across append_page — it synchronously
    // emits switch-page, whose handler reads the tabs vec.
    ws.tabs.borrow_mut().push(tab.clone());
    let page_num = ws.notebook.append_page(&page_box, Some(&tab_label_box));
    ws.notebook.set_current_page(Some(page_num));
    ws.active_page.set(page_num as usize);

    wire_tab_signals(state.clone(), ws.clone(), tab.clone());
    let _ = page_box;

    let initial = url
        .map(|u| u.to_string())
        .unwrap_or_else(|| state.config.borrow().homepage.clone());
    let resolved = resolve_input(&initial, &state.config.borrow());
    navigate(&state, &ws, &webview, &resolved);

    tab
}

fn close_tab(ws: &WindowState, idx: usize) {
    ws.tabs.borrow_mut().remove(idx);
    ws.notebook.remove_page(Some(idx as u32));
    let len = ws.tabs.borrow().len();
    if len == 0 {
        ws.active_page.set(0);
    } else if ws.active_page.get() >= len {
        ws.active_page.set(len - 1);
    }
    if ws.tabs.borrow().is_empty() {
        ws.window.close();
    } else {
        refresh_toolbar_weak(ws);
    }
}

fn close_tab_by_webview(ws: &WindowState, webview: &WebView) {
    if let Some(idx) = ws.tab_index_of(webview) {
        close_tab(ws, idx);
    }
}

fn refresh_toolbar_weak(ws: &WindowState) {
    // state is not needed except for the bookmark star DB lookup; use a
    // thread-local-free approach: the caller with state should call
    // refresh_toolbar directly. This fallback only fixes navigation buttons.
    let Some(tab) = ws.active_tab() else { return };
    ws.back_btn.set_sensitive(tab.webview.can_go_back());
    ws.fwd_btn.set_sensitive(tab.webview.can_go_forward());
}

fn wire_tab_signals(state: Rc<AppState>, ws: Rc<WindowState>, tab: Rc<TabInner>) {
    let webview = tab.webview.clone();

    // --- load lifecycle ---
    {
        let ws_weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_load_changed(move |wv, event| {
            let (Some(ws), Some(tab)) = (ws_weak.upgrade(), tab_weak.upgrade()) else { return };
            match event {
                LoadEvent::Started => {
                    tab.matched.set(0);
                    if let Some(uri) = wv.uri() {
                        let uri = uri.to_string();
                        // load_html internal pages report about:blank;
                        // keep the logical about:nugget/about:config URL.
                        let logical = tab.url.borrow().clone();
                        if uri != "about:blank"
                            || (logical != "about:nugget" && logical != "about:config")
                        {
                            *tab.url.borrow_mut() = uri;
                        }
                    }
                    ws.progress.pulse();
                    ws.progress.set_visible(true);
                }
                LoadEvent::Committed => {
                    ws.progress.set_visible(true);
                    ws.progress.set_fraction(wv.estimated_load_progress());
                }
                LoadEvent::Redirected | LoadEvent::__Unknown(_) => {}
                LoadEvent::Finished => {
                    ws.progress.set_visible(false);
                    if let Some(uri) = wv.uri() {
                        let uri = uri.to_string();
                        let logical = tab.url.borrow().clone();
                        if uri != "about:blank"
                            || (logical != "about:nugget" && logical != "about:config")
                        {
                            *tab.url.borrow_mut() = uri;
                        }
                    }
                    let title = wv.title().map(|t| t.to_string()).unwrap_or_default();
                    update_tab_label(&tab, &title);
                    let url = tab.url.borrow().clone();
                    let host = host_of(&url);
                    let cosmetic = if host.is_empty() {
                        0
                    } else {
                        state_c.engine.borrow().cosmetic_count_for_host(&host)
                    };
                    tab.cosmetic.set(cosmetic);
                    if !tab.ephemeral
                        && !url.starts_with("about:")
                        && !url.starts_with("data:")
                        && !url.is_empty()
                    {
                        state_c.store.borrow().record_visit(&url, &title);
                    }
                }
                _ => {}
            }
            if is_active_tab(&ws, &tab) {
                refresh_toolbar(&state_c, &ws);
            }
        });
    }

    // --- title / favicon notify ---
    {
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_title_notify(move |wv| {
            if let Some(tab) = tab_weak.upgrade() {
                let title = wv.title().map(|t| t.to_string()).unwrap_or_default();
                if !title.is_empty() {
                    update_tab_label(&tab, &title);
                }
            }
        });
    }
    {
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_favicon_notify(move |wv| {
            if let Some(tab) = tab_weak.upgrade() {
                if let Some(surface) = wv.favicon() {
                    tab.favicon.set_from_surface(Some(&surface));
                    tab.favicon.set_pixel_size(16);
                }
            }
        });
    }

    // --- adblock request accounting (would-be-blocked matches) ---
    {
        let state_c = state.clone();
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_resource_load_started(move |wv, _resource, request| {
            let Some(tab) = tab_weak.upgrade() else { return };
            let Some(req_uri) = request.uri() else { return };
            let page_uri = wv.uri().map(|u| u.to_string()).unwrap_or_default();
            if state_c
                .engine
                .borrow()
                .is_blocked(&req_uri, &page_uri, ResourceType::Other)
            {
                tab.matched.set(tab.matched.get() + 1);
            }
        });
    }

    // --- find controller count reporting ---
    if let Some(fc) = webview.find_controller() {
        let ws_weak = Rc::downgrade(&ws);
        let tab_weak = Rc::downgrade(&tab);
        fc.connect_counted_matches(move |_fc, count| {
            if let (Some(ws), Some(tab)) = (ws_weak.upgrade(), tab_weak.upgrade()) {
                if is_active_tab(&ws, &tab) {
                    ws.find_label.set_text(&format!("{count} matches"));
                }
            }
        });
        let ws_weak = Rc::downgrade(&ws);
        let tab_weak = Rc::downgrade(&tab);
        fc.connect_failed_to_find_text(move |_fc| {
            if let (Some(ws), Some(tab)) = (ws_weak.upgrade(), tab_weak.upgrade()) {
                if is_active_tab(&ws, &tab) {
                    ws.find_label.set_text("Not found");
                }
            }
        });
    }

    // --- hovered link preview ---
    {
        let ws_weak = Rc::downgrade(&ws);
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_mouse_target_changed(move |_wv, hit, _mods| {
            if let (Some(ws), Some(tab)) = (ws_weak.upgrade(), tab_weak.upgrade()) {
                if is_active_tab(&ws, &tab) {
                    let text = hit
                        .link_uri()
                        .map(|u| u.to_string())
                        .unwrap_or_default();
                    ws.status_label.set_text(&text);
                }
            }
        });
    }

    // --- window.open / target=_blank ---
    {
        let ws_weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        webview.connect_create(move |_wv, action| {
            let Some(ws) = ws_weak.upgrade() else { return None };
            let url = action
                .request()
                .and_then(|r| r.uri())
                .map(|u| u.to_string());
            let tab = new_tab(state_c.clone(), ws, url.as_deref());
            Some(tab.webview.clone().upcast::<gtk::Widget>())
        });
    }

    // --- page-initiated close (window.close()) ---
    {
        let ws_weak = Rc::downgrade(&ws);
        let wv_ptr = webview.clone();
        webview.connect_close(move |_| {
            if let Some(ws) = ws_weak.upgrade() {
                close_tab_by_webview(&ws, &wv_ptr);
            }
        });
    }

    // --- TLS errors: deny by default ---
    webview.connect_load_failed_with_tls_errors(|_wv, _event, _uri, _cert| false);

    // --- response policy: hand non-displayable responses to downloads ---
    {
        webview.connect_decide_policy(move |wv, decision, dtype| {
            if dtype == PolicyDecisionType::Response {
                if let Some(resp_decision) = decision
                    .clone()
                    .downcast::<webkit2gtk::ResponsePolicyDecision>()
                    .ok()
                {
                    if let Some(response) = ResponsePolicyDecisionExt::response(&resp_decision) {
                        if let Some(mime) = webkit2gtk::URIResponseExt::mime_type(&response) {
                            let mime = mime.to_string();
                            if !wv.can_show_mime_type(&mime) {
                                resp_decision.download();
                                return true;
                            }
                        }
                    }
                }
            }
            false
        });
    }

    // --- web process crash ---
    {
        let ws_weak = Rc::downgrade(&ws);
        let tab_weak = Rc::downgrade(&tab);
        webview.connect_web_process_terminated(move |wv, _reason| {
            if let (Some(ws), Some(tab)) = (ws_weak.upgrade(), tab_weak.upgrade()) {
                if is_active_tab(&ws, &tab) {
                    ws.status_label.set_text("The web process crashed — reloading…");
                }
                let _ = ws;
                wv.reload();
            }
        });
    }
    let _ = &webview;
}

// ---------------------------------------------------------------- window ---

pub fn build_window(
    app: &gtk::Application,
    state: Rc<AppState>,
    ephemeral: bool,
    initial_urls: &[String],
) -> Rc<WindowState> {
    let window = gtk::ApplicationWindow::new(app);
    window.set_default_size(1280, 820);
    window.set_icon_name(Some("org.greennugget.Browser"));
    let title = if ephemeral {
        "Nugget Browser (Private Window)"
    } else {
        "Nugget Browser"
    };
    window.set_title(title);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    window.add(&root);

    // header bar
    let header = gtk::HeaderBar::new();
    header.set_show_close_button(true);
    header.set_title(Some(title));
    header.style_context().add_class("nugget-header");
    window.set_titlebar(Some(&header));

    let newtab_btn = icon_button("list-add-symbolic", "New tab (Ctrl+T)");
    header.pack_start(&newtab_btn);
    if ephemeral {
        let badge = gtk::Label::new(Some("Private — nothing is saved"));
        badge.style_context().add_class("nugget-private-badge");
        header.pack_start(&badge);
    }
    let menu_btn = icon_button("open-menu-symbolic", "Menu");
    header.pack_end(&menu_btn);

    // navigation toolbar
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    toolbar.style_context().add_class("nugget-toolbar");
    let back_btn = icon_button("go-previous-symbolic", "Back (Alt+Left)");
    let fwd_btn = icon_button("go-next-symbolic", "Forward (Alt+Right)");
    let reload_btn = icon_button("view-refresh-symbolic", "Reload (Ctrl+R)");
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Search or enter an address"));
    entry.style_context().add_class("nugget-url");
    entry.set_hexpand(true);
    let star_btn = icon_button("non-starred-symbolic", "Bookmark this page (Ctrl+D)");
    let shield_btn = icon_button("security-high-symbolic", "Privacy / adblock for this site");
    for w in [&back_btn, &fwd_btn, &reload_btn, &star_btn, &shield_btn] {
        toolbar.pack_start(w, false, false, 0);
    }
    toolbar.pack_start(&entry, true, true, 0);
    root.pack_start(&toolbar, false, false, 0);

    // find bar (hidden until Ctrl+F)
    let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    find_bar.style_context().add_class("nugget-findbar");
    let find_label = gtk::Label::new(Some("Find:"));
    let find_entry = gtk::Entry::new();
    find_entry.set_placeholder_text(Some("Find in page"));
    find_entry.set_hexpand(true);
    let find_prev = icon_button("go-up-symbolic", "Previous match");
    let find_next = icon_button("go-down-symbolic", "Next match");
    let find_close = icon_button("window-close-symbolic", "Close find bar (Esc)");
    let find_count = gtk::Label::new(None);
    find_bar.pack_start(&find_label, false, false, 0);
    find_bar.pack_start(&find_entry, true, true, 0);
    find_bar.pack_start(&find_prev, false, false, 0);
    find_bar.pack_start(&find_next, false, false, 0);
    find_bar.pack_start(&find_count, false, false, 0);
    find_bar.pack_start(&find_close, false, false, 0);
    root.pack_start(&find_bar, false, false, 0);

    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    notebook.set_show_tabs(true);
    notebook.style_context().add_class("nugget-tabs");
    root.pack_start(&notebook, true, true, 0);

    // status bar
    let statusbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    statusbar.style_context().add_class("nugget-statusbar");
    let status_label = gtk::Label::new(None);
    status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status_label.set_hexpand(true);
    status_label.set_xalign(0.0);
    let progress = gtk::ProgressBar::new();
    progress.set_visible(false);
    statusbar.pack_start(&status_label, true, true, 0);
    statusbar.pack_end(&progress, false, false, 0);
    root.pack_start(&statusbar, false, false, 0);

    let ws = Rc::new(WindowState {
        window: window.clone(),
        notebook,
        entry,
        back_btn,
        fwd_btn,
        reload_btn,
        star_btn,
        shield_btn,
        find_bar,
        find_entry,
        find_label: find_count,
        status_label,
        progress,
        tabs: RefCell::new(Vec::new()),
        active_page: Cell::new(0),
        ephemeral,
        updating: Cell::new(false),
    });

    state.windows.borrow_mut().push(ws.clone());

    // ---- toolbar wiring (Weak to avoid Rc cycles through widgets) ----
    {
        let weak = Rc::downgrade(&ws);
        ws.back_btn.connect_clicked(move |_| {
            if let (Some(ws), Some(wv)) = (weak.upgrade(), weak.upgrade().and_then(|w| w.active_webview())) {
                let _ = ws;
                if wv.can_go_back() {
                    wv.go_back();
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        ws.fwd_btn.connect_clicked(move |_| {
            if let Some(wv) = weak.upgrade().and_then(|w| w.active_webview()) {
                if wv.can_go_forward() {
                    wv.go_forward();
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        ws.reload_btn.connect_clicked(move |_| {
            if let Some(wv) = weak.upgrade().and_then(|w| w.active_webview()) {
                if wv.is_loading() {
                    wv.stop_loading();
                } else {
                    wv.reload();
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        ws.entry.connect_activate(move |entry| {
            let text = entry.text().to_string();
            if let Some(ws) = weak.upgrade() {
                if let Some(wv) = ws.active_webview() {
                    let resolved = resolve_input(&text, &state_c.config.borrow());
                    navigate(&state_c, &ws, &wv, &resolved);
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        ws.star_btn.connect_clicked(move |_| {
            let Some(ws) = weak.upgrade() else { return };
            let Some(tab) = ws.active_tab() else { return };
            let url = tab.url.borrow().clone();
            if url.is_empty() || url == "about:nugget" {
                return;
            }
            let title = tab.webview.title().map(|t| t.to_string()).unwrap_or_default();
            let now = state_c.store.borrow().toggle_bookmark(&url, &title);
            ws.status_label.set_text(if now {
                "Bookmark added (Ctrl+D to remove)"
            } else {
                "Bookmark removed"
            });
            refresh_toolbar(&state_c, &ws);
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        newtab_btn.connect_clicked(move |_| {
            if let Some(ws) = weak.upgrade() {
                new_tab(state_c.clone(), ws, None);
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        let menu_btn_c = menu_btn.clone();
        menu_btn.connect_clicked(move |_| {
            if let Some(ws) = weak.upgrade() {
                show_menu_popover_rc(state_c.clone(), ws.clone(), &menu_btn_c);
            }
        });
    }
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        let shield_c = ws.shield_btn.clone();
        ws.shield_btn.connect_clicked(move |_| {
            if let Some(ws) = weak.upgrade() {
                dialogs::show_shield_popover(&state_c, &ws, &shield_c);
            }
        });
    }
    // find wiring
    {
        let weak = Rc::downgrade(&ws);
        let do_search = move |text: &str, ws: &WindowState| {
            if let Some(wv) = ws.active_webview() {
                if let Some(fc) = wv.find_controller() {
                    ws.find_label.set_text("");
                    if text.is_empty() {
                        fc.search_finish();
                    } else {
                        // WEBKIT_FIND_OPTIONS_CASE_INSENSITIVE = 1 << 0
                        fc.search(text, 1, 0);
                    }
                }
            }
        };
        let weak2 = Rc::downgrade(&ws);
        let do_search2 = do_search;
        ws.find_entry.connect_activate(move |entry| {
            if let Some(ws) = weak2.upgrade() {
                do_search2(&entry.text(), &ws);
            }
        });
        let weak3 = Rc::downgrade(&ws);
        find_prev.connect_clicked(move |_| {
            if let Some(ws) = weak3.upgrade() {
                if let Some(fc) = ws.active_webview().and_then(|w| w.find_controller()) {
                    fc.search_previous();
                }
            }
        });
        let weak4 = Rc::downgrade(&ws);
        find_next.connect_clicked(move |_| {
            if let Some(ws) = weak4.upgrade() {
                if let Some(fc) = ws.active_webview().and_then(|w| w.find_controller()) {
                    fc.search_next();
                }
            }
        });
        let weak5 = Rc::downgrade(&ws);
        find_close.connect_clicked(move |_| {
            if let Some(ws) = weak5.upgrade() {
                ws.find_bar.hide();
                if let Some(fc) = ws.active_webview().and_then(|w| w.find_controller()) {
                    fc.search_finish();
                }
                ws.entry.grab_focus();
            }
        });
        let _ = weak;
    }

    // tab switching
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        ws.notebook.connect_switch_page(move |notebook, _page, page_num| {
            // Sync GtkNotebook's own current page tracking is implicit
            // (switch-page fires after the change); pull from tabs vec.
            let _ = notebook;
            if let Some(ws) = weak.upgrade() {
                ws.active_page.set(page_num as usize);
                refresh_toolbar(&state_c, &ws);
                ws.find_bar.hide();
            }
        });
    }

    // keyboard shortcuts
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        ws.window.connect_key_press_event(move |_, event| {
            let keyval = event.keyval();
            let ctrl = event.state().contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let alt = event.state().contains(gtk::gdk::ModifierType::MOD1_MASK);
            // gdk 0.19 has no keysyms constants; unicode covers letters/digits.
            let ch = keyval.to_unicode().unwrap_or('\0');
            let lower = ch.to_ascii_lowercase();
            let Some(ws) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if ctrl {
                match lower {
                    't' => {
                        new_tab(state_c.clone(), ws.clone(), None);
                        return glib::Propagation::Stop;
                    }
                    'w' => {
                        if let Some(tab) = ws.active_tab() {
                            close_tab_by_webview(&ws, &tab.webview.clone());
                        }
                        return glib::Propagation::Stop;
                    }
                    'l' => {
                        ws.entry.grab_focus();
                        ws.entry.select_region(0, -1);
                        return glib::Propagation::Stop;
                    }
                    'r' => {
                        if let Some(wv) = ws.active_webview() {
                            wv.reload();
                        }
                        return glib::Propagation::Stop;
                    }
                    'f' => {
                        ws.find_bar.show_all();
                        ws.find_entry.grab_focus();
                        return glib::Propagation::Stop;
                    }
                    'd' => {
                        ws.star_btn.clicked();
                        return glib::Propagation::Stop;
                    }
                    'j' => {
                        dialogs::show_downloads(&state_c, &ws);
                        return glib::Propagation::Stop;
                    }
                    'h' => {
                        dialogs::show_history(&state_c, &ws);
                        return glib::Propagation::Stop;
                    }
                    '=' | '+' => {
                        zoom_step(state_c.clone(), &ws, 0.1);
                        return glib::Propagation::Stop;
                    }
                    '-' => {
                        zoom_step(state_c.clone(), &ws, -0.1);
                        return glib::Propagation::Stop;
                    }
                    '0' => {
                        if let Some(wv) = ws.active_webview() {
                            wv.set_zoom_level(1.0);
                        }
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            if alt {
                let left = gtk::gdk::keys::Key::from_name("Left");
                let right = gtk::gdk::keys::Key::from_name("Right");
                if keyval == left {
                    ws.back_btn.clicked();
                    return glib::Propagation::Stop;
                }
                if keyval == right {
                    ws.fwd_btn.clicked();
                    return glib::Propagation::Stop;
                }
            }
            if keyval == gtk::gdk::keys::Key::from_name("Escape") && ws.find_bar.is_visible() {
                ws.find_bar.hide();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    // save session on destroy (normal windows only)
    {
        let weak = Rc::downgrade(&ws);
        let state_c = state.clone();
        ws.window.connect_destroy(move |_| {
            if let Some(ws) = weak.upgrade() {
                if !ws.ephemeral && state_c.config.borrow().restore_session {
                    let urls: Vec<String> = ws
                        .tabs
                        .borrow()
                        .iter()
                        .map(|t| t.url.borrow().clone())
                        .filter(|u| !u.is_empty() && !u.starts_with("about:") && !u.starts_with("data:"))
                        .collect();
                    if !urls.is_empty() {
                        if let Ok(text) = serde_json::to_string(&urls) {
                            if let Some(parent) = Config::session_path().parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(Config::session_path(), text);
                        }
                    }
                }
                state_c
                    .windows
                    .borrow_mut()
                    .retain(|w| !Rc::ptr_eq(w, &ws));
            }
        });
    }

    window.show_all();
    ws.find_bar.hide();

    // initial tabs
    if initial_urls.is_empty() {
        new_tab(state.clone(), ws.clone(), None);
    } else {
        for u in initial_urls {
            new_tab(state.clone(), ws.clone(), Some(u));
        }
    }
    ws
}

fn zoom_step(_state: Rc<AppState>, ws: &WindowState, delta: f64) {
    if let Some(wv) = ws.active_webview() {
        let new = (wv.zoom_level() + delta).clamp(0.25, 5.0);
        wv.set_zoom_level(new);
        ws.status_label.set_text(&format!("Zoom {}%", (new * 100.0) as i32));
    }
}

/// RC entry point used by build_window's menu button.
pub fn show_menu_popover_rc(state: Rc<AppState>, ws: Rc<WindowState>, anchor: &gtk::Button) {
    let popover = gtk::Popover::new(Some(anchor));
    popover.set_modal(true);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 2);
    for m in 6..7 {
        let _ = m;
    }
    vbox.set_margin_top(6);
    vbox.set_margin_bottom(6);
    vbox.set_margin_start(6);
    vbox.set_margin_end(6);
    popover.add(&vbox);

    let make = |label: &str, icon_name: &str| -> gtk::Button {
        let btn = gtk::Button::with_label(label);
        btn.set_relief(gtk::ReliefStyle::None);
        btn.set_halign(gtk::Align::Start);
        btn.set_hexpand(true);
        btn.set_image(Some(&gtk::Image::from_icon_name(Some(icon_name), gtk::IconSize::Menu)));
        btn.set_always_show_image(true);
        btn
    };

    let add = |label: &str, icon_name: &str, f: Box<dyn Fn()>| {
        let btn = make(label, icon_name);
        let pop = popover.clone();
        btn.connect_clicked(move |_| {
            pop.popdown();
            f();
        });
        vbox.pack_start(&btn, false, false, 0);
    };

    {
        let s = state.clone();
        let w = ws.clone();
        add("New Tab", "list-add-symbolic", Box::new(move || {
            new_tab(s.clone(), w.clone(), None);
        }));
    }
    {
        let w = ws.clone();
        let app = w.window.application().expect("app");
        let s = state.clone();
        add("New Window", "window-new-symbolic", Box::new(move || {
            build_window(&app, s.clone(), false, &[]);
        }));
    }
    {
        let w = ws.clone();
        let app = w.window.application().expect("app");
        let s = state.clone();
        add("New Private Window", "security-low-symbolic", Box::new(move || {
            build_window(&app, s.clone(), true, &[]);
        }));
    }
    {
        let w = ws.clone();
        add("Reload Page", "view-refresh-symbolic", Box::new(move || {
            if let Some(wv) = w.active_webview() {
                wv.reload();
            }
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Zoom In", "zoom-in-symbolic", Box::new(move || zoom_step(s.clone(), &w, 0.1)));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Zoom Out", "zoom-out-symbolic", Box::new(move || zoom_step(s.clone(), &w, -0.1)));
    }
    {
        let w = ws.clone();
        add("Reset Zoom", "zoom-fit-best-symbolic", Box::new(move || {
            if let Some(wv) = w.active_webview() {
                wv.set_zoom_level(1.0);
            }
        }));
    }
    {
        let w = ws.clone();
        add("Find in Page", "edit-find-symbolic", Box::new(move || {
            w.find_bar.show_all();
            w.find_entry.grab_focus();
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Downloads", "folder-download-symbolic", Box::new(move || {
            dialogs::show_downloads(&s, &w);
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("History", "document-open-recent-symbolic", Box::new(move || {
            dialogs::show_history(&s, &w);
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Bookmarks", "user-bookmark-symbolic", Box::new(move || {
            dialogs::show_bookmarks(&s, &w);
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Settings…", "preferences-system-symbolic", Box::new(move || {
            dialogs::show_settings(&s, &w);
        }));
    }
    {
        let s = state.clone();
        let w = ws.clone();
        add("Adblock / Privacy…", "security-high-symbolic", Box::new(move || {
            dialogs::show_settings(&s, &w);
        }));
    }
    {
        let w = ws.clone();
        add("About Nugget Browser", "dialog-information-symbolic", Box::new(move || {
            dialogs::show_about(&w);
        }));
    }

    popover.show_all();
    popover.popup();
}

// ------------------------------------------------------------------ run ---

fn setup_css() {
    let provider = gtk::CssProvider::new();
    let css = r##"
.nugget-header { background: #0d1a14; }
.nugget-header label { color: #e6f4ee; }
.nugget-toolbar { background: #0d1a14; padding: 3px 6px; }
.nugget-toolbar button { padding: 1px 4px; }
.nugget-url { border-radius: 999px; background: #10211a; color: #e6f4ee;
              border: 1px solid #1f3a30; padding: 2px 10px; font-size: 13px;
              min-height: 20px; }
.nugget-url:focus { border-color: #2fd598; }
.nugget-findbar { background: #10211a; padding: 4px 8px; }
.nugget-statusbar { background: #0d1a14; padding: 2px 10px; }
.nugget-statusbar label { color: #8fb8a6; font-size: 12px; }
.nugget-tabs { background: #0b1512; }
.nugget-tabs > header > tabs > tab { color: #9fd8bf; background: #0d1a14;
  border-radius: 8px 8px 0 0; margin: 2px 1px 0 1px; padding: 4px 8px; }
.nugget-tabs > header > tabs > tab:checked { color: #eafff5; background: #143026;
  box-shadow: inset 0 -2px #2fd598; }
.nugget-tabs > header { background: #0d1a14; }
.nugget-private-badge { background: #143026; color: #2fd598; border-radius: 999px;
  padding: 3px 12px; margin: 4px 0; }
button.suggested-action { background: #0f9d6c; color: white; }
"##;
    let _ = provider.load_from_data(css.as_bytes());
    if let Some(screen) = gtk::gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

pub fn run(cli_urls: Vec<String>, private: bool) {
    // NOTE: GTK (and therefore WebContext/WebView creation) is only
    // initialized once the GtkApplication runs, so all state-building
    // happens inside connect_activate.
    let app = gtk::Application::new(
        Some("org.greennugget.Browser"),
        gio::ApplicationFlags::empty(),
    );
    app.connect_activate(move |app| {
        setup_css();
        let state = build_state();
        let initial: Vec<String> = if !cli_urls.is_empty() {
            cli_urls.clone()
        } else if private {
            Vec::new()
        } else {
            match std::fs::read_to_string(Config::session_path()) {
                Ok(text) if state.config.borrow().restore_session => {
                    serde_json::from_str::<Vec<String>>(&text).unwrap_or_default()
                }
                _ => Vec::new(),
            }
        };
        build_window(app, state, private, &initial);
    });
    // gio::Application::run() would re-parse process argv and reject
    // our own --check-url flag; we parse args in main.rs, so pass a clean argv.
    app.run_with_args(&["nugget-browser"]);
}

/// Headless smoke check: load `url` in a visible window (WebKitGTK needs a
/// display; use Xvfb/Wayland), wait for load-finish, print a JSON report
/// and exit. Exit codes: 0 load finished, 2 timeout/error.
pub fn run_check_url(url: &str) -> i32 {
    // gio::Application::run() would re-parse process argv and reject our
    // --check-url flag; main.rs already parsed it, so pass a clean argv.
    let app = gtk::Application::new(
        Some("org.greennugget.BrowserCheck"),
        gio::ApplicationFlags::NON_UNIQUE,
    );
    let exit_code = Rc::new(Cell::new(2i32));
    let exit_c = exit_code.clone();
    let url_owned = url.to_string();
    app.connect_activate(move |app| {
        setup_css();
        // NOTE: WebContext/WebView creation requires GTK init, which the
        // application only performs once run() starts — build inside
        // activate, not before it.
        let state_c = build_state();
        let requested_c = resolve_input(&url_owned, &state_c.config.borrow());
        let ws = build_window(app, state_c.clone(), false, &[requested_c.clone()]);
        let Some(tab) = ws.active_tab() else {
            eprintln!(
                "no active tab (tabs={}, current_page={:?})",
                ws.tabs.borrow().len(),
                ws.notebook.current_page()
            );
            app.quit();
            return;
        };

        // WebKit propagates document.title asynchronously around
        // load-finish, so poll briefly for the probe title instead of
        // reading it exactly at Finished.
        let finished = Rc::new(Cell::new(false));
        {
            let finished_c = finished.clone();
            tab.webview.connect_load_changed(move |_wv, event| {
                if event == LoadEvent::Finished {
                    finished_c.set(true);
                }
            });
        }
        let app_c = app.clone();
        let exit_c2 = exit_c.clone();
        let state_c2 = state_c.clone();
        let url_c = requested_c.clone();
        let tab_c = tab.clone();
        let attempts = Rc::new(Cell::new(0u32));
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            if !finished.get() {
                return glib::ControlFlow::Continue;
            }
            let title = tab_c
                .webview
                .title()
                .map(|t| t.to_string())
                .unwrap_or_default();
            let n = attempts.get() + 1;
            attempts.set(n);
            let probe_done = title.contains("NUGGETTEST");
            if !probe_done && n < 30 {
                return glib::ControlFlow::Continue;
            }
            let final_uri = tab_c
                .webview
                .uri()
                .map(|u| u.to_string())
                .unwrap_or_default();
            let host = host_of(&final_uri);
            let cosmetic = state_c2.engine.borrow().cosmetic_count_for_host(&host);
            let report = state_c2.report.borrow();
            println!(
                "{{\"check_url\":{},\"final_uri\":{},\"title\":{},\"matched_requests\":{},\"cosmetic_rules_for_host\":{},\"network_rules\":{},\"cosmetic_rules\":{},\"total_emitted\":{}}}",
                serde_json::to_string(&url_c).unwrap(),
                serde_json::to_string(&final_uri).unwrap(),
                serde_json::to_string(&title).unwrap(),
                tab_c.matched.get(),
                cosmetic,
                state_c2.engine.borrow().network.len(),
                state_c2.engine.borrow().cosmetic.len(),
                report.total_emitted,
            );
            exit_c2.set(0);
            let app_q = app_c.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
                app_q.quit();
            });
            glib::ControlFlow::Break
        });
        // watchdog
        let app_w = app.clone();
        let exit_w = exit_c.clone();
        let requested_w = requested_c.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(30), move || {
            if exit_w.get() != 0 {
                println!(
                    "{{\"check_url\":{},\"error\":\"timeout after 30s\"}}",
                    serde_json::to_string(&requested_w).unwrap()
                );
            }
            app_w.quit();
        });
    });
    app.run_with_args(&["nugget-browser"]);
    exit_code.get()
}
