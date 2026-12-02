#!/bin/sh
# Installs Spotlight for this user, without root, from the folder this script is in: the
# Linux download, unpacked, or dist/linux after scripts/package-linux.sh.
#
#   ./install.sh              install, or update an installed copy (settings stay)
#   ./install.sh --uninstall  take the install away again (settings stay)
#
# Installing puts the program in ~/.local/bin, its launcher entry in
# ~/.local/share/applications and its icon in ~/.local/share/icons. The entry's file name is
# the app id the window gives the desktop, in src/window_chrome_linux.rs, which is how the
# desktop matches the window to its launcher and icon.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
id="com.beroris.spotlight"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/bin"
program="$bin/spotlight"
entry="$data/applications/$id.desktop"
sizes="48 64 128 256 512"

refresh() {
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$data/applications" 2>/dev/null || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$data/icons/hicolor" 2>/dev/null || true
}

# A copy that's running quits first, so the file can be replaced.
[ -x "$program" ] && "$program" --quit || true

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$program" "$entry" "$data/icons/$id.png" "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/$id.desktop"
    for size in $sizes; do
        rm -f "$data/icons/hicolor/${size}x${size}/apps/$id.png"
    done
    refresh
    echo "Spotlight is uninstalled. Its settings are still in $data/spotlight."
    exit 0
fi

mkdir -p "$bin" "$data/applications" "$data/icons"
install -m 755 "$here/spotlight" "$program"
if [ -f "$here/icons/512.png" ]; then
    for size in $sizes; do
        mkdir -p "$data/icons/hicolor/${size}x${size}/apps"
        install -m 644 "$here/icons/$size.png" "$data/icons/hicolor/${size}x${size}/apps/$id.png"
    done
    rm -f "$data/icons/$id.png"
else
    install -m 644 "$here/icons/whole.png" "$data/icons/$id.png"
fi
# The full path, as ~/.local/bin isn't on every PATH. Quoted, as a path may have spaces in
# it, with two backslashes before what the quotes don't cover.
quoted=$(printf '%s' "$program" | sed 's/\\/\\\\\\\\/g; s/["$`]/\\\\&/g')
{ sed '/^Exec=/d' "$here/$id.desktop"; printf 'Exec="%s"\n' "$quoted"; } > "$entry"
refresh

echo "Installed Spotlight for $(id -un): $program"
case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "$bin isn't on your PATH, so start Spotlight from the launcher, or by its full path." ;;
esac
