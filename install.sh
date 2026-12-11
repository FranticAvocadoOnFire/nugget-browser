#!/bin/sh
# Install Nugget Browser (user-local): binary, gem-globe icon, and .desktop
# entry; registers as the default browser (http/https/html) in
# ~/.config/mimeapps.list.
#
# Usage: ./install.sh [--no-build]
set -eu
cd "$(dirname "$0")"

if [ "${1:-}" != "--no-build" ]; then
    cargo build --release
fi
BIN=""
for cand in target/release/nugget-browser ../nugget/target/release/nugget-browser; do
    if [ -x "$cand" ]; then BIN="$cand"; break; fi
done
test -n "$BIN" || { echo "nugget-browser binary missing — run cargo build --release first" >&2; exit 1; }

install -Dm755 "$BIN" "$HOME/.local/bin/nugget-browser"
install -Dm644 assets/org.greennugget.Browser.svg \
    "$HOME/.local/share/icons/hicolor/scalable/apps/org.greennugget.Browser.svg"
install -Dm644 assets/org.greennugget.Browser.desktop \
    "$HOME/.local/share/applications/org.greennugget.Browser.desktop"

# Register as default browser (idempotent-ish: appends section lines only
# when the handler is not already mentioned in mimeapps.list).
mkdir -p "$HOME/.config"
MIMEAPPS="$HOME/.config/mimeapps.list"
touch "$MIMEAPPS"
for mime in x-scheme-handler/https x-scheme-handler/http text/html application/xhtml+xml; do
    if ! grep -q "^${mime}=" "$MIMEAPPS"; then
        printf '%s=org.greennugget.Browser.desktop\n' "$mime" >> "$MIMEAPPS"
    fi
done

command -v gtk-update-icon-cache >/dev/null 2>&1 && \
    gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
command -v update-desktop-database >/dev/null 2>&1 && \
    update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true

echo "Installed: ~/.local/bin/nugget-browser + icon + desktop entry (default browser registered)"
echo "Launch it as 'Nugget Browser', or run: nugget-browser [--private] [URL...]"
echo "First run works offline with the bundled filter list; run 'nugget-browser --update-filters' for full EasyList/EasyPrivacy/uBlock coverage."
