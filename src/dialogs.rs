//! Popovers and modal dialogs: shield panel, history, bookmarks,
//! downloads, settings (incl. filter-list management) and about.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gtk::prelude::*;

use nugget_browser::adblock::update::UpdateResult;
use nugget_browser::adblock::webkit::CompileReport;
use nugget_browser::settings::{resolve_input, Config};
use webkit2gtk::{CookieManagerExt, DownloadExt, SettingsExt, WebContextExt, WebViewExt};

use crate::app::{apply_filter_to_webview, navigate, rebuild_filter, AppState, WindowState};

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

fn make_dialog(title: &str, ws: &WindowState, w: i32, h: i32) -> gtk::Dialog {
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        Some(&ws.window),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("Close", gtk::ResponseType::Close)],
    );
    dialog.set_default_size(w, h);
    dialog.set_icon_name(Some("org.greennugget.Browser"));
    dialog
}

fn clear_listbox(listbox: &gtk::ListBox) {
    for child in listbox.children() {
        listbox.remove(&child);
    }
}

fn info_row(text: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_margin_top(6);
    label.set_margin_bottom(6);
    label.set_margin_start(8);
    label.set_margin_end(8);
    row.add(&label);
    row
}

fn report_line(report: &CompileReport, engine_network: usize, engine_cosmetic: usize) -> String {
    let mut s = format!(
        "Compiled {} rules ({} network blocks, {} cosmetic, {} exceptions) from {} network / {} cosmetic source rules",
        report.total_emitted,
        report.network_emitted,
        report.cosmetic_emitted,
        report.exceptions_emitted,
        engine_network,
        engine_cosmetic,
    );
    if report.dropped_over_cap > 0 {
        s.push_str(&format!(
            "; {} rules dropped over the WebKit rule cap",
            report.dropped_over_cap
        ));
    }
    if report.dropped_regex > 0 {
        s.push_str(&format!("; {} regex rules dropped", report.dropped_regex));
    }
    if report.broadened_rules > 0 {
        s.push_str(&format!(
            "; {} cosmetic rules broadened (WebKit allows one domain condition per trigger)",
            report.broadened_rules
        ));
    }
    s
}

// ---------------------------------------------------------------- shield ---

pub fn show_shield_popover(state: &Rc<AppState>, ws: &Rc<WindowState>, anchor: &gtk::Button) {
    let popover = gtk::Popover::new(Some(anchor));
    popover.set_modal(true);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    vbox.set_margin_top(10);
    vbox.set_margin_bottom(10);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.set_size_request(330, -1);
    popover.add(&vbox);

    let active = ws.active_tab();
    let (url, matched, cosmetic_n, host) = match &active {
        Some(tab) => {
            let url = tab.url.borrow().clone();
            let host = host_of(&url);
            let cosmetic = if host.is_empty() {
                0
            } else {
                state.engine.borrow().cosmetic_count_for_host(&host)
            };
            (url, tab.matched.get(), cosmetic, host)
        }
        None => (String::new(), 0, 0, String::new()),
    };

    let heading = gtk::Label::new(Some(if host.is_empty() {
        "No site loaded"
    } else {
        &host
    }));
    heading.set_halign(gtk::Align::Start);
    heading.style_context().add_class("title-3");
    vbox.pack_start(&heading, false, false, 0);

    if host.is_empty() || url.starts_with("about:") {
        let l = gtk::Label::new(Some("Open a web page to see its privacy status."));
        l.set_halign(gtk::Align::Start);
        vbox.pack_start(&l, false, false, 0);
    } else {
        let allowed = state.config.borrow().is_site_allowed(&host);
        let switch_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let switch = gtk::Switch::new();
        switch.set_active(!allowed);
        let switch_label = gtk::Label::new(Some("Block ads & trackers on this site"));
        switch_label.set_hexpand(true);
        switch_label.set_xalign(0.0);
        switch_row.pack_start(&switch_label, true, true, 0);
        switch_row.pack_end(&switch, false, false, 0);
        vbox.pack_start(&switch_row, false, false, 0);

        let stats = gtk::Label::new(Some(&format!(
            "Requests matching filter rules on this page: {matched}\nCosmetic (ad-slot hiding) rules for this site: {cosmetic_n}"
        )));
        stats.set_halign(gtk::Align::Start);
        vbox.pack_start(&stats, false, false, 0);

        let state_c = state.clone();
        let ws_c = ws.clone();
        let host_c = host.clone();
        switch.connect_state_set(move |_sw, new_state| {
            let block = new_state;
            {
                let mut cfg = state_c.config.borrow_mut();
                cfg.set_site_allowed(&host_c, !block);
                cfg.save();
            }
            rebuild_filter(&state_c);
            if let Some(tab) = ws_c.active_tab() {
                apply_filter_to_webview(&state_c, &tab.webview);
                tab.webview.reload();
            }
            glib::Propagation::Proceed
        });
    }

    let report = state.report.borrow().clone();
    let (n_net, n_cos) = {
        let e = state.engine.borrow();
        (e.network.len(), e.cosmetic.len())
    };
    let summary = gtk::Label::new(Some(&report_line(&report, n_net, n_cos)));
    summary.set_halign(gtk::Align::Start);
    summary.set_line_wrap(true);
    summary.set_max_width_chars(42);
    vbox.pack_start(&summary, false, false, 0);

    let note = gtk::Label::new(Some(
        "Counters reflect requests matching filter rules; WebKit’s content blocker also stops loads that never surface to the page.",
    ));
    note.set_halign(gtk::Align::Start);
    note.set_line_wrap(true);
    note.set_max_width_chars(42);
    note.style_context().add_class("dim-label");
    vbox.pack_start(&note, false, false, 0);

    let settings_btn = gtk::Button::with_label("Privacy & adblock settings…");
    settings_btn.set_halign(gtk::Align::Start);
    let state_s = state.clone();
    let ws_s = ws.clone();
    let pop_s = popover.clone();
    settings_btn.connect_clicked(move |_| {
        pop_s.popdown();
        show_settings(&state_s, &ws_s);
    });
    vbox.pack_start(&settings_btn, false, false, 0);

    popover.show_all();
    popover.popup();
}

// -------------------------------------------------------------- downloads ---

pub fn show_downloads(state: &Rc<AppState>, ws: &Rc<WindowState>) {
    let dialog = make_dialog("Downloads", ws, 640, 420);
    let content = dialog.content_area().clone();
    let listbox = gtk::ListBox::new();
    listbox.set_selection_mode(gtk::SelectionMode::None);
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.add(&listbox);
    scroll.set_vexpand(true);
    content.pack_start(&scroll, true, true, 0);

    let state_dl = state.clone();
    let fill = move |listbox: &gtk::ListBox| {
        clear_listbox(listbox);
        let mut any = false;
        // Live downloads first (with Cancel).
        for item in state_dl.downloads.borrow().iter() {
            any = true;
            let row = gtk::ListBoxRow::new();
            let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            hbox.set_margin_top(6);
            hbox.set_margin_bottom(6);
            hbox.set_margin_start(8);
            hbox.set_margin_end(8);
            let label = gtk::Label::new(Some(&format!("{} — {}", item.filename, item.state)));
            label.set_hexpand(true);
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let cancel = gtk::Button::from_icon_name(Some("process-stop-symbolic"), gtk::IconSize::Menu);
            cancel.set_relief(gtk::ReliefStyle::None);
            cancel.set_tooltip_text(Some("Cancel download"));
            let dl = item.download.clone();
            cancel.connect_clicked(move |_| {
                dl.cancel();
            });
            hbox.pack_start(&label, true, true, 0);
            hbox.pack_end(&cancel, false, false, 0);
            row.add(&hbox);
            listbox.add(&row);
        }
        for d in state_dl.store.borrow().downloads() {
            // Skip duplicates already shown live with the same path/state.
            let shown = state_dl
                .downloads
                .borrow()
                .iter()
                .any(|i| i.filename == d.filename && !d.path.is_empty());
            if shown {
                continue;
            }
            any = true;
            let text = if d.path.is_empty() {
                format!("{} — {}", d.filename, d.state)
            } else {
                format!("{} — {} ({})", d.filename, d.state, d.path)
            };
            listbox.add(&info_row(&text));
        }
        if !any {
            listbox.add(&info_row("No downloads yet. Files you download go to ~/Downloads."));
        }
        listbox.show_all();
    };
    fill(&listbox);

    let refresh = gtk::Button::with_label("Refresh");
    let listbox_c = listbox.clone();
    let fill_rc = Rc::new(fill);
    let fill_r = fill_rc.clone();
    refresh.connect_clicked(move |_| fill_r(&listbox_c));
    content.pack_start(&refresh, false, false, 0);

    dialog.show_all();
    let _ = dialog.run();
    unsafe { dialog.destroy() };
}

// ---------------------------------------------------------------- history ---

pub fn show_history(state: &Rc<AppState>, ws: &Rc<WindowState>) {
    let dialog = make_dialog("History", ws, 700, 460);
    let content = dialog.content_area().clone();
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search history"));
    content.pack_start(&search, false, false, 0);
    let listbox = gtk::ListBox::new();
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.add(&listbox);
    scroll.set_vexpand(true);
    content.pack_start(&scroll, true, true, 0);

    let state_h = state.clone();
    let fill = move |listbox: &gtk::ListBox, query: &str| {
        clear_listbox(listbox);
        let entries = state_h.store.borrow().search_history(query, 300);
        if entries.is_empty() {
            listbox.add(&info_row("No history matches."));
        } else {
            for e in entries {
                let title = if e.title.is_empty() { e.url.clone() } else { e.title.clone() };
                let row = gtk::ListBoxRow::new();
                row.set_widget_name(&e.url);
                let label = gtk::Label::new(Some(&format!("{title}\n{}", e.url)));
                label.set_xalign(0.0);
                label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                label.set_margin_top(4);
                label.set_margin_bottom(4);
                label.set_margin_start(8);
                label.set_margin_end(8);
                row.add(&label);
                listbox.add(&row);
            }
        }
        listbox.show_all();
    };
    fill(&listbox, "");

    let chosen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    {
        let chosen_c = chosen.clone();
        let dialog_c = dialog.clone();
        listbox.connect_row_activated(move |_lb, row| {
            *chosen_c.borrow_mut() = Some(row.widget_name().to_string());
            dialog_c.response(gtk::ResponseType::Accept);
        });
    }
    {
        let listbox_c = listbox.clone();
        let fill_c = fill;
        search.connect_search_changed(move |entry| {
            let q = entry.text().to_string();
            fill_c(&listbox_c, &q);
        });
    }
    let clear_btn = gtk::Button::with_label("Clear history");
    {
        let listbox_c = listbox.clone();
        let state_h2 = state.clone();
        clear_btn.connect_clicked(move |_| {
            state_h2.store.borrow().clear_history();
            clear_listbox(&listbox_c);
            listbox_c.add(&info_row("History cleared."));
            listbox_c.show_all();
        });
    }
    content.pack_start(&clear_btn, false, false, 0);

    dialog.show_all();
    let resp = dialog.run();
    unsafe { dialog.destroy() };
    if resp == gtk::ResponseType::Accept {
        if let Some(url) = chosen.borrow().clone().filter(|u| !u.is_empty()) {
            if let Some(wv) = ws.active_webview() {
                navigate(state, ws, &wv, &url);
            }
        }
    }
}

// -------------------------------------------------------------- bookmarks ---

pub fn show_bookmarks(state: &Rc<AppState>, ws: &Rc<WindowState>) {
    let dialog = make_dialog("Bookmarks", ws, 700, 460);
    let content = dialog.content_area().clone();
    let listbox = gtk::ListBox::new();
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.add(&listbox);
    scroll.set_vexpand(true);
    content.pack_start(&scroll, true, true, 0);

    fill_bookmarks_box(&listbox, state);

    let chosen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    {
        let chosen_c = chosen.clone();
        let dialog_c = dialog.clone();
        listbox.connect_row_activated(move |_lb, row| {
            *chosen_c.borrow_mut() = Some(row.widget_name().to_string());
            dialog_c.response(gtk::ResponseType::Accept);
        });
    }
    let export_btn = gtk::Button::with_label("Export bookmarks (.html)…");
    {
        let ws_c = ws.clone();
        let state_e = state.clone();
        export_btn.connect_clicked(move |_| {
            export_bookmarks_dialog(&state_e, &ws_c);
        });
    }
    content.pack_start(&export_btn, false, false, 0);

    dialog.show_all();
    let resp = dialog.run();
    unsafe { dialog.destroy() };
    if resp == gtk::ResponseType::Accept {
        if let Some(url) = chosen.borrow().clone().filter(|u| !u.is_empty()) {
            if let Some(wv) = ws.active_webview() {
                navigate(state, ws, &wv, &url);
            }
        }
    }
}


fn fill_bookmarks_box(listbox: &gtk::ListBox, state: &Rc<AppState>) {
    clear_listbox(listbox);
    let bookmarks = state.store.borrow().bookmarks();
    if bookmarks.is_empty() {
        listbox.add(&info_row("No bookmarks yet — press Ctrl+D on a page."));
    } else {
        for b in bookmarks {
            let row = gtk::ListBoxRow::new();
            row.set_widget_name(&b.url);
            let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            hbox.set_margin_top(4);
            hbox.set_margin_bottom(4);
            hbox.set_margin_start(8);
            hbox.set_margin_end(8);
            let title = if b.title.is_empty() { b.url.clone() } else { b.title.clone() };
            let label = gtk::Label::new(Some(&format!("{title}\n{}", b.url)));
            label.set_hexpand(true);
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let remove = gtk::Button::from_icon_name(Some("edit-delete-symbolic"), gtk::IconSize::Menu);
            remove.set_relief(gtk::ReliefStyle::None);
            remove.set_tooltip_text(Some("Remove bookmark"));
            {
                let lb = listbox.clone();
                let st = state.clone();
                let url = b.url.clone();
                remove.connect_clicked(move |_| {
                    st.store.borrow().remove_bookmark(&url);
                    fill_bookmarks_box(&lb, &st);
                });
            }
            hbox.pack_start(&label, true, true, 0);
            hbox.pack_end(&remove, false, false, 0);
            row.add(&hbox);
            listbox.add(&row);
        }
    }
    listbox.show_all();
}

fn export_bookmarks_dialog(state: &Rc<AppState>, ws: &WindowState) {
    let dialog = gtk::FileChooserDialog::new(
        Some("Export bookmarks"),
        Some(&ws.window),
        gtk::FileChooserAction::Save,
    );
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Export", gtk::ResponseType::Accept);
    dialog.set_current_name("nugget-bookmarks.html");
    dialog.show_all();
    let resp = dialog.run();
    if resp == gtk::ResponseType::Accept {
        if let Some(file) = dialog.file() {
            if let Some(path) = file.path() {
                let html = state.store.borrow().export_bookmarks_html();
                let _ = std::fs::write(&path, html);
                ws.status_label.set_text(&format!("Bookmarks exported to {}", path.display()));
            }
        }
    }
    unsafe { dialog.destroy() };
}

// --------------------------------------------------------------- settings ---

pub fn show_settings(state: &Rc<AppState>, ws: &Rc<WindowState>) {
    let dialog = make_dialog("Nugget Browser Settings", ws, 680, 560);
    let content = dialog.content_area().clone();
    let notebook = gtk::Notebook::new();
    content.pack_start(&notebook, true, true, 0);

    let cfg = state.config.borrow().clone();
    let dirty = Rc::new(Cell::new(false));

    // --- General page ---
    let general = gtk::Box::new(gtk::Orientation::Vertical, 10);
    general.set_margin_top(12);
    general.set_margin_bottom(12);
    general.set_margin_start(12);
    general.set_margin_end(12);
    let hp_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    hp_row.pack_start(&gtk::Label::new(Some("Homepage:")), false, false, 0);
    let homepage_entry = gtk::Entry::new();
    homepage_entry.set_text(&cfg.homepage);
    homepage_entry.set_hexpand(true);
    hp_row.pack_start(&homepage_entry, true, true, 0);
    general.pack_start(&hp_row, false, false, 0);

    let se_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    se_row.pack_start(&gtk::Label::new(Some("Search engine:")), false, false, 0);
    let search_combo = gtk::ComboBoxText::new();
    for (id, label) in [
        ("duckduckgo", "DuckDuckGo (privacy)"),
        ("startpage", "Startpage"),
        ("brave", "Brave Search"),
        ("google", "Google"),
        ("bing", "Bing"),
    ] {
        search_combo.append(Some(id), label);
    }
    search_combo.set_active_id(Some(&cfg.search_engine));
    se_row.pack_start(&search_combo, true, true, 0);
    general.pack_start(&se_row, false, false, 0);

    let restore_check = gtk::CheckButton::with_label("Restore previous session on startup");
    restore_check.set_active(cfg.restore_session);
    general.pack_start(&restore_check, false, false, 0);
    let js_check = gtk::CheckButton::with_label("Enable JavaScript");
    js_check.set_active(cfg.javascript_enabled);
    general.pack_start(&js_check, false, false, 0);
    let webrtc_check = gtk::CheckButton::with_label("Enable WebRTC (may expose local IP; off by default)");
    webrtc_check.set_active(cfg.webrtc_enabled);
    general.pack_start(&webrtc_check, false, false, 0);
    notebook.append_page(&general, Some(&gtk::Label::new(Some("General"))));

    // --- Privacy & Adblocking page ---
    let privacy = gtk::Box::new(gtk::Orientation::Vertical, 8);
    privacy.set_margin_top(12);
    privacy.set_margin_bottom(12);
    privacy.set_margin_start(12);
    privacy.set_margin_end(12);

    let lists_label = gtk::Label::new(Some("Filter lists (built-in fallback list is always on):"));
    lists_label.set_halign(gtk::Align::Start);
    privacy.pack_start(&lists_label, false, false, 0);

    let lists_box = gtk::ListBox::new();
    lists_box.set_selection_mode(gtk::SelectionMode::None);
    let lists_scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    lists_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    lists_scroll.set_min_content_height(120);
    lists_scroll.add(&lists_box);
    privacy.pack_start(&lists_scroll, true, true, 0);

    let counts_label = gtk::Label::new(None);
    counts_label.set_halign(gtk::Align::Start);
    counts_label.set_line_wrap(true);
    counts_label.set_max_width_chars(80);
    privacy.pack_start(&counts_label, false, false, 0);
    let refresh_counts = {
        let counts_label_c = counts_label.clone();
        let state_c = state.clone();
        move || {
            let report = state_c.report.borrow().clone();
            let (n_net, n_cos, warnings) = {
                let e = state_c.engine.borrow();
                let w = state_c.warnings.borrow().clone();
                (e.network.len(), e.cosmetic.len(), w)
            };
            let mut text = report_line(&report, n_net, n_cos);
            if let Some(last) = state_c.config.borrow().last_filter_update.clone() {
                text.push_str(&format!("\nLists last updated: unix {last}"));
            }
            for w in &warnings {
                text.push_str(&format!("\nwarning: {w}"));
            }
            counts_label_c.set_text(&text);
        }
    };
    refresh_counts();

    let update_status = gtk::Label::new(None);
    update_status.set_halign(gtk::Align::Start);
    update_status.set_line_wrap(true);
    update_status.set_max_width_chars(80);
    privacy.pack_start(&update_status, false, false, 0);

    let fill_lists: Rc<dyn Fn()> = {
        let lists_box_c = lists_box.clone();
        let state_c = state.clone();
        let dirty_c = dirty.clone();
        Rc::new(move || fill_lists_box(&lists_box_c, &state_c, &dirty_c))
    };
    fill_lists();

    let add_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let add_entry = gtk::Entry::new();
    add_entry.set_placeholder_text(Some("Add list URL (https://…) or local path (/home/…/list.txt)"));
    add_entry.set_hexpand(true);
    let add_btn = gtk::Button::with_label("Add list");
    add_row.pack_start(&add_entry, true, true, 0);
    add_row.pack_end(&add_btn, false, false, 0);
    privacy.pack_start(&add_row, false, false, 0);
    {
        let state_c = state.clone();
        let dirty_c = dirty.clone();
        let fill_c = fill_lists.clone();
        let entry_c = add_entry.clone();
        add_btn.connect_clicked(move |_| {
            let url = entry_c.text().to_string();
            let url = url.trim().to_string();
            if url.is_empty() {
                return;
            }
            let name = default_list_name(&url);
            {
                let mut cfg = state_c.config.borrow_mut();
                cfg.filter_lists.push(nugget_browser::settings::FilterListConfig {
                    name,
                    url,
                    enabled: true,
                });
                cfg.save();
            }
            dirty_c.set(true);
            entry_c.set_text("");
            fill_c();
        });
    }

    let update_btn = gtk::Button::with_label("Update filter lists now");
    privacy.pack_start(&update_btn, false, false, 0);
    {
        let state_c = state.clone();
        let ws_c = ws.clone();
        let dirty_c = dirty.clone();
        let counts_c = counts_label.clone();
        let refresh_counts_c = refresh_counts.clone();
        let update_status_outer = update_status.clone();
        update_btn.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            update_status_outer.set_text("Downloading filter lists…");
            let cfg = state_c.config.borrow().clone();
            let dir = Config::filters_dir();
            let result_slot: Arc<Mutex<Option<Vec<UpdateResult>>>> = Arc::new(Mutex::new(None));
            let slot_thread = result_slot.clone();
            std::thread::spawn(move || {
                let results = nugget_browser::adblock::update::update_all(&cfg, &dir);
                if let Ok(mut guard) = slot_thread.lock() {
                    *guard = Some(results);
                }
            });
            let btn_c = btn.clone();
            let update_status_inner = update_status_outer.clone();
            let state_c2 = state_c.clone();
            let ws_c2 = ws_c.clone();
            let dirty_c2 = dirty_c.clone();
            let counts_c2 = counts_c.clone();
            let refresh2 = refresh_counts_c.clone();
            // Poll from the main loop (gtk-rs 0.22 timeout_add uses bools
            // via ControlFlow in newer glib; handled by the helper below).
            crate::dialogs::poll_update(
                result_slot,
                move |results| {
                    let mut lines = Vec::new();
                    let mut any_ok = false;
                    for r in &results {
                        any_ok |= r.ok;
                        lines.push(format!("{} {} — {}", if r.ok { "ok" } else { "FAIL" }, r.name, r.message));
                    }
                    if any_ok {
                        let mut cfg = state_c2.config.borrow_mut();
                        cfg.last_filter_update =
                            Some(nugget_browser::settings::now_rfc3339ish());
                        cfg.save();
                    }
                    rebuild_filter(&state_c2);
                    apply_to_window(&state_c2, &ws_c2);
                    dirty_c2.set(false);
                    update_status_inner.set_text(&lines.join("\n"));
                    counts_c2.set_text("");
                    refresh2();
                    btn_c.set_sensitive(true);
                },
            );
        });
    }

    let cosmetic_check = gtk::CheckButton::with_label("Cosmetic filtering (hide ad slots such as .ad-slot)");
    cosmetic_check.set_active(cfg.cosmetic_enabled);
    {
        let state_c = state.clone();
        let dirty_c = dirty.clone();
        cosmetic_check.connect_toggled(move |c| {
            let mut cfg = state_c.config.borrow_mut();
            cfg.cosmetic_enabled = c.is_active();
            cfg.save();
            dirty_c.set(true);
        });
    }
    privacy.pack_start(&cosmetic_check, false, false, 0);

    let exc_label = gtk::Label::new(None);
    exc_label.set_halign(gtk::Align::Start);
    {
        let n = state.config.borrow().site_exceptions.len();
        exc_label.set_text(&format!("Sites allow-listed from the shield panel: {n}"));
    }
    privacy.pack_start(&exc_label, false, false, 0);
    let clear_exc = gtk::Button::with_label("Clear site allow-list");
    {
        let state_c = state.clone();
        let dirty_c = dirty.clone();
        let exc_label_c = exc_label.clone();
        clear_exc.connect_clicked(move |_| {
            {
                let mut cfg = state_c.config.borrow_mut();
                cfg.site_exceptions.clear();
                cfg.save();
            }
            dirty_c.set(true);
            exc_label_c.set_text("Sites allow-listed from the shield panel: 0");
        });
    }
    privacy.pack_start(&clear_exc, false, false, 0);

    let danger_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let clear_history_btn = gtk::Button::with_label("Clear history");
    let clear_data_btn = gtk::Button::with_label("Clear cache & cookies");
    danger_row.pack_start(&clear_history_btn, false, false, 0);
    danger_row.pack_start(&clear_data_btn, false, false, 0);
    privacy.pack_start(&danger_row, false, false, 0);
    {
        let state_c = state.clone();
        let status_c = update_status.clone();
        clear_history_btn.connect_clicked(move |_| {
            state_c.store.borrow().clear_history();
            status_c.set_text("History cleared.");
        });
    }
    {
        let state_c = state.clone();
        let status_c = update_status.clone();
        clear_data_btn.connect_clicked(move |_| {
            state_c.default_context.clear_cache();
            if let Some(cookies) = state_c.default_context.cookie_manager() {
                cookies.delete_all_cookies();
            }
            status_c.set_text("Cache and cookies for the default profile cleared.");
        });
    }

    notebook.append_page(&privacy, Some(&gtk::Label::new(Some("Privacy & Adblocking"))));

    // --- About page ---
    let about = gtk::Box::new(gtk::Orientation::Vertical, 8);
    about.set_margin_top(12);
    about.set_margin_bottom(12);
    about.set_margin_start(12);
    about.set_margin_end(12);
    let (major, minor, micro) = unsafe {
        (
            webkit2gtk::ffi::webkit_get_major_version(),
            webkit2gtk::ffi::webkit_get_minor_version(),
            webkit2gtk::ffi::webkit_get_micro_version(),
        )
    };
    for text in [
        format!("Nugget Browser {}", nugget_browser::VERSION),
        format!("Rendering engine: WebKitGTK {major}.{minor}.{micro} (system webkit2gtk-4.1; GTK3 shell — GTK4/WebKitGTK 6.0 is the Phase-2 migration, blueprint §7)"),
        "Adblocking: built-in EasyList/uBlock-compatible filter engine, compiled to WebKit content-blocker rules. Lists: EasyList, EasyPrivacy, uBlock filters (downloads) + a small bundled fallback that is always on.".to_string(),
        "This is GreenNugget's own browser shell on WebKitGTK (§7) — not a new rendering engine. Firefox remains the ISO fallback until this shell passes the §7.4 acceptance bar.".to_string(),
        "Data: ~/.config/nugget-browser (settings + filter lists), ~/.local/share/nugget-browser (history/bookmarks SQLite), ~/.cache/nugget-browser (compiled blocker).".to_string(),
    ] {
        let l = gtk::Label::new(Some(&text));
        l.set_halign(gtk::Align::Start);
        l.set_line_wrap(true);
        l.set_max_width_chars(85);
        about.pack_start(&l, false, false, 0);
    }
    notebook.append_page(&about, Some(&gtk::Label::new(Some("About"))));

    dialog.show_all();
    let _ = dialog.run();

    // Apply General-page widgets after close, then rebuild if needed.
    {
        let mut cfg = state.config.borrow_mut();
        cfg.homepage = homepage_entry.text().to_string();
        if let Some(id) = search_combo.active_id() {
            cfg.search_engine = id.to_string();
        }
        cfg.restore_session = restore_check.is_active();
        let js = js_check.is_active();
        cfg.javascript_enabled = js;
        cfg.webrtc_enabled = webrtc_check.is_active();
        cfg.save();
        drop(cfg);

        // Apply JS/WebRTC to live tabs immediately.
        for tab in ws.tabs.borrow().iter() {
            if let Some(settings) = webkit2gtk::WebViewExt::settings(&tab.webview) {
                settings.set_enable_javascript(js);
                settings.set_enable_webrtc(state.config.borrow().webrtc_enabled);
            }
        }
    }
    if dirty.get() {
        rebuild_filter(state);
        apply_to_window(state, ws);
        if let Some(wv) = ws.active_webview() {
            wv.reload();
        }
    }
    unsafe { dialog.destroy() };
}


fn fill_lists_box(lists_box: &gtk::ListBox, state: &Rc<AppState>, dirty: &Rc<Cell<bool>>) {
    clear_listbox(lists_box);
    let lists = state.config.borrow().filter_lists.clone();
    for (idx, list) in lists.iter().enumerate() {
        let row = gtk::ListBoxRow::new();
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        hbox.set_margin_top(4);
        hbox.set_margin_bottom(4);
        hbox.set_margin_start(8);
        hbox.set_margin_end(8);
        let check = gtk::CheckButton::with_label(&list.name);
        check.set_active(list.enabled);
        let url_label = gtk::Label::new(Some(&list.url));
        url_label.set_hexpand(true);
        url_label.set_xalign(0.0);
        url_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        url_label.style_context().add_class("dim-label");
        let remove = gtk::Button::from_icon_name(Some("edit-delete-symbolic"), gtk::IconSize::Menu);
        remove.set_relief(gtk::ReliefStyle::None);
        remove.set_tooltip_text(Some("Remove this list"));
        {
            let state_c = state.clone();
            let dirty_c = dirty.clone();
            check.connect_toggled(move |c| {
                let mut cfg = state_c.config.borrow_mut();
                if let Some(l) = cfg.filter_lists.get_mut(idx) {
                    l.enabled = c.is_active();
                }
                cfg.save();
                dirty_c.set(true);
            });
        }
        {
            let state_c = state.clone();
            let dirty_c = dirty.clone();
            let lb = lists_box.clone();
            remove.connect_clicked(move |_| {
                {
                    let mut cfg = state_c.config.borrow_mut();
                    if idx < cfg.filter_lists.len() {
                        cfg.filter_lists.remove(idx);
                    }
                    cfg.save();
                }
                dirty_c.set(true);
                fill_lists_box(&lb, &state_c, &dirty_c);
            });
        }
        hbox.pack_start(&check, false, false, 0);
        hbox.pack_start(&url_label, true, true, 0);
        hbox.pack_end(&remove, false, false, 0);
        row.add(&hbox);
        lists_box.add(&row);
    }
    lists_box.show_all();
}

fn apply_to_window(state: &Rc<AppState>, ws: &Rc<WindowState>) {
    // Apply to every open window, not just the one hosting the dialog.
    let mut covered = false;
    for window in state.windows.borrow().iter() {
        if Rc::ptr_eq(window, ws) {
            covered = true;
        }
        for tab in window.tabs.borrow().iter() {
            apply_filter_to_webview(state, &tab.webview);
        }
    }
    if !covered {
        for tab in ws.tabs.borrow().iter() {
            apply_filter_to_webview(state, &tab.webview);
        }
    }
}

fn default_list_name(url: &str) -> String {
    if let Ok(u) = url::Url::parse(url) {
        if let Some(host) = u.host_str() {
            return host.to_string();
        }
    }
    std::path::Path::new(url)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Custom list")
        .to_string()
}

/// Poll a background update thread's result slot from the main loop.
pub fn poll_update<F>(slot: Arc<Mutex<Option<Vec<UpdateResult>>>>, on_done: F)
where
    F: FnOnce(Vec<UpdateResult>) + 'static,
{
    let slot_c = slot.clone();
    let wrapper: Rc<RefCell<Option<F>>> = Rc::new(RefCell::new(Some(on_done)));
    glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
        let result = slot_c.lock().ok().and_then(|mut g| g.take());
        match result {
            Some(results) => {
                if let Some(f) = wrapper.borrow_mut().take() {
                    f(results);
                }
                glib::ControlFlow::Break
            }
            None => glib::ControlFlow::Continue,
        }
    });
}

pub fn show_about(ws: &WindowState) {
    let (major, minor, micro) = unsafe {
        (
            webkit2gtk::ffi::webkit_get_major_version(),
            webkit2gtk::ffi::webkit_get_minor_version(),
            webkit2gtk::ffi::webkit_get_micro_version(),
        )
    };
    let dialog = gtk::MessageDialog::new(
        Some(&ws.window),
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Info,
        gtk::ButtonsType::Ok,
        &format!(
            "Nugget Browser {}\n\nGreenNugget's browser: a Rust/GTK shell on WebKitGTK {major}.{minor}.{micro} (blueprint §7), with built-in EasyList/uBlock-style ad and tracker blocking compiled to WebKit content-blocker rules.\n\nFirefox remains available as the interim browser until this shell passes its acceptance criteria (§7.4).",
            nugget_browser::VERSION
        ),
    );
    dialog.set_title("About Nugget Browser");
    dialog.show_all();
    let _ = dialog.run();
    unsafe { dialog.destroy() };
}

// keep resolve_input referenced for future use in dialogs (history nav
// uses raw URLs; this avoids an unused-import warning becoming an error
// under strict lints while documenting intent).
#[allow(dead_code)]
fn _unused(_u: &str, cfg: &Config) -> String {
    resolve_input(_u, cfg)
}
