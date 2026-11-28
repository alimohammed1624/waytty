#!/bin/sh
# waytty installer.
#
#   curl -fsSL https://raw.githubusercontent.com/alimohammed1624/waytty/main/install.sh | sh
#
# Installs the waytty binary and, if no supported desktop is installed, labwc,
# foot and swaybg for it to run. Afterwards, `waytty` starts a desktop. The
# binary goes to ~/.local/share/waytty/bin/waytty, which you own, so waytty
# can update itself; the `waytty` command on your PATH is a symlink to it.
# Uses sudo (asking first) for the symlink in /usr/local/bin and the desktop
# when not run as root; without root the symlink goes to ~/.local/bin and the
# desktop is skipped. Re-running it replaces an older root-owned
# /usr/local/bin/waytty with the symlink.
#
# Environment:
#   WAYTTY_VERSION      release tag to install, e.g. v0.1.1 (default: latest)
#   WAYTTY_INSTALL_DIR  where to put the `waytty` symlink (default:
#                       /usr/local/bin with root or sudo, else ~/.local/bin)
#   WAYTTY_DESKTOP      labwc, sway, kde, gnome, weston or none: install it
#                       if needed and make it what plain `waytty` runs
#                       (default: install labwc, or weston where labwc isn't
#                       packaged, only if no desktop is installed; waytty then
#                       picks your own desktop by itself)
#   WAYTTY_NO_SUDO=1    never use sudo
set -eu

repo=alimohammed1624/waytty
issue_mac=https://github.com/$repo/issues/1
marker="# added by the waytty installer"

say() { printf '%s\n' "$*"; }
err() { printf 'waytty-install: error: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

# Fetch URL to stdout (no file) or to FILE.
fetch() {
    if has curl; then
        if [ $# -eq 2 ]; then curl -fsSL -o "$2" "$1"; else curl -fsSL "$1"; fi
    elif has wget; then
        if [ $# -eq 2 ]; then wget -q -O "$2" "$1"; else wget -q -O - "$1"; fi
    else
        err "need curl or wget"
    fi
}

# Whether /dev/tty can be opened (stdin is the curl pipe, so prompts use it).
have_tty() { (true </dev/tty) 2>/dev/null; }

# Run as root: directly, or with sudo once root_ok has said yes. Never lets
# the command read the script from stdin.
as_root() {
    if [ "$is_root" = yes ]; then "$@" </dev/null; else sudo "$@" </dev/null; fi
}

# Decide whether we can act as root. $1 says what for, $2 what saying no means.
root_ok() {
    [ "$is_root" = yes ] && return 0
    [ "$sudo_state" = unknown ] || { [ "$sudo_state" = yes ]; return; }
    sudo_state=no
    if [ "${WAYTTY_NO_SUDO:-}" = 1 ] || ! has sudo; then return 1; fi
    if sudo -n true </dev/null >/dev/null 2>&1; then
        say "Using sudo to $1."
        sudo_state=yes
        return 0
    fi
    have_tty || return 1
    say "sudo is needed to $1${2:+ (answer n to $2)}."
    printf 'Use sudo? [Y/n] ' >/dev/tty
    read -r answer </dev/tty || answer=n
    case $answer in
        '' | [Yy]*) ;;
        *) return 1 ;;
    esac
    # sudo prompts on the terminal; its stdin must not be the script.
    # shellcheck disable=SC2024
    if sudo -v </dev/tty; then sudo_state=yes; return 0; fi
    say "sudo failed; continuing without it."
    return 1
}

# Desktop presets: the programs `waytty --desktop NAME` runs (keep in sync
# with Desktop::programs in src/session.rs).
desktop_programs() {
    case $1 in
        labwc) echo labwc ;;
        sway) echo sway ;;
        kde) echo dbus-run-session startplasma-wayland ;;
        gnome) echo dbus-run-session gnome-shell pipewire wireplumber dconf ;;
        weston) echo weston ;;
    esac
}
desktop_installed() {
    for p in $(desktop_programs "$1"); do has "$p" || return 1; done
}

# Packages for desktop $1 with package manager $pm (a terminal app, foot,
# comes with every desktop).
desktop_packages() {
    case $pm:$1 in
        *:labwc) echo labwc foot swaybg ;;
        *:sway) echo sway foot swaybg ;;
        *:weston) echo weston ;;
        apt:kde) echo plasma-workspace kwin-wayland dbus foot ;;
        dnf:kde) echo plasma-workspace kwin dbus-daemon foot ;;
        pacman:kde) echo plasma-workspace kwin dbus foot ;;
        zypper:kde) echo plasma6-workspace kwin6 dbus-1 foot ;;
        apt:gnome) echo gnome-shell pipewire wireplumber dconf-cli dbus foot ;;
        dnf:gnome) echo gnome-shell pipewire wireplumber dconf dbus-daemon foot ;;
        pacman:gnome) echo gnome-shell pipewire wireplumber dconf dbus foot ;;
        zypper:gnome) echo gnome-shell pipewire wireplumber dconf dbus-1 foot ;;
    esac
}

install_packages() {
    case $pm in
        apt)
            as_root env DEBIAN_FRONTEND=noninteractive apt-get update -qq &&
                as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@"
            ;;
        dnf) as_root dnf install -y -q "$@" ;;
        pacman)
            # A fresh system may have no package database yet.
            as_root pacman -S --needed --noconfirm "$@" 2>/dev/null ||
                as_root pacman -Syu --needed --noconfirm "$@"
            ;;
        zypper) as_root zypper --non-interactive --quiet install "$@" ;;
    esac
}

# Make sure a new shell finds $1 on PATH: add a line to the shell rc files.
add_to_path() {
    dir=$1
    case $dir in "$HOME"/*) shown="\$HOME/${dir#"$HOME"/}" ;; *) shown=$dir ;; esac
    line="case \":\$PATH:\" in *\":$shown:\"*) ;; *) export PATH=\"$shown:\$PATH\" ;; esac $marker"
    added=""
    for rc in "$HOME/.profile" "$HOME/.bash_profile" "$HOME/.bashrc" "$HOME/.zshrc"; do
        case $rc in
            */.profile) ;;
            */.zshrc) [ -e "$rc" ] || case ${SHELL:-} in */zsh) ;; *) continue ;; esac ;;
            *) [ -e "$rc" ] || continue ;;
        esac
        if [ -e "$rc" ] && grep -qF "$line" "$rc"; then continue; fi
        printf '\n%s\n' "$line" >>"$rc" && added="$added ${rc#"$HOME"/}"
    done
    [ -z "$added" ] || say "Added $dir to PATH in:$added"
}

main() {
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
    : "${HOME:?HOME is not set}"

    desktop=${WAYTTY_DESKTOP:-}
    case $desktop in
        '' | labwc | sway | kde | gnome | weston | none) ;;
        *) err "WAYTTY_DESKTOP must be labwc, sway, kde, gnome, weston or none, not '$desktop'" ;;
    esac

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
    name=waytty-$version-$target
    url=https://github.com/$repo/releases/download/$tag/$name.tar.gz

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 130' INT TERM

    say "Downloading waytty $tag for $target"
    fetch "$url" "$tmp/$name.tar.gz" || err "download failed: $url"
    fetch "$url.sha256" "$tmp/$name.tar.gz.sha256" || err "download failed: $url.sha256"
    if has sha256sum; then
        (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256" >/dev/null) || err "sha256 mismatch for $name.tar.gz"
    elif has shasum; then
        (cd "$tmp" && shasum -a 256 -c "$name.tar.gz.sha256" >/dev/null) || err "sha256 mismatch for $name.tar.gz"
    else
        err "need sha256sum or shasum to verify the download"
    fi
    say "Checksum OK"
    tar -xzf "$tmp/$name.tar.gz" -C "$tmp"

    # Which desktop, if any, needs installing.
    if [ -z "$desktop" ]; then
        desktop=labwc
        for d in labwc sway kde gnome weston; do
            if desktop_installed "$d"; then desktop=$d; break; fi
        done
    fi
    pm=""
    for p in apt-get:apt dnf:dnf pacman:pacman zypper:zypper; do
        if has "${p%%:*}"; then pm=${p#*:}; break; fi
    done
    pkgs=""
    if [ "$desktop" != none ] && ! desktop_installed "$desktop"; then
        pkgs=$(desktop_packages "$desktop")
    fi

    installed_desktop=no
    is_root=no
    [ "$(id -u)" = 0 ] && is_root=yes
    sudo_state=unknown

    # The binary, where its owner can replace it: waytty updates itself.
    data=${XDG_DATA_HOME:-$HOME/.local/share}
    case $data in /*) ;; *) data=$HOME/.local/share ;; esac
    bin_dir=$data/waytty/bin
    mkdir -p "$bin_dir"
    cp "$tmp/$name/waytty" "$bin_dir/.waytty.tmp"
    chmod 755 "$bin_dir/.waytty.tmp"
    mv -f "$bin_dir/.waytty.tmp" "$bin_dir/waytty"
    say "Installed $bin_dir/waytty"

    # The command on PATH: a symlink to the binary.
    if [ -n "${WAYTTY_INSTALL_DIR:-}" ]; then
        install_dir=$WAYTTY_INSTALL_DIR
        use_root=no
        if ! mkdir -p "$install_dir" 2>/dev/null || [ ! -w "$install_dir" ]; then
            root_ok "link waytty into $install_dir" || err "cannot write to $install_dir"
            use_root=yes
        fi
    else
        why="link waytty into /usr/local/bin"
        [ -z "$pkgs" ] || [ -z "$pm" ] || why="$why and $(echo "$pkgs" | sed 's/ /, /g') with $pm"
        if root_ok "$why" "install to ~/.local/bin, without a desktop"; then
            install_dir=/usr/local/bin
            use_root=yes
        else
            install_dir=$HOME/.local/bin
            use_root=no
        fi
    fi
    run() { if [ "$use_root" = yes ]; then as_root "$@"; else "$@"; fi; }
    run mkdir -p "$install_dir"
    link=$install_dir/waytty
    if [ "$link" != "$bin_dir/waytty" ]; then
        was=""
        if [ -f "$link" ] && [ ! -L "$link" ]; then was=" (replacing the older binary there)"; fi
        run ln -sfn "$bin_dir/waytty" "$link"
        say "Linked $link -> $bin_dir/waytty$was"
    fi
    # An older per-user install would shadow this one.
    old=$HOME/.local/bin/waytty
    if [ "$install_dir" = /usr/local/bin ] && { [ -f "$old" ] || [ -L "$old" ]; }; then
        rm -f "$old" && say "Removed the older $old"
    fi
    # An older root-owned binary that this run couldn't replace.
    if [ "$install_dir" != /usr/local/bin ] && [ -f /usr/local/bin/waytty ] && [ ! -L /usr/local/bin/waytty ]; then
        say "Note: the older /usr/local/bin/waytty may come first on your PATH; remove it with: sudo rm /usr/local/bin/waytty"
    fi

    # The desktop.
    if [ "$desktop" = none ]; then
        :
    elif [ -z "$pkgs" ] && [ -n "${WAYTTY_DESKTOP:-}" ]; then
        say "Desktop: $desktop (already installed)"
    elif [ -z "$pkgs" ]; then
        say "Desktop: waytty picks yours when it starts (a desktop is already installed)"
    elif [ -z "$pm" ]; then
        say "No supported package manager found, so no desktop was installed; install $(desktop_programs "$desktop") yourself."
        desktop=none
    elif ! root_ok "install $pkgs with $pm" "skip the desktop"; then
        alt=""
        [ -n "${WAYTTY_DESKTOP:-}" ] || [ "$desktop" != labwc ] || alt=" (or, where labwc isn't packaged: weston)"
        say "No root or sudo, so no desktop was installed; ask an admin to install: $pkgs$alt"
        desktop=none
    else
        # Some distros (Ubuntu 22.04, Debian 12) don't package labwc. Unless
        # it was asked for, use Weston there: their sway (1.7) won't run as
        # root, and Weston's panel has a terminal launcher.
        candidates=$desktop
        [ -n "${WAYTTY_DESKTOP:-}" ] || [ "$desktop" != labwc ] || candidates="labwc weston"
        desktop=none
        for d in $candidates; do
            pkgs=$(desktop_packages "$d")
            say "Installing $pkgs with $pm (this can take a few minutes)..."
            # shellcheck disable=SC2086 # $pkgs is a list of package names
            if install_packages $pkgs >"$tmp/pkg.log" 2>&1 && desktop_installed "$d"; then
                desktop=$d
                installed_desktop=yes
                break
            fi
            [ "$d" != labwc ] || [ "$candidates" = labwc ] || say "Could not install labwc here; trying weston instead."
        done
        if [ "$desktop" = none ]; then
            tail -n 20 "$tmp/pkg.log"
            say "Installing $pkgs failed (output above), so no desktop was installed."
        else
            say "Desktop: $desktop installed"
        fi
    fi
    # Pin the desktop only when it was asked for or installed here. Otherwise
    # waytty picks the user's own desktop when it starts (see the README).
    pin_why=""
    if [ "$desktop" != none ]; then
        if [ -n "${WAYTTY_DESKTOP:-}" ]; then
            pin_why="WAYTTY_DESKTOP=$desktop was given"
        elif [ "$installed_desktop" = yes ]; then
            pin_why="no desktop was installed, so the installer installed $desktop"
        fi
    fi
    if [ -n "$pin_why" ]; then
        conf=${XDG_CONFIG_HOME:-$HOME/.config}/waytty
        mkdir -p "$conf" && printf '%s\n' \
            "# Desktop that plain \`waytty\` runs. Written by the waytty installer because" \
            "# $pin_why. Delete this file to let waytty pick your own desktop." \
            "desktop=$desktop" >"$conf/desktop"
    fi

    # PATH.
    cmd=waytty
    case ":$PATH:" in
        *":$install_dir:"*) ;;
        *)
            cmd=$install_dir/waytty
            add_to_path "$install_dir"
            ;;
    esac

    say ""
    say "Done. From kitty (or another terminal with kitty graphics), run:  waytty"
    [ "$cmd" = waytty ] || say "In this shell, until you open a new one:  $cmd"
    say "Quit with Ctrl+Alt+Shift+Q. More: $cmd --help"
}

main "$@"
