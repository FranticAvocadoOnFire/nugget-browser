//! Compile parsed filter rules to a WebKit/Safari content-blocker JSON
//! rule list — the format WebKitGTK's `WebKitUserContentFilterStore`
//! consumes. This is what actually blocks network requests in the engine:
//!
//! * `block`                — network rules
//! * `ignore-previous-rules` — `@@` exceptions and shield-panel site
//!   allow-lists (emitted last so they win, per Safari semantics)
//! * `css-display-none`     — cosmetic `##` rules scoped by domain trigger
//!
//! Approximations forced by the Safari rule vocabulary (documented in the
//! README): negated resource types are dropped (rule broadens), negated
//! `$domain=` becomes `unless-domain`, `ping`/`websocket`-only rules are
//! skipped, and `#$#` arbitrary-CSS rules have no WebKit action so they are
//! not compiled (the Rust engine still applies them via
//! `cosmetic_css_for_host` where a stylesheet is injected).

use serde_json::{json, Value};

use super::engine::FilterEngine;

#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub cosmetic_enabled: bool,
    /// Cap on total emitted rules. Safari/WebKit content-blocker lists are
    /// practically limited; the loader retries with a halved cap if the
    /// engine rejects a list (see app.rs).
    pub max_rules: usize,
    pub drop_regex_rules: bool,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            cosmetic_enabled: true,
            max_rules: 60_000,
            drop_regex_rules: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CompileReport {
    pub network_emitted: usize,
    pub exceptions_emitted: usize,
    pub cosmetic_emitted: usize,
    pub dropped_over_cap: usize,
    pub dropped_regex: usize,
    pub dropped_type_only: usize,
    pub dropped_negated_types: usize,
    pub dropped_css_rules: usize,
    /// Rules broadened because WebKit cannot express both a positive and
    /// a negative domain condition in one trigger (cosmetic only;
    /// network rules use companion exceptions instead).
    pub broadened_rules: usize,
    pub total_emitted: usize,
}

fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '.' | '+' | '?' | '(' | ')' | '|' | '{' | '}' | '[' | ']' | '\\' | '$' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// EasyList pattern → WebKit `url-filter` regex(es).
///
/// WebKit's content-blocker regex subset rejects disjunctions (`|`) —
/// verified empirically ("Disjunctions are not supported yet") — so the
/// ABP separator `^` ("a separator char or end of string") is emitted as
/// a separator character class, plus a companion exact-end rule anchored
/// with `$` when `^` is trailing (or an anchored bare-host pattern needs
/// a host boundary). Patterns therefore yield one or two url-filters.
pub fn pattern_to_url_filters(
    pattern: &str,
    anchor_domain: bool,
    start_anchor: bool,
) -> Vec<String> {
    const SEP: &str = r"[^a-zA-Z0-9_\.\-]";
    let mut re = String::new();
    if anchor_domain {
        re.push_str(r"^https?://([a-z0-9\-]+\.)*");
    } else if start_anchor {
        re.push('^');
    }
    for c in pattern.chars() {
        match c {
            '*' => re.push_str(".*"),
            '^' => re.push_str(SEP),
            _ => re.push_str(&escape_regex_literal(&c.to_string())),
        }
    }
    let mut out = vec![re.clone()];
    if pattern.ends_with('^') {
        // Trailing separator also matches end-of-string: add exact-end rule.
        let core = re.strip_suffix(SEP).unwrap_or(&re);
        out.push(format!("{core}$"));
    } else if anchor_domain
        && !pattern.contains('/')
        && !pattern.ends_with('*')
    {
        // Bare anchored host (`||example.com` or `||example.com/path`):
        // enforce a host boundary in the main rule, plus exact-end rule.
        let main = format!("{re}{SEP}");
        out[0] = main;
        out.push(format!("{re}$"));
    }
    out
}

/// Backwards-compatible single-filter form (first emitted filter).
pub fn pattern_to_url_filter(
    pattern: &str,
    anchor_domain: bool,
    start_anchor: bool,
) -> String {
    pattern_to_url_filters(pattern, anchor_domain, start_anchor)[0].clone()
}

/// Whether a `/regex/` rule survives WebKit's url-filter subset:
/// no alternation, no `(?...)` groups, no backreferences.
pub fn safari_regex_supported(pattern: &str) -> bool {
    let mut in_class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(&next) = chars.peek() {
                    if next.is_ascii_digit() {
                        return false; // backreference
                    }
                    chars.next();
                }
            }
            '[' => in_class = true,
            ']' => in_class = false,
            '|' if !in_class => return false,
            '(' if !in_class => {
                if chars.peek() == Some(&'?') {
                    return false;
                }
            }
            '\n' => return false,
            _ => {}
        }
    }
    true
}

fn rule_priority(rule: &super::engine::NetworkRule) -> u32 {
    // Lower = emitted sooner (protected from the cap).
    let mut p = 100u32;
    if rule.anchor_domain {
        p -= 60;
        if !rule.pattern.contains('/') {
            p -= 20; // bare-domain rules block the most tracker traffic
        }
    }
    if rule.third_party.is_some() {
        p -= 5;
    }
    if !rule.domains.is_empty() {
        p -= 5;
    }
    p
}

pub struct RuleTriggers {
    /// Triggers for the rule's own action (block / ignore-previous-rules).
    pub main: Vec<Value>,
    /// Companion exception triggers cancelling this block on excluded
    /// `$domain=~…` subdomains (emitted in the exceptions phase).
    pub companions: Vec<Value>,
}

fn is_subdomain_or_equal(host: &str, parent: &str) -> bool {
    host == parent
        || host.len() > parent.len()
            && host.ends_with(parent)
            && host.as_bytes()[host.len() - parent.len() - 1] == b'.'
}

/// Build WebKit triggers for one network rule.
///
/// Verified WebKitGTK parser constraints (empirically, via the filter
/// store): a trigger may carry at most one domain condition
/// (`if-domain` XOR `unless-domain`), and `resource-type` arrays with
/// more than one entry are rejected. Multi-type rules therefore expand
/// to one trigger per type, and `$domain=` exclusions inside positive
/// domains become companion `ignore-previous-rules` triggers.
fn triggers_for(
    rule: &super::engine::NetworkRule,
    report: &mut CompileReport,
) -> RuleTriggers {
    let empty = RuleTriggers { main: Vec::new(), companions: Vec::new() };
    if rule.is_regex && !safari_regex_supported(&rule.pattern) {
        report.dropped_regex += 1;
        return empty;
    }
    let url_filters: Vec<String> = if rule.is_regex {
        vec![rule.pattern.clone()]
    } else {
        pattern_to_url_filters(&rule.pattern, rule.anchor_domain, rule.start_anchor)
    };

    // Resource-type variants: one single-entry array per type, or a
    // single typeless variant when unconstrained/broadened.
    let mut type_variants: Vec<Option<&'static str>> = Vec::new();
    if !rule.type_exclusions.is_empty() {
        report.dropped_negated_types += 1;
        type_variants.push(None);
    } else if !rule.types.is_empty() {
        for t in &rule.types {
            if let Some(w) = t.to_webkit() {
                if !type_variants.contains(&Some(w)) {
                    type_variants.push(Some(w));
                }
            }
        }
        if type_variants.is_empty() {
            report.dropped_type_only += 1;
            return empty;
        }
    } else {
        type_variants.push(None);
    }

    let mut shared = serde_json::Map::new();
    shared.insert("url-filter-is-case-sensitive".into(), json!(false));
    match rule.third_party {
        Some(true) => {
            shared.insert("load-type".into(), json!(["third-party"]));
        }
        Some(false) => {
            shared.insert("load-type".into(), json!(["first-party"]));
        }
        None => {}
    }

    // Domain condition for the main triggers.
    let relevant_exclusions: Vec<String> = if rule.domains.is_empty() {
        Vec::new()
    } else {
        rule.domain_exclusions
            .iter()
            .filter(|x| rule.domains.iter().any(|d| is_subdomain_or_equal(x, d)))
            .cloned()
            .collect()
    };
    let mut main_shared = shared.clone();
    if !rule.domains.is_empty() {
        main_shared.insert("if-domain".into(), json!(rule.domains));
    } else if !rule.domain_exclusions.is_empty() {
        main_shared.insert("unless-domain".into(), json!(rule.domain_exclusions));
    }

    let build = |base: &serde_json::Map<String, Value>,
                 url_filters: &[String],
                 type_variants: &[Option<&'static str>]|
     -> Vec<Value> {
        let mut out = Vec::new();
        for uf in url_filters {
            for tv in type_variants {
                let mut trigger = base.clone();
                trigger.insert("url-filter".into(), json!(uf));
                if let Some(w) = tv {
                    trigger.insert("resource-type".into(), json!([w]));
                }
                out.push(Value::Object(trigger));
            }
        }
        out
    };

    let main = build(&main_shared, &url_filters, &type_variants);
    let companions = if relevant_exclusions.is_empty() {
        Vec::new()
    } else {
        let mut comp_shared = shared.clone();
        comp_shared.insert("if-domain".into(), json!(relevant_exclusions));
        build(&comp_shared, &url_filters, &type_variants)
    };
    RuleTriggers { main, companions }
}

/// Compile the whole engine to a WebKit content-blocker JSON string.
pub fn compile(engine: &FilterEngine, opts: &CompileOptions) -> (String, CompileReport) {
    let mut report = CompileReport::default();
    let mut blocks: Vec<&super::engine::NetworkRule> = Vec::new();
    let mut exceptions: Vec<&super::engine::NetworkRule> = Vec::new();
    for rule in &engine.network {
        if rule.exception {
            exceptions.push(rule);
        } else {
            blocks.push(rule);
        }
    }
    blocks.sort_by_key(|r| (rule_priority(r), r.pattern.len()));

    let site_count = engine.site_exceptions.len();
    // Exceptions always fit: reserve room for them (+ site allow-lists).
    // Network blocks are emitted first and cosmetic rules fill whatever
    // budget remains under the cap.
    let reserve = exceptions.len() + site_count + 16;
    let network_budget = opts.max_rules.saturating_sub(reserve);

    let mut rules: Vec<Value> = Vec::new();

    let mut deferred_exceptions: Vec<Value> = Vec::new();
    let mut emitted_network = 0usize;
    for rule in &blocks {
        if emitted_network >= network_budget {
            report.dropped_over_cap += 1;
            continue;
        }
        if rule.is_regex && opts.drop_regex_rules {
            report.dropped_regex += 1;
            continue;
        }
        let triggers = triggers_for(rule, &mut report);
        deferred_exceptions.extend(triggers.companions);
        if !triggers.main.is_empty() {
            // One source rule may expand to separator/exact-end and
            // per-type variants; count source rules in the report.
            emitted_network += 1;
            for trigger in triggers.main {
                if rules.len() >= network_budget + reserve {
                    break;
                }
                rules.push(json!({"trigger": trigger, "action": {"type": "block"}}));
            }
        }
    }
    report.network_emitted = emitted_network;

    if opts.cosmetic_enabled {
        use super::engine::CosmeticKind;
        // Group by selector so `#@#` exceptions can be folded into the
        // hide rule as `unless-domain` (Safari triggers match on URL/
        // domain, not on selector, so an ignore-previous-rules exception
        // for cosmetics would wrongly cancel unrelated blocks).
        let mut hides: Vec<&super::engine::CosmeticRule> = Vec::new();
        let mut exceptions_by_sel: std::collections::HashMap<&str, Vec<&super::engine::CosmeticRule>> =
            std::collections::HashMap::new();
        for rule in &engine.cosmetic {
            match &rule.kind {
                CosmeticKind::Hide => hides.push(rule),
                CosmeticKind::Exception => exceptions_by_sel
                    .entry(rule.selector.as_str())
                    .or_default()
                    .push(rule),
                CosmeticKind::Style(_) => report.dropped_css_rules += 1,
            }
        }
        for rule in hides {
            let sel = rule.selector.as_str();
            if sel.contains('{') || sel.contains('}') || sel.contains('\n') {
                continue;
            }
            let excs = exceptions_by_sel.get(sel);
            // A generic exception (`#@#sel`, all sites) cancels the
            // selector everywhere.
            let generic_exc = excs.map(|v| {
                v.iter().any(|e| e.domains.is_empty() && e.exclusions.is_empty())
            }).unwrap_or(false);
            if generic_exc {
                continue;
            }
            if rules.len() >= network_budget {
                report.dropped_over_cap += 1;
                continue;
            }
            let mut unless: Vec<String> = rule.exclusions.clone();
            if let Some(v) = excs {
                for e in v {
                    for d in &e.domains {
                        if !unless.contains(d) {
                            unless.push(d.clone());
                        }
                    }
                }
            }
            // WebKit allows only one domain condition per trigger.
            // Prune exclusions that cannot affect the positive domains,
            // drop positives cancelled by an equal exclusion, and when a
            // real conflict remains keep if-domain (broader hide).
            let mut positives: Vec<String> = rule
                .domains
                .iter()
                .filter(|d| !unless.contains(*d))
                .cloned()
                .collect();
            if !rule.domains.is_empty() && positives.is_empty() {
                continue; // fully excepted for its own domains
            }
            let mut trigger = json!({
                "url-filter": ".*",
                "url-filter-is-case-sensitive": false,
            });
            let map = trigger.as_object_mut().unwrap();
            if !positives.is_empty() {
                let relevant: Vec<String> = unless
                    .iter()
                    .filter(|x| positives.iter().any(|d| is_subdomain_or_equal(x, d)))
                    .cloned()
                    .collect();
                if !relevant.is_empty() {
                    report.broadened_rules += 1;
                }
                map.insert("if-domain".into(), json!(positives));
                positives.clear();
            } else if !unless.is_empty() {
                map.insert("unless-domain".into(), json!(unless));
            }
            rules.push(json!({
                "trigger": trigger,
                "action": {"type": "css-display-none", "selector": sel},
            }));
            report.cosmetic_emitted += 1;
        }
    }

    for rule in &exceptions {
        if rule.is_regex && opts.drop_regex_rules {
            report.dropped_regex += 1;
            continue;
        }
        let triggers = triggers_for(rule, &mut report);
        if !triggers.main.is_empty() {
            report.exceptions_emitted += 1;
        }
        for trigger in triggers.main {
            rules.push(json!({
                "trigger": trigger,
                "action": {"type": "ignore-previous-rules"},
            }));
        }
    }

    // Companion exceptions for `$domain=` exclusions (must follow the
    // blocks they cancel; emitted with the other exceptions).
    for trigger in deferred_exceptions {
        rules.push(json!({
            "trigger": trigger,
            "action": {"type": "ignore-previous-rules"},
        }));
    }

    // Shield-panel site allow-lists win over everything emitted above.
    for host in &engine.site_exceptions {
        rules.push(json!({
            "trigger": {
                "url-filter": ".*",
                "url-filter-is-case-sensitive": false,
                "if-domain": [host],
            },
            "action": {"type": "ignore-previous-rules"},
        }));
        report.exceptions_emitted += 1;
    }

    report.total_emitted = rules.len();
    (serde_json::to_string(&rules).unwrap_or_else(|_| "[]".to_string()), report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adblock::engine::{parse_filter_list, FilterEngine};

    #[test]
    fn anchored_domain_becomes_host_regex() {
        let filters = pattern_to_url_filters("ads.example.com^", true, false);
        assert_eq!(filters.len(), 2, "{filters:?}"); // separator + exact-end companion
        assert!(filters[0].starts_with(r"^https?://([a-z0-9\-]+\.)*ads\.example\.com"), "{:?}", filters[0]);
        assert!(filters[0].ends_with(r"[^a-zA-Z0-9_\.\-]"), "{:?}", filters[0]);
        assert!(filters[1].ends_with(r"example\.com$"), "{:?}", filters[1]);
        for f in &filters {
            assert!(!f.contains('|'), "WebKit rejects disjunctions: {f}");
        }
    }

    #[test]
    fn bare_domain_gets_boundary() {
        let filters = pattern_to_url_filters("ads.example.com", true, false);
        assert_eq!(filters.len(), 2, "{filters:?}");
        assert!(filters[0].ends_with(r"[^a-zA-Z0-9_\.\-]"), "{:?}", filters[0]);
        assert!(filters[1].ends_with(r"example\.com$"), "{:?}", filters[1]);
    }

    #[test]
    fn regex_alternation_dropped() {
        assert!(safari_regex_supported("adservice-[0-9]+\\.js"));
        assert!(!safari_regex_supported("ads|adservice"));
        assert!(!safari_regex_supported("x(?=y)"));
    }

    #[test]
    fn compile_emits_block_css_and_exception_last() {
        let e = FilterEngine::from_parsed(
            vec![parse_filter_list(
                "||ads.example.com^\n@@||ads.example.com/ok.js^\nexample.com##.ad-slot\n##.generic\n||t.example.net^$third-party,script\n",
                "t",
            )],
            vec![],
        );
        let (json, report) = compile(&e, &CompileOptions::default());
        let v: Value = serde_json::from_str(&json).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(report.network_emitted, 2, "{report:?}");
        assert_eq!(report.cosmetic_emitted, 2, "{report:?}");
        assert_eq!(report.exceptions_emitted, 1, "{report:?}");
        let last = arr.last().unwrap();
        assert_eq!(last["action"]["type"], "ignore-previous-rules");
        let first = &arr[0];
        assert_eq!(first["action"]["type"], "block");
        // cosmetic rules carry selectors
        assert!(arr.iter().any(|r| r["action"]["type"] == "css-display-none" && r["action"]["selector"] == ".ad-slot"));
        assert!(arr.iter().any(|r| r["action"]["type"] == "css-display-none" && r["action"]["selector"] == ".generic"));
        // third-party script rule trigger
        assert!(arr.iter().any(|r| {
            r["trigger"]["load-type"] == json!(["third-party"])
                && r["trigger"]["resource-type"] == json!(["script"])
        }), "{json}");
    }

    #[test]
    fn site_exception_emitted() {
        let e = FilterEngine::from_parsed(
            vec![parse_filter_list("||ads.example.com^\n", "t")],
            vec!["example.com".into()],
        );
        let (json, _) = compile(&e, &CompileOptions::default());
        assert!(json.contains("ignore-previous-rules"));
        assert!(json.contains("example.com"));
    }
}
