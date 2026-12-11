//! Filter-list downloading and local-file handling.
//!
//! Remote lists are fetched with ureq (rustls), sanity-checked, and stored
//! atomically (tmp file + rename) under
//! `~/.config/nugget-browser/filters/<slug>.txt`. Local-path lists
//! (`file://…` or absolute paths) are read in place — useful for offline
//! or organisation-internal lists.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::settings::Config;

#[derive(Debug, Clone)]
pub struct UpdateResult {
    pub name: String,
    pub url: String,
    /// Local path the list text is read from.
    pub path: PathBuf,
    pub bytes: usize,
    pub ok: bool,
    pub message: String,
}

pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "list".to_string()
    } else {
        out
    }
}

/// Resolve a configured list to the local file it is read from.
pub fn list_local_path(list: &crate::settings::FilterListConfig, filters_dir: &Path) -> PathBuf {
    if let Some(p) = list.url.strip_prefix("file://") {
        return PathBuf::from(p);
    }
    if list.url.starts_with('/') {
        return PathBuf::from(&list.url);
    }
    filters_dir.join(format!("{}.txt", slugify(&list.name)))
}

fn is_remote(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn looks_like_filter_list(body: &str) -> bool {
    body.len() > 200
        && (body.contains("||")
            || body.contains("##")
            || body.contains("@@")
            || body.contains("! Title:"))
}

/// Fetch one remote list. Local lists report `ok` based on readability.
pub fn fetch_list(
    list: &crate::settings::FilterListConfig,
    filters_dir: &Path,
) -> UpdateResult {
    let path = list_local_path(list, filters_dir);
    if !is_remote(&list.url) {
        return match std::fs::read_to_string(&path) {
            Ok(body) => UpdateResult {
                name: list.name.clone(),
                url: list.url.clone(),
                bytes: body.len(),
                path,
                ok: true,
                message: "local list".to_string(),
            },
            Err(e) => UpdateResult {
                name: list.name.clone(),
                url: list.url.clone(),
                bytes: 0,
                path,
                ok: false,
                message: format!("cannot read local list: {e}"),
            },
        };
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(45))
        .user_agent("NuggetBrowser/0.1 (GreenNugget; +https://greennugget.lol)")
        .redirects(5)
        .build();
    let resp = match agent.get(&list.url).call() {
        Ok(r) => r,
        Err(e) => {
            return UpdateResult {
                name: list.name.clone(),
                url: list.url.clone(),
                bytes: 0,
                path,
                ok: false,
                message: format!("download failed: {e}"),
            }
        }
    };
    let status = resp.status();
    let body = match resp.into_string() {
        Ok(b) => b,
        Err(e) => {
            return UpdateResult {
                name: list.name.clone(),
                url: list.url.clone(),
                bytes: 0,
                path,
                ok: false,
                message: format!("read failed: {e}"),
            }
        }
    };
    if status != 200 {
        return UpdateResult {
            name: list.name.clone(),
            url: list.url.clone(),
            bytes: body.len(),
            path,
            ok: false,
            message: format!("HTTP {status}"),
        };
    }
    if !looks_like_filter_list(&body) {
        return UpdateResult {
            name: list.name.clone(),
            url: list.url.clone(),
            bytes: body.len(),
            path,
            ok: false,
            message: "response does not look like a filter list; keeping old copy".to_string(),
        };
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("txt.tmp");
    if let Err(e) = std::fs::write(&tmp, &body) {
        return UpdateResult {
            name: list.name.clone(),
            url: list.url.clone(),
            bytes: body.len(),
            path,
            ok: false,
            message: format!("write failed: {e}"),
        };
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return UpdateResult {
            name: list.name.clone(),
            url: list.url.clone(),
            bytes: body.len(),
            path,
            ok: false,
            message: format!("rename failed: {e}"),
        };
    }
    UpdateResult {
        name: list.name.clone(),
        url: list.url.clone(),
        bytes: body.len(),
        path,
        ok: true,
        message: format!("updated ({status})"),
    }
}

/// Update every enabled remote list in the config.
pub fn update_all(config: &Config, filters_dir: &Path) -> Vec<UpdateResult> {
    config
        .filter_lists
        .iter()
        .filter(|l| l.enabled)
        .map(|l| fetch_list(l, filters_dir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_local_paths() {
        assert_eq!(slugify("EasyList"), "easylist");
        assert_eq!(slugify("uBlock filters"), "ublock-filters");
        let dir = Path::new("/tmp/f");
        let remote = crate::settings::FilterListConfig {
            name: "Easy Privacy".into(),
            url: "https://example.com/p.txt".into(),
            enabled: true,
        };
        assert_eq!(list_local_path(&remote, dir), Path::new("/tmp/f/easy-privacy.txt"));
        let local = crate::settings::FilterListConfig {
            name: "Local".into(),
            url: "/home/u/my.txt".into(),
            enabled: true,
        };
        assert_eq!(list_local_path(&local, dir), Path::new("/home/u/my.txt"));
    }
}
