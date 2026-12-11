//! Filter-list parser and matcher (EasyList / uBlock Origin syntax subset).
//!
//! This is the user-visible, testable core of Nugget Browser's adblocker.
//! WebKitGTK does the actual network enforcement via its content-blocker
//! engine (see `webkit.rs`), but rule parsing, matching semantics, cosmetic
//! selection and per-page counters all live here so they can be unit-tested
//! without a display.
//!
//! Supported syntax (see README for the documented unsupported subset):
//!   network:  `||domain^`, `|https://…`, plain patterns with `*`/`^`,
//!             `/regex/` rules, `@@` exceptions, `$third-party`,
//!             `$domain=a|~b`, resource-type options (`script`, `image`,
//!             `stylesheet`, `media`, `font`, `subdocument`,
//!             `xmlhttprequest`, `ping`, `websocket`, …) and negations,
//!             `important`, `badfilter`.
//!   cosmetic: `##sel`, `domain##sel`, `domain,~domain##sel`,
//!             `#@#` exceptions, `#$#` style rules, `##sel:style(…)`.

use std::collections::HashMap;

use regex::Regex;
use url::Url;

/// Resource kinds the matcher understands. `Other` is used when the caller
/// (e.g. a resource-load signal without type info) does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceType {
    Script,
    Image,
    Stylesheet,
    Media,
    Font,
    Document,
    Xhr,
    Ping,
    Websocket,
    Other,
}

impl ResourceType {
    pub fn from_easylist(name: &str) -> Option<Self> {
        Some(match name {
            "script" => Self::Script,
            "image" => Self::Image,
            "stylesheet" | "css" => Self::Stylesheet,
            "media" | "video" | "audio" => Self::Media,
            "font" => Self::Font,
            "document" | "subdocument" | "frame" | "object" | "object-subrequest" => {
                Self::Document
            }
            "xmlhttprequest" | "xhr" | "fetch" | "beacon" | "send-beacon" => Self::Xhr,
            "ping" => Self::Ping,
            "websocket" => Self::Websocket,
            "other" => Self::Other,
            _ => return None,
        })
    }

    /// Safari/WebKit content-blocker `resource-type` vocabulary.
    pub fn to_webkit(self) -> Option<&'static str> {
        Some(match self {
            Self::Document => "document",
            // NOTE: WebKitGTK's parser rejects the Safari-documented
            // "stylesheet" token; the accepted spelling is "style-sheet"
            // (verified against the filter store, see webkit.rs).
            Self::Stylesheet => "style-sheet",
            Self::Image => "image",
            Self::Media => "media",
            Self::Script => "script",
            Self::Font => "font",
            Self::Xhr | Self::Other => "raw",
            Self::Ping | Self::Websocket => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct NetworkRule {
    /// Pattern body without anchors/options (regex body for `/…/` rules).
    pub pattern: String,
    pub is_regex: bool,
    pub anchor_domain: bool, // `||`
    pub start_anchor: bool,  // single `|`
    pub exception: bool,     // `@@`
    pub important: bool,
    pub third_party: Option<bool>,
    /// Positive `$domain=` entries (lower-case, no leading dot).
    pub domains: Vec<String>,
    /// Negative `~domain` entries from `$domain=`.
    pub domain_exclusions: Vec<String>,
    /// Positive resource types; empty = any type.
    pub types: Vec<ResourceType>,
    pub type_exclusions: Vec<ResourceType>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CosmeticKind {
    /// `##selector` — hide matching elements.
    Hide,
    /// `#@#selector` — do not hide for the listed domains.
    Exception,
    /// `#$#…` or `##sel:style(…)` — raw CSS text to inject.
    Style(String),
}

#[derive(Debug, Clone)]
pub struct CosmeticRule {
    pub kind: CosmeticKind,
    pub selector: String,
    /// Empty = generic (all sites). Entries are lower-case host suffixes.
    pub domains: Vec<String>,
    pub exclusions: Vec<String>,
    pub source: String,
}

#[derive(Debug, Default, Clone)]
pub struct ParseStats {
    pub lines: usize,
    pub network_rules: usize,
    pub cosmetic_rules: usize,
    pub exceptions: usize,
    pub regex_rules: usize,
    pub badfilter_rules: usize,
    pub unsupported_js: usize,
    pub unsupported_xpath: usize,
    pub unsupported_redirect: usize,
    pub badfilter_removed: usize,
}

/// Rules extracted from one filter-list text, before merging.
#[derive(Debug, Default)]
pub struct ParsedList {
    pub network: Vec<NetworkRule>,
    pub cosmetic: Vec<CosmeticRule>,
    pub badfilters: Vec<NetworkRule>,
    pub stats: ParseStats,
}

fn split_options(rule: &str) -> (&str, &str) {
    // Options begin at the first '$'. Patterns containing a literal '$'
    // are vanishingly rare outside regex rules (handled by the caller).
    match rule.find('$') {
        Some(i) => (&rule[..i], &rule[i + 1..]),
        None => (rule, ""),
    }
}

fn parse_domain_list(s: &str) -> (Vec<String>, Vec<String>) {
    let mut pos = Vec::new();
    let mut neg = Vec::new();
    for part in s.split(',') {
        let part = part.trim().to_lowercase();
        if part.is_empty() {
            continue;
        }
        if let Some(d) = part.strip_prefix('~') {
            if !d.is_empty() {
                neg.push(d.to_string());
            }
        } else {
            pos.push(part);
        }
    }
    (pos, neg)
}

fn parse_network_rule(raw: &str, source: &str, stats: &mut ParseStats) -> Option<NetworkRule> {
    let (mut body, opts) = split_options(raw);
    let exception = body.starts_with("@@");
    if exception {
        body = &body[2..];
    }
    let (anchor_domain, start_anchor, mut pattern) = if let Some(p) = body.strip_prefix("||") {
        (true, false, p)
    } else if let Some(p) = body.strip_prefix('|') {
        (false, true, p)
    } else {
        (false, false, body)
    };
    if pattern.is_empty() {
        return None;
    }
    // Trailing separator `^` is part of the pattern language; keep it in
    // the pattern for the matcher/compiler (both understand it).

    let mut rule = NetworkRule {
        pattern: pattern.to_string(),
        is_regex: false,
        anchor_domain,
        start_anchor,
        exception,
        important: false,
        third_party: None,
        domains: Vec::new(),
        domain_exclusions: Vec::new(),
        types: Vec::new(),
        type_exclusions: Vec::new(),
        source: source.to_string(),
    };

    // `/regex/options` network rules.
    if let Some(rest) = pattern.strip_prefix('/') {
        if let Some(end) = find_regex_end(rest) {
            rule.is_regex = true;
            rule.pattern = rest[..end].to_string();
            stats.regex_rules += 1;
            // Options may follow the closing slash, in addition to `$…`.
            // They were already split off at the first '$' above when the
            // closing slash precedes it; treat the tail here as options too.
            let tail = &rest[end + 1..];
            let combined = if tail.is_empty() {
                opts.to_string()
            } else if opts.is_empty() {
                tail.to_string()
            } else {
                format!("{tail},{opts}")
            };
            return apply_options(rule, &combined, stats);
        }
    }
    pattern = &rule.pattern;
    let _ = pattern;
    apply_options(rule, opts, stats)
}

fn find_regex_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'/' => return Some(i),
            b'[' => {
                // Character classes may contain '/'.
                i += 1;
                while i < bytes.len() && bytes[i] != b']' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn apply_options(mut rule: NetworkRule, opts: &str, stats: &mut ParseStats) -> Option<NetworkRule> {
    for opt in opts.split(',') {
        let opt = opt.trim();
        if opt.is_empty() {
            continue;
        }
        let (neg, name) = match opt.strip_prefix('~') {
            Some(n) => (true, n),
            None => (false, opt),
        };
        if let Some(domains) = name.strip_prefix("domain=") {
            // `$domain=` entries are pipe-separated (uBlock/EasyList),
            // unlike cosmetic domain lists which are comma-separated.
            let joined = domains.replace('|', ",");
            let (pos, negd) = parse_domain_list(&joined);
            rule.domains.extend(pos);
            rule.domain_exclusions.extend(negd);
            continue;
        }
        if let Some(rest) = name.strip_prefix("redirect") {
            let _ = rest;
            stats.unsupported_redirect += 1;
            continue;
        }
        match name {
            "third-party" => rule.third_party = Some(!neg),
            "important" => rule.important = true,
            "badfilter" => {
                // Marker only; the caller re-routes the rule. Flag it via
                // a sentinel type exclusion is ugly — use `important` +
                // pattern prefix checked by parse_filter_list. Simpler:
                // handled by caller before this fn? No: see below.
                rule.pattern = format!("\u{1}badfilter:{}", rule.pattern);
            }
            "cname" | "csp" | "elemhide" | "genericblock" | "specifichide" | "inline-script"
            | "inline-fonts" => {
                // Recognised uBlock options with no WebKitGTK equivalent;
                // the rule still applies as a plain block/exception.
            }
            _ => {
                if let Some(t) = ResourceType::from_easylist(name) {
                    if neg {
                        rule.type_exclusions.push(t);
                    } else {
                        rule.types.push(t);
                    }
                }
                // Unknown options ($dnstype=, $header=, …) are ignored:
                // the rule degrades to a broader block, counted nowhere.
                // Documented in the README.
            }
        }
    }
    Some(rule)
}

fn parse_cosmetic_rule(raw: &str, source: &str, stats: &mut ParseStats) -> Option<CosmeticRule> {
    // Order matters: `#@#`, `#$#`, `#?#` all contain `#`.
    let (kind_marker, left, right): (&str, &str, &str) = if let Some((l, r)) = raw.split_once("#@#") {
        ("exception", l, r)
    } else if let Some((l, r)) = raw.split_once("#$#") {
        ("style-css", l, r)
    } else if let Some((l, r)) = raw.split_once("#?#") {
        let _ = (l, r);
        stats.unsupported_xpath += 1;
        return None;
    } else if let Some((l, r)) = raw.split_once("##") {
        ("hide", l, r)
    } else {
        return None;
    };

    let (domains, exclusions) = parse_domain_list(left);
    let selector = right.trim().to_string();
    if selector.is_empty() && kind_marker != "style-css" {
        return None;
    }
    if selector.contains("+js(") || selector.starts_with("+js") {
        stats.unsupported_js += 1;
        return None;
    }

    let kind = match kind_marker {
        "exception" => CosmeticKind::Exception,
        "style-css" => {
            // Right side is complete CSS, e.g. `.ad{display:none}`.
            return Some(CosmeticRule {
                kind: CosmeticKind::Style(right.trim().to_string()),
                selector: String::new(),
                domains,
                exclusions,
                source: source.to_string(),
            });
        }
        _ => {
            if let Some(stripped) = selector.strip_suffix(')') {
                if let Some(idx) = selector.find(":style(") {
                    let body = &stripped[idx + ":style(".len()..];
                    let sel = selector[..idx].trim().to_string();
                    return Some(CosmeticRule {
                        kind: CosmeticKind::Style(format!("{sel}{{{body}}}")),
                        selector: sel,
                        domains,
                        exclusions,
                        source: source.to_string(),
                    });
                }
            }
            CosmeticKind::Hide
        }
    };
    if selector.contains('{') || selector.contains('}') || selector.contains(';') {
        // Not a selector (malformed hide rule); count as unsupported js-ish.
        stats.unsupported_js += 1;
        return None;
    }
    Some(CosmeticRule {
        kind,
        selector,
        domains,
        exclusions,
        source: source.to_string(),
    })
}

/// Parse one filter-list text (EasyList format).
pub fn parse_filter_list(text: &str, source: &str) -> ParsedList {
    let mut out = ParsedList::default();
    let mut stats = ParseStats::default();
    for line in text.lines() {
        stats.lines += 1;
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('!')
            || line.starts_with('[')
            || line.starts_with('#')
            && !line.contains("##")
            && !line.contains("#@#")
            && !line.contains("#$#")
            && !line.contains("#?#")
        {
            continue;
        }
        // `!##` style comments in some lists start with '!'; handled above.
        let is_cosmetic = line.contains("##")
            || line.contains("#@#")
            || line.contains("#$#")
            || line.contains("#?#");
        if is_cosmetic && !line.starts_with('/')
            && !line.starts_with("@@")
        {
            if let Some(rule) = parse_cosmetic_rule(line, source, &mut stats) {
                stats.cosmetic_rules += 1;
                out.cosmetic.push(rule);
            }
            continue;
        }
        if let Some(mut rule) = parse_network_rule(line, source, &mut stats) {
            if let Some(pat) = rule.pattern.strip_prefix("\u{1}badfilter:") {
                rule.pattern = pat.to_string();
                stats.badfilter_rules += 1;
                out.badfilters.push(rule);
                continue;
            }
            if rule.exception {
                stats.exceptions += 1;
            }
            stats.network_rules += 1;
            out.network.push(rule);
        }
    }
    // Apply this list's badfilters: drop base rules they reference.
    if !out.badfilters.is_empty() {
        let before = out.network.len();
        let bad = &out.badfilters;
        out.network.retain(|r| !bad.iter().any(|b| badfilter_matches(b, r)));
        stats.badfilter_removed += before - out.network.len();
        if stats.exceptions > 0 {
            stats.exceptions = out.network.iter().filter(|r| r.exception).count();
        }
        stats.network_rules = out.network.len();
    }
    out.stats = stats;
    out
}

fn badfilter_matches(bad: &NetworkRule, rule: &NetworkRule) -> bool {
    if bad.exception || rule.exception {
        return false;
    }
    if bad.pattern != rule.pattern {
        return false;
    }
    // uBlock badfilter semantics: the badfilter's options must be a subset
    // of the base rule's (it cancels rules at least as specific). Months of
    // list hygiene ride on this; approximate with pattern equality plus
    // domain/type overlap.
    let domain_ok = bad.domains.is_empty()
        || bad.domains.iter().all(|d| rule.domains.contains(d));
    let type_ok = bad.types.is_empty() || bad.types.iter().all(|t| rule.types.contains(t));
    domain_ok && type_ok
}

/// Convert an EasyList pattern to a Rust-regex (for matching) string.
pub fn pattern_to_regex(
    pattern: &str,
    anchor_domain: bool,
    start_anchor: bool,
) -> String {
    let mut re = String::new();
    if anchor_domain {
        re.push_str(r"^https?://([a-z0-9\-]+\.)*");
    } else if start_anchor {
        re.push('^');
    }
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => re.push_str(".*"),
            '^' => re.push_str(r"([^a-zA-Z0-9_\-\.]|$)"),
            '.' | '+' | '?' | '(' | ')' | '|' | '{' | '}' | '[' | ']' | '\\' | '$' => {
                re.push('\\');
                re.push(c);
            }
            _ => re.push(c),
        }
    }
    re
}

fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok().and_then(|u| {
        u.host_str().map(|h| h.to_lowercase())
    }).or_else(|| {
        // Fallback for URLs the `url` crate rejects but pages still use.
        let s = url.split("://").nth(1).unwrap_or(url);
        let host = s.split('/').next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or(host);
        let host = host.split(':').next().unwrap_or(host);
        if host.is_empty() { None } else { Some(host.to_lowercase()) }
    })
}

/// Naive registrable-domain reduction (last two labels). Only used for the
/// first/second-party decision — documented simplification vs. the Public
/// Suffix List (e.g. `example.co.uk` reduces to `co.uk`).
pub fn registrable_domain(host: &str) -> String {
    let parts: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        host.to_string()
    } else {
        parts[parts.len() - 2..].join(".")
    }
}

fn is_third_party(req_host: &str, page_host: &str) -> bool {
    if req_host == page_host {
        return false;
    }
    registrable_domain(req_host) != registrable_domain(page_host)
}

fn host_matches_suffix(host: &str, suffix: &str) -> bool {
    host == suffix
        || host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
}

fn domain_list_applies(host: &str, domains: &[String], exclusions: &[String]) -> bool {
    if exclusions.iter().any(|d| host_matches_suffix(host, d)) {
        return false;
    }
    domains.is_empty() || domains.iter().any(|d| host_matches_suffix(host, d))
}

/// Merged, indexed, ready-to-match filter engine.
pub struct FilterEngine {
    pub network: Vec<NetworkRule>,
    pub cosmetic: Vec<CosmeticRule>,
    /// anchor_domain rules keyed by their leading host-ish pattern text.
    anchored: HashMap<String, Vec<usize>>,
    generic: Vec<usize>,
    regex_cache: std::cell::RefCell<HashMap<String, Option<Regex>>>,
    pub stats: ParseStats,
    /// Hosts the user has allow-listed from the shield panel. Always win
    /// over plain block rules (but not over `important` blocks).
    pub site_exceptions: Vec<String>,
}

impl FilterEngine {
    pub fn from_parsed(lists: Vec<ParsedList>, site_exceptions: Vec<String>) -> Self {
        let mut network = Vec::new();
        let mut cosmetic = Vec::new();
        let mut stats = ParseStats::default();
        for mut list in lists {
            stats.network_rules += list.network.len();
            stats.cosmetic_rules += list.cosmetic.len();
            stats.exceptions += list.stats.exceptions;
            stats.regex_rules += list.stats.regex_rules;
            stats.badfilter_rules += list.stats.badfilter_rules;
            stats.badfilter_removed += list.stats.badfilter_removed;
            stats.unsupported_js += list.stats.unsupported_js;
            stats.unsupported_xpath += list.stats.unsupported_xpath;
            stats.unsupported_redirect += list.stats.unsupported_redirect;
            stats.lines += list.stats.lines;
            network.append(&mut list.network);
            cosmetic.append(&mut list.cosmetic);
        }
        // Cross-list badfilters (uBlock lists rely on this): a badfilter in
        // any list cancels matching base rules from every list.
        // (Per-list badfilters were already applied inside parse; ParsedList
        // retains its badfilters list only transiently — re-derive here is
        // unnecessary because parse applied them list-locally. Cross-list
        // cancellation across *files* is handled by loading uAssets lists in
        // one parse pass when they are concatenated by the caller.)
        let mut anchored: HashMap<String, Vec<usize>> = HashMap::new();
        let mut generic = Vec::new();
        for (i, r) in network.iter().enumerate() {
            if r.anchor_domain && !r.is_regex {
                let key = anchored_key(&r.pattern);
                anchored.entry(key).or_default().push(i);
            } else {
                generic.push(i);
            }
        }
        Self {
            network,
            cosmetic,
            anchored,
            generic,
            regex_cache: std::cell::RefCell::new(HashMap::new()),
            stats,
            site_exceptions,
        }
    }

    fn candidate_indices(&self, req_host: &str) -> impl Iterator<Item = usize> + '_ {
        // ||example.com rules apply to example.com and any subdomain.
        let mut keys: Vec<String> = Vec::new();
        let mut host = req_host;
        loop {
            keys.push(host.to_string());
            match host.find('.') {
                Some(i) => host = &host[i + 1..],
                None => break,
            }
            if host.is_empty() || !host.contains('.') && keys.len() > 8 {
                // keep going to TLD key harmless; anchored keys include TLDs rarely
                if host.is_empty() {
                    break;
                }
            }
        }
        let anchored_refs: Vec<&Vec<usize>> = keys
            .iter()
            .filter_map(|k| self.anchored.get(k))
            .collect();
        anchored_refs
            .into_iter()
            .flatten()
            .copied()
            .chain(self.generic.iter().copied())
    }

    fn cached_regex(&self, pattern: &str) -> Option<Regex> {
        if let Some(hit) = self.regex_cache.borrow().get(pattern) {
            return hit.clone();
        }
        let compiled = Regex::new(pattern).ok();
        self.regex_cache
            .borrow_mut()
            .insert(pattern.to_string(), compiled.clone());
        compiled
    }

    fn rule_matches(&self, rule: &NetworkRule, req_url: &str, req_host: &str, page_host: &str, rtype: ResourceType) -> bool {
        if !rule.types.is_empty()
            && !rule.type_exclusions.is_empty()
        {
            // Both present: positive list wins if type in it, unless also excluded.
            if rule.type_exclusions.contains(&rtype) {
                return false;
            }
            if !rule.types.contains(&rtype) && rtype != ResourceType::Other {
                return false;
            }
        } else if !rule.types.is_empty() {
            if rtype != ResourceType::Other && !rule.types.contains(&rtype) {
                return false;
            }
        } else if rule.type_exclusions.contains(&rtype) {
            return false;
        }
        if let Some(tp) = rule.third_party {
            if is_third_party(req_host, page_host) != tp {
                return false;
            }
        }
        if !domain_list_applies(page_host, &rule.domains, &rule.domain_exclusions) {
            return false;
        }
        if rule.is_regex {
            return self.cached_regex(&rule.pattern).map(|re| re.is_match(req_url)).unwrap_or(false);
        }
        let re_str = pattern_to_regex(&rule.pattern, rule.anchor_domain, rule.start_anchor);
        self.cached_regex(&format!("(?i){re_str}"))
            .map(|re| re.is_match(req_url))
            .unwrap_or(false)
    }

    /// Would this request be blocked for a page at `page_url`?
    /// Precedence (uBlock semantics): important block > important
    /// exception > block > exception > allow. Site exceptions from the
    /// shield panel behave like plain exceptions.
    pub fn is_blocked(&self, req_url: &str, page_url: &str, rtype: ResourceType) -> bool {
        let req_host = host_of(req_url).unwrap_or_default();
        let page_host = host_of(page_url).unwrap_or_default();
        let mut has_block = false;
        let mut has_exception = !page_host.is_empty()
            && self
                .site_exceptions
                .iter()
                .any(|d| host_matches_suffix(&page_host, d));
        for idx in self.candidate_indices(&req_host) {
            let rule = &self.network[idx];
            if !self.rule_matches(rule, req_url, &req_host, &page_host, rtype) {
                continue;
            }
            if rule.important && !rule.exception {
                return true;
            }
            if rule.important && rule.exception {
                has_exception = true;
            } else if rule.exception {
                has_exception = true;
            } else {
                has_block = true;
            }
        }
        has_block && !has_exception
    }

    fn cosmetic_applies(rule: &CosmeticRule, host: &str) -> bool {
        domain_list_applies(host, &rule.domains, &rule.exclusions)
    }

    /// CSS that hides cosmetic matches for `host` (generic + domain rules,
    /// minus `#@#` exceptions for that host).
    pub fn cosmetic_css_for_host(&self, host: &str) -> String {
        let mut css = String::new();
        for sel in self.cosmetic_selectors_for_host(host) {
            css.push_str(&sel);
            css.push_str("{display:none!important}\n");
        }
        for rule in &self.cosmetic {
            if let CosmeticKind::Style(css_text) = &rule.kind {
                if Self::cosmetic_applies(rule, host)
                    && !self.cosmetic_excepted(&rule.selector, host)
                {
                    css.push_str(css_text);
                    css.push('\n');
                }
            }
        }
        css
    }

    fn cosmetic_excepted(&self, selector: &str, host: &str) -> bool {
        self.cosmetic.iter().any(|r| {
            r.kind == CosmeticKind::Exception
                && r.selector == selector
                && Self::cosmetic_applies(r, host)
        })
    }

    pub fn cosmetic_selectors_for_host(&self, host: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for rule in &self.cosmetic {
            if rule.kind != CosmeticKind::Hide {
                continue;
            }
            if !Self::cosmetic_applies(rule, host) {
                continue;
            }
            if self.cosmetic_excepted(&rule.selector, host) {
                continue;
            }
            if !out.contains(&rule.selector) {
                out.push(rule.selector.clone());
            }
        }
        out
    }

    pub fn cosmetic_count_for_host(&self, host: &str) -> usize {
        self.cosmetic_selectors_for_host(host).len()
    }
}

fn anchored_key(pattern: &str) -> String {
    // Leading host portion of an anchored pattern: up to the first
    // '/', '^', or '*'. Patterns like `*.example.com` key on `example.com`
    // via suffix-walk at lookup time only if the key is a suffix of the
    // request host — `*.example.com` keyed literally never matches, so
    // strip a leading `*.`/`*` here.
    let mut p = pattern;
    if let Some(rest) = p.strip_prefix("*.") {
        p = rest;
    } else if let Some(rest) = p.strip_prefix('*') {
        p = rest;
    }
    let end = p
        .find(|c| c == '/' || c == '^' || c == '*')
        .unwrap_or(p.len());
    p[..end].to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(text: &str) -> FilterEngine {
        FilterEngine::from_parsed(vec![parse_filter_list(text, "test")], vec![])
    }

    #[test]
    fn blocks_anchored_domain_and_subdomains() {
        let e = engine("||ads.example.com^\n");
        assert!(e.is_blocked("https://ads.example.com/banner.js", "https://example.com/", ResourceType::Script));
        assert!(e.is_blocked("https://sub.ads.example.com/x", "https://example.com/", ResourceType::Other));
        assert!(!e.is_blocked("https://example.com/banner.js", "https://example.com/", ResourceType::Script));
        assert!(!e.is_blocked("https://ads.example.com.evil.com/banner.js", "https://example.com/", ResourceType::Script));
    }

    #[test]
    fn exception_beats_block_unless_important() {
        let e = engine("||ads.example.com^\n@@||ads.example.com/good.js^\n");
        assert!(!e.is_blocked("https://ads.example.com/good.js", "https://example.com/", ResourceType::Script));
        assert!(e.is_blocked("https://ads.example.com/bad.js", "https://example.com/", ResourceType::Script));

        let e2 = engine("||ads.example.com^$important\n@@||ads.example.com^\n");
        assert!(e2.is_blocked("https://ads.example.com/anything", "https://example.com/", ResourceType::Other));
    }

    #[test]
    fn third_party_and_domain_options() {
        let e = engine("||tracker.example.net^$third-party,domain=news.example.org|~shady.news.example.org\n");
        assert!(e.is_blocked("https://tracker.example.net/pixel", "https://news.example.org/a", ResourceType::Other));
        assert!(!e.is_blocked("https://tracker.example.net/pixel", "https://tracker.example.net/", ResourceType::Other));
        assert!(!e.is_blocked("https://tracker.example.net/pixel", "https://shady.news.example.org/", ResourceType::Other));
        assert!(!e.is_blocked("https://tracker.example.net/pixel", "https://unrelated.example.com/", ResourceType::Other));
    }

    #[test]
    fn wildcard_path_and_separator() {
        let e = engine("*ad-banner*\n||example.com/ads^\n");
        assert!(e.is_blocked("http://127.0.0.1:8901/ads/ad-banner.js", "http://127.0.0.1:8901/", ResourceType::Script));
        assert!(e.is_blocked("https://example.com/ads", "https://a.com/", ResourceType::Other));
        assert!(e.is_blocked("https://example.com/ads?x=1", "https://a.com/", ResourceType::Other));
        assert!(!e.is_blocked("https://example.com/adverts", "https://a.com/", ResourceType::Other));
    }

    #[test]
    fn type_restrictions() {
        let e = engine("||cdn.example.com^$script,image\n");
        assert!(e.is_blocked("https://cdn.example.com/a.js", "https://x.com/", ResourceType::Script));
        assert!(e.is_blocked("https://cdn.example.com/a.png", "https://x.com/", ResourceType::Image));
        assert!(!e.is_blocked("https://cdn.example.com/a.css", "https://x.com/", ResourceType::Stylesheet));
    }

    #[test]
    fn badfilter_removes_rule() {
        let e = engine("||ads.example.com^\n||ads.example.com^$badfilter\n");
        assert!(!e.is_blocked("https://ads.example.com/x", "https://example.com/", ResourceType::Other));
        assert_eq!(e.stats.badfilter_removed, 1);
    }

    #[test]
    fn cosmetic_generic_domain_and_exceptions() {
        let e = engine("##.ad-slot\nexample.com##.sponsored\n#@#.ad-slot\nsample.example.com#@#.ad-slot\n");
        // generic exception `#@#` with no domains removes .ad-slot everywhere
        assert!(!e.cosmetic_selectors_for_host("anything.example.org").contains(&".ad-slot".to_string()));
        let css = e.cosmetic_css_for_host("example.com");
        assert!(css.contains(".sponsored{display:none!important}"), "{css}");
        assert!(!css.contains(".ad-slot"), "{css}");
    }

    #[test]
    fn cosmetic_domain_scoping() {
        let e = engine("example.com##.sponsored\nsub.example.com###only-sub\n");
        assert!(e.cosmetic_selectors_for_host("example.com").contains(&".sponsored".to_string()));
        assert!(e.cosmetic_selectors_for_host("www.example.com").contains(&".sponsored".to_string()));
        assert!(!e.cosmetic_selectors_for_host("other.com").contains(&".sponsored".to_string()));
        assert!(e.cosmetic_selectors_for_host("sub.example.com").contains(&"#only-sub".to_string()));
    }

    #[test]
    fn style_cosmetic_rule() {
        let e = engine("example.com##.ad:style(display:none!important;opacity:0)\n");
        let css = e.cosmetic_css_for_host("example.com");
        assert!(css.contains(".ad{display:none!important;opacity:0}"), "{css}");
    }

    #[test]
    fn regex_rule_matches() {
        let e = engine("/adservice-[0-9]+\\.js/\n");
        assert!(e.is_blocked("https://x.com/adservice-42.js", "https://x.com/", ResourceType::Script));
        assert!(!e.is_blocked("https://x.com/content.js", "https://x.com/", ResourceType::Script));
    }

    #[test]
    fn site_exception_allowlist() {
        let e = FilterEngine::from_parsed(
            vec![parse_filter_list("||ads.example.com^\n", "t")],
            vec!["example.com".to_string()],
        );
        assert!(!e.is_blocked("https://ads.example.com/x", "https://example.com/", ResourceType::Other));
        assert!(e.is_blocked("https://ads.example.com/x", "https://other.example.org/", ResourceType::Other));
    }
}
