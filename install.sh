#!/bin/sh
# waytty installer.
#
#   curl -fsSL https://raw.githubusercontent.com/alimohammed1624/waytty/main/install.sh | sh
#
# Environment:
#   WAYTTY_VERSION      release tag to install, e.g. v0.1.0 (default: latest)
#   WAYTTY_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#
# Downloads a prebuilt release from GitHub, checks its sha256 and installs
# it without sudo. Then reports any missing runtime libraries.
set -eu

repo=alimohammed1624/waytty
issue_mac=https://github.com/$repo/issues/1

say() { printf '%s\n' "$*"; }
err() { printf 'waytty-install: error: %s\n' "$*" >&2; exit 1; }

# Fetch URL to stdout (no file) or to FILE.
fetch() {
    if command -v curl >/dev/null 2>&1; then
        if [ $# -eq 2 ]; then curl -fsSL -o "$2" "$1"; else curl -fsSL "$1"; fi
    elif command -v wget >/dev/null 2>&1; then
        if [ $# -eq 2 ]; then wget -q -O "$2" "$1"; else wget -q -O - "$1"; fi
    else
        err "need curl or wget"
    fi
}

os=$(uname -s)
if [ "$os" != Linux ]; then
    say "waytty runs on Linux only: it is the server end of a remote desktop." >&2
    say "On $os, use it as a client: ssh from kitty (or another terminal with" >&2
    say "the kitty graphics protocol) into a Linux machine and install waytty there." >&2
    say "Running a Mac as the server is tracked in $issue_mac" >&2
    exit 1
fi

case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) err "no prebuilt binary for $(uname -m); build from source: https://github.com/$repo#build-from-source" ;;
esac
if ls /lib/ld-musl-* >/dev/null 2>&1 && ! ls /lib*/ld-linux-* /lib/*/ld-linux-* >/dev/null 2>&1; then
    err "prebuilt binaries need glibc (this looks like a musl system); build from source: https://github.com/$repo#build-from-source"
fi
target=$arch-unknown-linux-gnu

if [ -n "${WAYTTY_VERSION:-}" ]; then
    tag=$WAYTTY_VERSION
    case $tag in v*) ;; *) tag=v$tag ;; esac
else
    tag=$(fetch "https://api.github.com/repos/$repo/releases/latest" |
        sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1) ||
        tag=
    [ -n "$tag" ] || err "could not find the latest release; set WAYTTY_VERSION=vX.Y.Z"
fi
version=${tag#v}

install_dir=${WAYTTY_INSTALL_DIR:-${HOME:?HOME is not set}/.local/bin}
name=waytty-$version-$target
url=https://github.com/$repo/releases/download/$tag/$name.tar.gz

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT TERM

say "Downloading waytty $tag for $target"
fetch "$url" "$tmp/$name.tar.gz" || err "download failed: $url"
fetch "$url.sha256" "$tmp/$name.tar.gz.sha256" || err "download failed: $url.sha256"

if command -v sha256sum >/dev/null 2>&1; then
    (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256" >/dev/null) || err "sha256 mismatch for $name.tar.gz"
elif command -v shasum >/dev/null 2>&1; then
    (cd "$tmp" && shasum -a 256 -c "$name.tar.gz.sha256" >/dev/null) || err "sha256 mismatch for $name.tar.gz"
else
    err "need sha256sum or shasum to verify the download"
fi
say "Checksum OK"

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$install_dir"
cp "$tmp/$name/waytty" "$install_dir/.waytty.tmp"
chmod 755 "$install_dir/.waytty.tmp"
mv -f "$install_dir/.waytty.tmp" "$install_dir/waytty"
say "Installed $install_dir/waytty"

# Runtime libraries.
ldcache=$(
    for l in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
        if command -v "$l" >/dev/null 2>&1; then "$l" -p 2>/dev/null && break; fi
    done
) || ldcache=
has_lib() {
    if [ -n "$ldcache" ]; then
        printf '%s\n' "$ldcache" | grep -q "^[[:space:]]*$1 "
    else
        for d in /lib /lib64 /usr/lib /usr/lib64 /lib/$arch-linux-gnu /usr/lib/$arch-linux-gnu; do
            [ -e "$d/$1" ] && return 0
        done
        return 1
    fi
}

if command -v apt-get >/dev/null 2>&1; then
    pm="sudo apt-get install"; p_xkb=libxkbcommon0; p_data=xkb-data; p_pw=libpipewire-0.3-0
elif command -v dnf >/dev/null 2>&1; then
    pm="sudo dnf install"; p_xkb=libxkbcommon; p_data=xkeyboard-config; p_pw=pipewire-libs
elif command -v pacman >/dev/null 2>&1; then
    pm="sudo pacman -S"; p_xkb=libxkbcommon; p_data=xkeyboard-config; p_pw=libpipewire
elif command -v zypper >/dev/null 2>&1; then
    pm="sudo zypper install"; p_xkb=libxkbcommon0; p_data=xkeyboard-config; p_pw=libpipewire-0_3-0
else
    pm=""; p_xkb="libxkbcommon"; p_data="xkeyboard-config"; p_pw="libpipewire (0.3 API)"
fi

missing=""
if ! has_lib libxkbcommon.so.0; then
    missing=$p_xkb
elif [ ! -d /usr/share/X11/xkb ]; then
    missing=$p_data
fi
if [ -n "$missing" ]; then
    say ""
    say "WARNING: waytty needs libxkbcommon.so.0 and the XKB data, which are missing. Install:"
    if [ -n "$pm" ]; then say "  $pm $missing"; else say "  $missing"; fi
fi
if ! has_lib libpipewire-0.3.so.0; then
    say ""
    say "Note: libpipewire-0.3.so.0 is not installed. It is only needed for"
    say "--desktop gnome (which also needs gnome-shell, pipewire and wireplumber):"
    if [ -n "$pm" ]; then say "  $pm $p_pw"; else say "  $p_pw"; fi
fi

case ":$PATH:" in
    *":$install_dir:"*) cmd=waytty ;;
    *)
        cmd=$install_dir/waytty
        say ""
        say "WARNING: $install_dir is not on your PATH. Add it, e.g.:"
        say "  echo 'export PATH=\"$install_dir:\$PATH\"' >> ~/.profile"
        ;;
esac

say ""
say "Next steps:"
say "  1. Install a nested desktop and a terminal app, e.g. labwc and foot"
say "     (or sway, KDE Plasma 6, GNOME; see https://github.com/$repo#desktops)."
say "  2. From kitty (or another terminal with the kitty graphics protocol),"
say "     ssh into this machine and run:  $cmd --desktop labwc"
say "  3. Quit with Ctrl+Alt+Shift+Q.  Help: $cmd --help"
