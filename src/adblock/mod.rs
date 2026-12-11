//! Built-in ad/tracker blocking: EasyList/uBlock-compatible filter lists,
//! a Rust matching engine, and compilation to WebKit content-blocker rules.

pub mod engine;
pub mod update;
pub mod webkit;

use std::path::Path;

use engine::{parse_filter_list, FilterEngine, ParsedList};

/// Bundled last-resort list shipped in the binary (offline first run).
pub const BUNDLED_LIST: &str = include_str!("../../filters/bundled.txt");

/// Load every enabled list from `filters_dir` (plus the bundled list) and
/// build the engine. Missing files are skipped and reported in the
/// returned warnings — the bundled list guarantees *something* blocks.
pub fn load_engine(
    config: &crate::settings::Config,
    filters_dir: &Path,
) -> (FilterEngine, Vec<String>) {
    let mut warnings = Vec::new();
    let mut lists: Vec<ParsedList> = Vec::new();

    lists.push(parse_filter_list(BUNDLED_LIST, "bundled"));

    for list in &config.filter_lists {
        if !list.enabled {
            continue;
        }
        let path = update::list_local_path(list, filters_dir);
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => {
                lists.push(parse_filter_list(&text, &list.name));
            }
            Ok(_) => warnings.push(format!("{}: list file is empty, skipped", list.name)),
            Err(e) => warnings.push(format!(
                "{}: {} unavailable ({e}); run “Update filter lists”",
                list.name,
                path.display()
            )),
        }
    }

    (
        FilterEngine::from_parsed(lists, config.site_exceptions.clone()),
        warnings,
    )
}
