#![allow(deprecated)] // cookie clearing uses the legacy CookieManager API (see dialogs.rs)
mod app;
mod dialogs;
mod filter_ffi;

use nugget_browser::adblock;
use nugget_browser::settings::{Config, FilterListConfig};
use std::process::exit;

const HELP: &str = "\
Nugget Browser — GreenNugget's privacy-first browser (Rust/WebKitGTK)

USAGE:
  nugget-browser [URL...]            Open the browser (default)
  nugget-browser --private [URL...]  Open a private window (nothing saved)
  nugget-browser --update-filters    Download/update all enabled filter lists, then exit
  nugget-browser --list-filters      Show filter lists, local files and rule counts
  nugget-browser --export-bookmarks <path>
                                     Export bookmarks as Netscape HTML and exit
  nugget-browser --check-url <url>   Headless smoke check: load URL, print JSON report
                                     (title, filter matches, cosmetic rules), exit
  nugget-browser --version           Print version
  nugget-browser --help              This help

Filter lists and settings live in ~/.config/nugget-browser/ (XDG).
For --check-url the test page should signal results via document.title
(see tests/fixtures/test-page.html).
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut urls: Vec<String> = Vec::new();
    let mut private = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "--private" => {
                private = true;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return;
            }
            "--version" | "-V" => {
                println!("nugget-browser {}", nugget_browser::VERSION);
                return;
            }
            "--update-filters" => {
                let mut cfg = Config::load();
                let dir = Config::filters_dir();
                let _ = std::fs::create_dir_all(&dir);
                let results = adblock::update::update_all(&cfg, &dir);
                let mut any_ok = false;
                for r in &results {
                    println!("{} {} — {}", if r.ok { "ok  " } else { "FAIL" }, r.name, r.message);
                    any_ok |= r.ok;
                }
                if results.is_empty() {
                    println!("No enabled filter lists in config.");
                }
                cfg.last_filter_update = Some(nugget_browser::settings::now_rfc3339ish());
                cfg.save();
                exit(if any_ok || !results.is_empty() { 0 } else { 1 });
            }
            "--list-filters" => {
                let cfg = Config::load();
                let dir = Config::filters_dir();
                let (engine, warnings) = adblock::load_engine(&cfg, &dir);
                for l in enabled_lists(&cfg) {
                    let path = adblock::update::list_local_path(l, &dir);
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    println!(
                        "{} {} {} ({} bytes local{})",
                        if l.enabled { "[x]" } else { "[ ]" },
                        l.name,
                        l.url,
                        size,
                        if l.enabled { "" } else { " disabled" }
                    );
                }
                for w in &warnings {
                    println!("warning: {w}");
                }
                println!(
                    "bundled defaults + enabled lists: {} network rules ({} exceptions, {} regex), {} cosmetic rules",
                    engine.network.len(),
                    engine.stats.exceptions,
                    engine.stats.regex_rules,
                    engine.cosmetic.len()
                );
                return;
            }
            "--export-bookmarks" => {
                let Some(path) = args.get(i + 1) else {
                    eprintln!("--export-bookmarks needs a path\n\n{HELP}");
                    exit(2);
                };
                let store = match open_store() {
                    Some(s) => s,
                    None => exit(1),
                };
                let html = store.export_bookmarks_html();
                if let Err(e) = std::fs::write(path, &html) {
                    eprintln!("cannot write {path}: {e}");
                    exit(1);
                }
                println!("Bookmarks written to {path}");
                return;
            }
            "--check-url" => {
                let Some(url) = args.get(i + 1) else {
                    eprintln!("--check-url needs a URL\n\n{HELP}");
                    exit(2);
                };
                exit(app::run_check_url(url));
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option {other}\n\n{HELP}");
                exit(2);
            }
            other => urls.push(other.to_string()),
        }
        i += 1;
    }
    app::run(urls, private);
}

fn enabled_lists(cfg: &Config) -> Vec<&FilterListConfig> {
    cfg.filter_lists.iter().collect()
}

fn open_store() -> Option<nugget_browser::store::Store> {
    match nugget_browser::store::Store::open(&Config::db_path()) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("cannot open bookmark database: {e}");
            None
        }
    }
}
