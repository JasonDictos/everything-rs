#!/usr/bin/env bash
# ffind installer: builds from source with cargo and installs the `ffind` binary.
#
#   ./install.sh               install to /usr/local/bin (uses sudo if needed)
#   ./install.sh --user        install to ~/.local/bin
#   ./install.sh --prefix DIR  install to DIR/bin
#   ./install.sh --setcap      also grant cap_dac_read_search, so a normal user gets the
#                              raw ext4 index (single-user machines only, see USAGE.md)
#   ./install.sh --service     also install and start the daemon (systemd ffind.service)
#                              and add you to the "ffind" group, whose members search
#                              the index without sudo and see every file name
#   ./install.sh --tray        also build and install the tray search app (needs the Qt 6
#                              development packages) and start it at login
#   ./install.sh --prebuilt F  install the ffind binary F instead of building one (for
#                              machines without a Rust toolchain: build elsewhere, copy)
#   ./install.sh --uninstall   remove the binaries, the service and the cached databases
set -euo pipefail

prefix=/usr/local
setcap=0
service=0
prebuilt=""
tray=0
uninstall=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --user) prefix="$HOME/.local" ;;
        --prefix) prefix="${2:?--prefix needs a directory}"; shift ;;
        --setcap) setcap=1 ;;
        --service) service=1 ;;
        --tray) tray=1 ;;
        --prebuilt) prebuilt="$(realpath "${2:?--prebuilt needs a file}")"; shift ;;
        --uninstall) uninstall=1 ;;
        -h|--help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

bindir="$prefix/bin"
dest="$bindir/ffind"
cd "$(dirname "$0")"

# Run a command directly if we can write the target, otherwise through sudo.
as_needed() {
    if [[ -w "$bindir" || ( ! -e "$bindir" && -w "$(dirname "$bindir")" ) ]]; then "$@"; else sudo "$@"; fi
}

unit=/etc/systemd/system/ffind.service
if [[ $uninstall -eq 1 ]]; then
    if [[ -e $unit ]]; then
        sudo systemctl disable --now ffind.service 2>/dev/null || true
        sudo rm -f "$unit"
        sudo systemctl daemon-reload
        if getent group ffind >/dev/null; then sudo groupdel ffind || true; fi
    fi
    as_needed rm -f "$dest" "$bindir/ffind-tray" "$prefix/share/applications/ffind-tray.desktop"
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/ffind-tray.desktop"
    rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/ffind"
    if [[ -d /var/cache/ffind ]]; then sudo rm -rf /var/cache/ffind; fi
    echo "removed $dest and cached databases"
    exit 0
fi

[[ "$(uname -s)" == Linux ]] || { echo "ffind only supports Linux" >&2; exit 1; }
if [[ -n "$prebuilt" ]]; then
    "$prebuilt" --help >/dev/null || { echo "$prebuilt does not run on this machine" >&2; exit 1; }
    built="$prebuilt"
else
    command -v cargo >/dev/null || {
        echo "cargo not found: install Rust from https://rustup.rs and re-run," >&2
        echo "or build ffind on another machine and use --prebuilt FILE" >&2
        exit 1
    }
    echo "building ffind (release)..."
    cargo build --release --locked -p ffind
    built=target/release/ffind
fi
as_needed mkdir -p "$bindir"
as_needed install -m 755 "$built" "$dest"
echo "installed $dest"

if [[ $setcap -eq 1 ]]; then
    command -v setcap >/dev/null || { echo "setcap not found (package libcap2-bin / libcap)" >&2; exit 1; }
    sudo setcap cap_dac_read_search+ep "$dest"
    echo "granted cap_dac_read_search to $dest"
fi

# Root will run this binary: refuse unless only root can replace it. (With --user, say,
# any program running as you could otherwise swap in its own binary and become root.)
root_only() {
    local p="$1"
    while :; do
        [[ -e "$p" ]] || return 1
        [[ "$(stat -c %u "$p")" == 0 ]] || { echo "$p is not owned by root" >&2; return 1; }
        (( 0$(stat -c %a "$p") & 022 )) && { echo "$p is writable by others than root" >&2; return 1; }
        [[ "$p" == / ]] && return 0
        p="$(dirname "$p")"
    done
}

if [[ $service -eq 1 ]]; then
    command -v systemctl >/dev/null || { echo "systemctl not found: --service needs systemd" >&2; exit 1; }
    if ! root_only "$(realpath "$dest")"; then
        echo "--service: the daemon runs as root, so its binary must be one only root can change." >&2
        echo "Install to a root-owned prefix (the default, /usr/local) to use --service." >&2
        exit 1
    fi
    sed "s|/usr/local/bin/ffind|$dest|" contrib/ffind.service | sudo tee "$unit" >/dev/null
    sudo mkdir -p /var/cache/ffind
    # Like the docker group: members search the index and see every file name on the
    # machine; nobody else can open the socket.
    getent group ffind >/dev/null || sudo groupadd --system ffind
    me="${SUDO_USER:-$USER}"
    if [[ "$me" != root ]] && ! id -nG "$me" | tr ' ' '\n' | grep -qx ffind; then
        sudo usermod -aG ffind "$me"
        echo "added $me to the ffind group: log in again (or run: newgrp ffind) for it to take effect"
    fi
    sudo systemctl daemon-reload
    sudo systemctl enable --now ffind.service
    echo "started ffind.service (journalctl -u ffind to see it)"
fi

if [[ $tray -eq 1 ]]; then
    echo "building ffind-tray (release)..."
    if ! cargo build --release --locked -p ffind-tray; then
        cat >&2 <<'MSG'

The tray app needs Qt 6 with its development files and a C++ compiler:
  Debian/Ubuntu: sudo apt install g++ qt6-base-dev qt6-declarative-dev \
                   qml6-module-qtquick-controls qml6-module-qtquick-layouts qml6-module-qt-labs-platform
  Fedora:        sudo dnf install gcc-c++ qt6-qtbase-devel qt6-qtdeclarative-devel
MSG
        exit 1
    fi
    as_needed install -m 755 target/release/ffind-tray "$bindir/ffind-tray"
    as_needed mkdir -p "$prefix/share/applications"
    as_needed install -m 644 contrib/ffind-tray.desktop "$prefix/share/applications/ffind-tray.desktop"
    auto="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"
    mkdir -p "$auto" && install -m 644 contrib/ffind-tray-autostart.desktop "$auto/ffind-tray.desktop"
    echo "installed $bindir/ffind-tray (starts at login; run 'ffind-tray' to open it now)"
fi

case ":$PATH:" in
    *":$bindir:"*) ;;
    *) echo "note: $bindir is not in your PATH" ;;
esac

cat <<MSG

Next:
  sudo ffind --stats -c zzz     # build the ext4 index now (a few seconds)
  sudo ffind passwd             # instant search from then on
  ffind --help                  # options; full guide in USAGE.md
MSG
