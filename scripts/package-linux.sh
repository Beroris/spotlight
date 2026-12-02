#!/bin/sh
# Builds Spotlight for Linux into dist/linux/, and the release download
# dist/Spotlight-<version>-Linux-<arch>.tar.gz from it. Run it on Linux.
#
#   scripts/package-linux.sh              build only
#   scripts/package-linux.sh --install    build, then install for this user, without root
#   scripts/package-linux.sh --uninstall  take that install away again (settings stay)
#
# Installing is scripts/install-linux.sh, which also goes into the download as install.sh.
#
# Building needs a C compiler and the development files for ALSA, OpenSSL, fontconfig,
# Wayland and xkbcommon. On Debian or Ubuntu:
#   sudo apt install build-essential libasound2-dev libssl-dev libfontconfig-dev libwayland-dev libxkbcommon-dev
set -eu

cd "$(dirname "$0")/.."

if [ "${1:-}" = "--uninstall" ]; then
    exec sh scripts/install-linux.sh --uninstall
fi

id="com.beroris.spotlight"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
sizes="48 64 128 256 512"

cargo build --release

stage="dist/linux"
rm -rf "$stage"
mkdir -p "$stage/icons"
cp target/release/Spotlight "$stage/spotlight"

# The launcher's icon, from the logo, at the sizes desktops ask for. Whichever of these tools
# is there does the resizing. With none, the logo is installed whole, which works as well.
resize() {
    if command -v magick >/dev/null 2>&1; then
        magick assets/spotlight-logo.png -resize "$1x$1" "$2"
    elif command -v convert >/dev/null 2>&1; then
        convert assets/spotlight-logo.png -resize "$1x$1" "$2"
    else
        python3 -c 'import sys; from PIL import Image; Image.open("assets/spotlight-logo.png").resize((int(sys.argv[1]),) * 2, Image.LANCZOS).save(sys.argv[2])' "$1" "$2" 2>/dev/null
    fi
}
for size in $sizes; do
    resize "$size" "$stage/icons/$size.png" || { rm -f "$stage"/icons/*.png; break; }
done
cp assets/spotlight-logo.png "$stage/icons/whole.png"

# The launcher entry. install.sh puts the program's full path in Exec.
cat > "$stage/$id.desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=Spotlight
GenericName=Music Player
Comment=Play your Spotify music
Exec=spotlight
Icon=$id
Terminal=false
Categories=AudioVideo;Audio;Player;
StartupWMClass=$id
StartupNotify=true
ENTRY

cp scripts/install-linux.sh "$stage/install.sh"
chmod 755 "$stage/install.sh" "$stage/spotlight"

# The download: the same folder, named for the version, packed.
archive="dist/Spotlight-$version-Linux-$(uname -m).tar.gz"
rm -f "$archive"
tar -czf "$archive" -C dist --transform "s|^linux|Spotlight-$version|" linux

echo "Built $stage/spotlight and $archive"
[ "${1:-}" = "--install" ] || exit 0

sh "$stage/install.sh"
