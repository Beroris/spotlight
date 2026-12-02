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

# A program built the plain way needs the glibc of the machine that built it. With Zig and
# cargo-zigbuild (cargo install --locked cargo-zigbuild) on the PATH, it's built against
# glibc 2.35 instead, so the download runs on Ubuntu 22.04 and other systems that old or newer.
# It still links this machine's own ALSA, OpenSSL and fontconfig, which every one of those has.
glibc="2.35"
if command -v zig >/dev/null 2>&1 && command -v cargo-zigbuild >/dev/null 2>&1; then
    triple="$(uname -m)-unknown-linux-gnu"
    multiarch="/usr/lib/$(uname -m)-linux-gnu"
    CARGO_TARGET_DIR=target-zig \
    PKG_CONFIG_ALLOW_CROSS=1 \
    RUSTFLAGS="-L native=$multiarch -C link-arg=-Wl,--allow-shlib-undefined" \
    env "CFLAGS_$(echo "$triple" | tr - _)=-idirafter /usr/include/$(uname -m)-linux-gnu" \
        cargo zigbuild --release --locked --target "$triple.$glibc"
    built="target-zig/$triple/release/Spotlight"
else
    echo "Zig or cargo-zigbuild isn't installed, so this build needs glibc $(ldd --version | head -n 1 | awk '{print $NF}') or newer."
    cargo build --release
    built="target/release/Spotlight"
fi

stage="dist/linux"
rm -rf "$stage"
mkdir -p "$stage/icons"
cp "$built" "$stage/spotlight"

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
