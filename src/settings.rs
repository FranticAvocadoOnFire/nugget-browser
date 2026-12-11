//! User configuration (`~/.config/nugget-browser/config.json`), XDG path
//! resolution, and address-bar input resolution. Pure and unit-tested.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterListConfig {
    pub name: String,
    pub url: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub homepage: String,
    /// `duckduckgo` | `startpage` | `brave` | `google` | `bing`
    pub search_engine: String,
    pub restore_session: bool,
    pub javascript_enabled: bool,
    pub webrtc_enabled: bool,
    pub cosmetic_enabled: bool,
    pub filter_lists: Vec<FilterListConfig>,
    /// Hosts allow-listed from the shield panel (suffix-matched).
    pub site_exceptions: Vec<String>,
    pub last_filter_update: Option<String>,
}

pub fn default_filter_lists() -> Vec<FilterListConfig> {
    vec![
        FilterListConfig {
            name: "EasyList".into(),
            url: "https://easylist.to/easylist/easylist.txt".into(),
            enabled: true,
        },
        FilterListConfig {
            name: "EasyPrivacy".into(),
            url: "https://easylist.to/easylist/easyprivacy.txt".into(),
            enabled: true,
        },
        FilterListConfig {
            name: "uBlock filters".into(),
            url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt".into(),
            enabled: true,
        },
    ]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            homepage: "about:nugget".into(),
            search_engine: "duckduckgo".into(),
            restore_session: true,
            javascript_enabled: true,
            webrtc_enabled: false,
            cosmetic_enabled: true,
            filter_lists: default_filter_lists(),
            site_exceptions: Vec::new(),
            last_filter_update: None,
        }
    }
}

fn xdg_dir(env_key: &str, fallback_suffix: &str) -> PathBuf {
    if let Some(v) = std::env::var(env_key).ok().filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(fallback_suffix)
}

pub fn config_root() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("nugget-browser")
}
pub fn data_root() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join("nugget-browser")
}
pub fn cache_root() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join("nugget-browser")
}

impl Config {
    pub fn config_path() -> PathBuf {
        config_root().join("config.json")
    }
    pub fn filters_dir() -> PathBuf {
        config_root().join("filters")
    }
    pub fn db_path() -> PathBuf {
        data_root().join("browser.db")
    }
    pub fn session_path() -> PathBuf {
        data_root().join("session.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub fn is_site_allowed(&self, host: &str) -> bool {
        self.site_exceptions.iter().any(|d| {
            host == d
                || host.len() > d.len()
                    && host.ends_with(d.as_str())
                    && host.as_bytes()[host.len() - d.len() - 1] == b'.'
        })
    }

    pub fn set_site_allowed(&mut self, host: &str, allowed: bool) {
        self.site_exceptions.retain(|d| d != host);
        if allowed {
            self.site_exceptions.push(host.to_string());
        }
    }
}

pub fn search_url(engine: &str, query: &str) -> String {
    let template = match engine {
        "startpage" => "https://www.startpage.com/sp/search?query={q}",
        "brave" => "https://search.brave.com/search?q={q}",
        "google" => "https://www.google.com/search?q={q}",
        "bing" => "https://www.bing.com/search?q={q}",
        _ => "https://duckduckgo.com/?q={q}",
    };
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    template.replace("{q}", &encoded)
}

fn looks_like_host(input: &str) -> bool {
    if input.contains(' ') || input.contains('\t') {
        return false;
    }
    let host_part = input.split('/').next().unwrap_or("");
    let host = host_part.rsplit('@').next().unwrap_or(host_part);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host == "localhost" {
        return true;
    }
    // Dotted host with a plausible TLD / numeric labels (IPs).
    if host.contains('.') {
        let labels: Vec<&str> = host.split('.').collect();
        return labels.iter().all(|l| {
            !l.is_empty()
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
    }
    false
}

fn is_local_host(input: &str) -> bool {
    let host_part = input.split('/').next().unwrap_or("");
    let host = host_part.rsplit('@').next().unwrap_or(host_part);
    let host = host.split(':').next().unwrap_or(host);
    host == "localhost"
        || host.starts_with("127.")
        || host == "[::1]"
        || host.starts_with("192.168.")
        || host.starts_with("10.")
}

/// Resolve address-bar / command-line input to a URL to load.
pub fn resolve_input(input: &str, config: &Config) -> String {
    let input = input.trim();
    if input.is_empty() {
        return config.homepage.clone();
    }
    if input == "about:nugget" || input == "about:blank" || input == "about:config" {
        return input.to_string();
    }
    if let Some(rest) = input.strip_prefix("about:") {
        return format!("about:{rest}");
    }
    if input.starts_with("https://")
        || input.starts_with("http://")
        || input.starts_with("file://")
        || input.starts_with("data:")
    {
        return input.to_string();
    }
    if looks_like_host(input) {
        if is_local_host(input) {
            format!("http://{input}")
        } else {
            format!("https://{input}")
        }
    } else {
        search_url(&config.search_engine, input)
    }
}

pub fn now_rfc3339ish() -> String {
    // Deliberately dependency-light: seconds since epoch is enough for
    // "last updated" display; the UI labels it as a raw timestamp.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_hosts_searches_and_schemes() {
        let cfg = Config::default();
        assert_eq!(resolve_input("example.com/page", &cfg), "https://example.com/page");
        assert_eq!(resolve_input("localhost:8901/test", &cfg), "http://localhost:8901/test");
        assert_eq!(resolve_input("127.0.0.1:8901/", &cfg), "http://127.0.0.1:8901/");
        assert_eq!(resolve_input("https://example.com", &cfg), "https://example.com");
        assert_eq!(resolve_input("about:nugget", &cfg), "about:nugget");
        let q = resolve_input("hello world", &cfg);
        assert!(q.starts_with("https://duckduckgo.com/?q=hello+world"), "{q}");
        let single = resolve_input("rustlang", &cfg);
        assert!(single.contains("duckduckgo"), "{single}");
    }

    #[test]
    fn site_allowlist_suffix_match() {
        let mut cfg = Config::default();
        cfg.set_site_allowed("example.com", true);
        assert!(cfg.is_site_allowed("example.com"));
        assert!(cfg.is_site_allowed("www.example.com"));
        assert!(!cfg.is_site_allowed("badexample.com"));
        assert!(!cfg.is_site_allowed("example.com.evil.com"));
    }

    #[test]
    fn default_config_has_remote_lists() {
        let cfg = Config::default();
        assert_eq!(cfg.filter_lists.len(), 3);
        assert!(cfg.filter_lists.iter().all(|l| l.enabled && l.url.starts_with("https://")));
    }
}
