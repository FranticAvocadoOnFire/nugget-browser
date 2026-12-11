//! Nugget Browser library: adblock engine, settings, and storage.
//! The GTK/WebKit shell lives in the binary (`main.rs` + `app.rs`) so the
//! privacy core can be tested headlessly.

pub mod adblock;
pub mod settings;
pub mod store;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Minimal HTML for the internal `about:nugget` new-tab page.
/// `bookmarks` are (url, title) pairs rendered as chips.
pub fn new_tab_html(bookmarks: &[(String, String)], blocked_rule_total: usize) -> String {
    let mut chips = String::new();
    for (url, title) in bookmarks.iter().take(12) {
        let label = if title.is_empty() { url.as_str() } else { title.as_str() };
        chips.push_str(&format!(
            "<a class=\"chip\" href=\"{}\">{}</a>",
            store::escape_html_attr(url),
            store::escape_html_text(label)
        ));
    }
    if chips.is_empty() {
        chips.push_str("<span class=\"hint\">No bookmarks yet — press Ctrl+D on a page you like.</span>");
    }
    format!(
        r##"<!DOCTYPE html>
<meta charset="utf-8">
<title>New Tab — Nugget Browser</title>
<style>
  body {{ margin:0; font-family: system-ui, sans-serif; background:#0b1512; color:#e6f4ee;
         display:flex; flex-direction:column; align-items:center; padding:12vh 24px 24px; }}
  h1 {{ font-size:34px; margin:0 0 4px; letter-spacing:.5px; }}
  h1 .gem {{ color:#2fd598; }}
  p.sub {{ color:#8fb8a6; margin:0 0 28px; }}
  form {{ width:min(640px,100%); }}
  input {{ width:100%; box-sizing:border-box; padding:14px 18px; font-size:16px; border-radius:999px;
           border:1px solid #1f3a30; background:#10211a; color:#e6f4ee; outline:none; }}
  input:focus {{ border-color:#2fd598; }}
  .chips {{ margin-top:26px; display:flex; flex-wrap:wrap; gap:8px; justify-content:center; max-width:760px; }}
  .chip {{ color:#bff0da; background:#10211a; border:1px solid #1f3a30; padding:7px 13px;
           border-radius:999px; text-decoration:none; font-size:13px; }}
  .chip:hover {{ border-color:#2fd598; }}
  .hint {{ color:#8fb8a6; font-size:13px; }}
  .foot {{ margin-top:34px; color:#5f8271; font-size:12.5px; }}
</style>
<h1><span class="gem">&#9670;</span> Nugget Browser</h1>
<p class="sub">Fast, private, no account. Ads and trackers are blocked before they load.</p>
<form action="https://duckduckgo.com/" method="get">
  <input name="q" type="search" placeholder="Search the web or type an address" autofocus>
</form>
<div class="chips">{chips}</div>
<p class="foot">{blocked_rule_total} filter rules active &middot; built-in adblock &middot; WebKitGTK engine</p>
"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tab_page_renders_and_escapes() {
        let html = new_tab_html(
            &[("https://example.com/?a=1&b=2".into(), "A <B>".into())],
            42,
        );
        assert!(html.contains("Nugget Browser"));
        assert!(html.contains("a=1&amp;b=2"));
        assert!(html.contains("A &lt;B&gt;"));
        assert!(html.contains("42 filter rules"));
    }
}
