#!/bin/sh
# End-to-end adblock proof for Nugget Browser (blueprint §7 test corpus).
#
# Serves tests/fixtures/ over a local HTTP server and loads it twice with
# `nugget-browser --check-url`:
#   1. control  — fixture filter list disabled: the ad script must LOAD
#                 and the ad slot must be VISIBLE.
#   2. filtered — local fixture list enabled: the ad script must be
#                 BLOCKED (WebKit content blocker) and the ad slot
#                 HIDDEN (cosmetic css-display-none rule).
#
# Needs a display for WebKitGTK (Wayland/X11) or xvfb-run:
#   xvfb-run -a ./scripts/headless-check.sh
# Usage: ./scripts/headless-check.sh [port]
set -eu
cd "$(dirname "$0")/.."

PORT="${1:-18099}"
BIN="${BIN:-target/debug/nugget-browser}"
if [ ! -x "$BIN" ]; then
    cargo build
fi
BIN="$(pwd)/${BIN#./}"

TMP="$(mktemp -d)"
SERVER_PID=""
cleanup() {
    [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

python3 -m http.server "$PORT" --bind 127.0.0.1 --directory tests/fixtures >/dev/null 2>&1 &
SERVER_PID=$!
sleep 1

mkdir -p "$TMP/config/nugget-browser" "$TMP/data" "$TMP/cache"
cat > "$TMP/fixture-filters.txt" <<'EOF'
! Fixture list for headless-check.sh
||127.0.0.1^$script
127.0.0.1##.fixture-ad-slot
EOF

write_config() {
    # $1 = fixture list enabled true/false
    cat > "$TMP/config/nugget-browser/config.json" <<EOF
{
  "homepage": "about:nugget",
  "search_engine": "duckduckgo",
  "restore_session": false,
  "javascript_enabled": true,
  "webrtc_enabled": false,
  "cosmetic_enabled": true,
  "filter_lists": [
    {"name": "FixtureList", "url": "$TMP/fixture-filters.txt", "enabled": $1}
  ],
  "site_exceptions": [],
  "last_filter_update": null
}
EOF
}

run_check() {
    XDG_CONFIG_HOME="$TMP/config" \
    XDG_DATA_HOME="$TMP/data" \
    XDG_CACHE_HOME="$TMP/cache" \
    timeout 60 "$BIN" --check-url "http://127.0.0.1:$PORT/test-page.html"
}

echo "== control run (fixture list disabled, expect AD_LOADED + COSMETIC_VISIBLE) =="
write_config false
CONTROL="$(run_check)"
echo "$CONTROL"
case "$CONTROL" in
    *'"title":"NUGGETTEST:AD_LOADED:COSMETIC_VISIBLE"'*) ;;
    *) echo "FAIL: control run did not load/visible as expected" >&2; exit 1 ;;
esac

echo "== filtered run (expect AD_BLOCKED + COSMETIC_HIDDEN) =="
write_config true
FILTERED="$(run_check)"
echo "$FILTERED"
case "$FILTERED" in
    *'"title":"NUGGETTEST:AD_BLOCKED:COSMETIC_HIDDEN"'*) ;;
    *) echo "FAIL: filtered run was not blocked/hidden as expected" >&2; exit 1 ;;
esac

echo "PASS: adblock network + cosmetic filtering verified end-to-end"
