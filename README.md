# Nugget Browser

GreenNugget's web browser — a Rust/GTK shell on the system WebKitGTK
engine (blueprint §7), with a **built-in adblocker**: EasyList /
EasyPrivacy / uBlock-style filter lists are downloaded, parsed by a Rust
filter engine, and compiled to WebKit content-blocker rules that block
ads and trackers *before* they load, plus cosmetic filtering that hides
ad slots.

> **Honest scope (blueprint §7.1/§7.4):** this is Nugget's own browser
> *application* — UI, tabs, history, bookmarks, downloads, settings,
> adblock — on someone else's rendering engine, not a new engine.
> Firefox remains the ISO's interim browser until this shell passes the
> §7.4 acceptance bar; Nugget Browser is not yet wired into the ISO
> profile. The shell/engine boundary is kept clean (`src/filter_ffi.rs`,
> `src/app.rs`) for the Phase-2 GTK4/WebKitGTK 6.0 migration.

## Features (v0.1)

- **Built-in adblock (the headline feature)**
  - Default lists: EasyList, EasyPrivacy, uBlock filters — update with
    `nugget-browser --update-filters` or Settings → Privacy & Adblocking
    → *Update filter lists now*. Add your own lists by URL or local path.
  - A small bundled list (major ad/tracker domains + generic cosmetic
    selectors) is always on, so a first run offline still blocks.
  - Network rules, `@@` exceptions, `$third-party`, `$domain=…`,
    resource-type restrictions, `important`, `badfilter`, and regex
    rules are compiled to WebKit content-blocker rules (see *Adblock
    engine* below for the exact supported subset and approximations).
  - Cosmetic rules (`##`, domain-scoped, `#@#` exceptions) compile to
    `css-display-none` rules; `#$#`/`##sel:style(…)` rules are injected
    as user style sheets.
  - **Shield panel** (toolbar icon): per-site block/allow toggle,
    requests-matching-rules and cosmetic-rule counts for the page, and
    compiled-rule totals. Allow-listing a site recompiles and reloads.
- Tabs: add/close/switch, `window.open`/`target=_blank` opens a tab,
  middle-close via the × on each tab. New-tab page with bookmarks and
  the active rule count.
- Address bar resolves hosts or searches (DuckDuckGo default; Startpage,
  Brave, Google, Bing in Settings). Back/forward/reload-stop, zoom
  (Ctrl +, Ctrl −, Ctrl 0), find-in-page with match count, hovered-link
  status bar, loading progress.
- History and bookmarks in SQLite (`~/.local/share/nugget-browser/browser.db`),
  search/clear history, bookmark star (Ctrl+D), bookmarks dialog with
  remove + Netscape HTML export (`--export-bookmarks <path>` also works
  headlessly).
- Downloads to `~/Downloads` with collision-free names, a downloads
  dialog (Ctrl+J) with cancel, and DB-backed history of completed files.
- Private windows (`--private`, or menu → *New Private Window*):
  ephemeral WebKit context, no history/bookmarks/session writes.
- Session restore of open tabs (Settings toggle), keyboard shortcuts
  throughout (Ctrl+T/W/L/R/F/D/J/H, Alt+←/→).
- TLS errors are denied by default; WebRTC and media-stream devices are
  off by default (Settings toggles for WebRTC).
- Registered as a default-browser candidate: `.desktop` entry claims
  http/https/html handlers; `install.sh` sets `mimeapps.list`.

## Adblock engine

```
filter list text ─► engine.rs (parse: network/cosmetic/exception/regex,
                    badfilter, $options) ─► FilterEngine (indexed matcher)
                                          └► webkit.rs (compile)
                                               WebKit content-blocker JSON
                                               (block / css-display-none /
                                                ignore-previous-rules)
                                          ─► filter_ffi.rs
                                               WebKitUserContentFilterStore
                                               (compiled per content hash,
                                                cached under ~/.cache)
```

Enforcement is WebKit's own content blocker (requests never reach the
network), which is the same mechanism Safari extensions use. The Rust
engine additionally powers the shield-panel counters and unit tests.

**Supported syntax:** `||domain^`, `|https://…`, `*`/`^` patterns,
`/regex/` rules, `@@` exceptions, `$third-party`/`~third-party`,
`$domain=a|~b`, types (`script`, `image`, `stylesheet`/`css`, `media`,
`font`, `subdocument`, `xmlhttprequest`, `ping`, `websocket`, `other`,
and negations), `important`, `badfilter`; cosmetic `##sel`,
`domain##sel`, `domain,~domain##sel`, `#@#`, `#$#…`, `##sel:style(…)`.

**Documented approximations / unsupported** (forced by the WebKit rule
vocabulary, counted in the compile report where applicable):

- WebKit trigger regexes support **no alternation** (`|`) and no
  lookaround/backreferences — such `/regex/` rules are dropped at
  compile time (the Rust matcher still evaluates them for counters).
- A trigger carries **one** domain condition (`if-domain` *or*
  `unless-domain`). Network `$domain=` exclusions become companion
  exception rules; cosmetic exclusions that conflict with a positive
  domain are dropped (rule broadens, counted as *broadened*).
- `resource-type` arrays accept a **single** entry in WebKitGTK, and the
  stylesheet token must be spelled `style-sheet` — both verified
  empirically against the filter store. Multi-type rules expand to one
  trigger per type.
- Negated resource types (`~script`) cannot be expressed and broaden.
- `ping`/`websocket`-only rules have no WebKit resource type and are
  skipped at compile time (still matched by the Rust engine).
- `##+js(…)`, `#?#` (xpath) cosmetic rules, and `$redirect=` are
  parsed-and-counted as unsupported, never silently applied.
- Registrable-domain computation (for `$third-party`) uses the last two
  labels, not the full Public Suffix List.
- Compiled output is capped (60,000 source network rules by default,
  prioritising bare-domain rules); if WebKit rejects a list, compilation
  retries with a halved cap and finally without regex rules. Expanded
  variants (separator/exact-end companions, per-type) can push the
  emitted trigger count modestly above the source-rule cap — verified
  accepted by WebKitGTK 2.54 (63,302 emitted rules from the default
  lists).

## Run it (dev host)

```bash
cargo run                      # GUI
cargo run -- --update-filters  # download EasyList/EasyPrivacy/uBlock
cargo run -- --list-filters    # show lists + parsed rule counts
cargo run -- --check-url https://example.com/   # headless smoke check
cargo test                     # engine/store/settings unit tests
./scripts/headless-check.sh    # end-to-end adblock proof (needs display)
./install.sh                   # user-local install + default browser
```

Needs `webkit2gtk-4.1` (+ GTK 3) — e.g. on Arch:
`sudo pacman -S webkit2gtk-4.1`. The GTK4 `webkitgtk-6.0` package exists
in Arch repos, but usable Rust bindings for it do not yet (Phase 2).

`--check-url` loads a URL in a window (WebKitGTK needs a display — use
Wayland/X11 or `xvfb-run`), waits for load-finish plus the page-probe
title, and prints a JSON report (`title`, `matched_requests`,
`cosmetic_rules_for_host`, rule totals). Exit 0 on load, 2 on timeout.

`scripts/headless-check.sh` serves `tests/fixtures/` locally and proves
both mechanisms end-to-end: control run loads `widget-xyz.js` and shows
the ad slot; filtered run (local fixture list) blocks the script and
hides the slot via cosmetic rules.

## Data locations

| What | Where |
|---|---|
| Settings + downloaded filter lists | `~/.config/nugget-browser/` |
| History/bookmarks/downloads (SQLite), session | `~/.local/share/nugget-browser/` |
| Compiled content-blocker JSON + WebKit filter store | `~/.cache/nugget-browser/` |

All overridable via `XDG_CONFIG_HOME` / `XDG_DATA_HOME` /
`XDG_CACHE_HOME`.

## Known limitations

- Software rendering is forced (`HardwareAccelerationPolicy::Never`):
  hardware acceleration produced black frames on Mesa/Wayland in
  testing. Correctness over speed until that WebKitGTK/DMABUF issue is
  understood upstream.
- Startup recompiles the content-blocker JSON from the downloaded lists
  (the WebKit-*compiled* filter is cached by content hash, so engine
  startup after the first run is load-only). With the full default
  lists this adds a few seconds before the first page loads.

## Deliberately out of v1 (blueprint §7.3)

WebExtensions UI, sync/accounts, profile importers, PDF viewer beyond
WebKit's built-in. Extension support is an engine question for Phase 2.

## Layout

```
src/main.rs        CLI (--update-filters/--list-filters/--check-url/…)
src/app.rs         GTK3 shell: windows, tabs, toolbar, shortcuts, wiring
src/dialogs.rs     shield popover, history/bookmarks/downloads/settings
src/filter_ffi.rs  WebKitUserContentFilterStore via sys FFI (finish-in-callback)
src/adblock/       engine.rs (parser+matcher), webkit.rs (compiler), update.rs
src/settings.rs    config JSON, XDG paths, address resolution
src/store.rs       SQLite history/bookmarks/downloads
filters/bundled.txt  always-on offline fallback list
tests/fixtures/    local test page corpus for headless-check.sh
scripts/headless-check.sh
```
