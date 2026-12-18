#!/usr/bin/env bash
# ffind installer: builds from source with cargo and installs the `ffind` binary.
#
#   ./install.sh               install to /usr/local/bin (uses sudo if needed)
#   ./install.sh --user        install to ~/.local/bin
#   ./install.sh --prefix DIR  install to DIR/bin
#   ./install.sh --setcap      also grant cap_dac_read_search, so a normal user gets the
#                              raw ext4 index (single-user machines only, see USAGE.md)
#   ./install.sh --service     also install and start the daemon (systemd ffind.service):
#                              keeps the indexes current and answers searches from any
#                              user; adds you to the "ffind" group (sees every file name)
#   ./install.sh --uninstall   remove the binary, the service and the cached databases
set -euo pipefail

prefix=/usr/local
setcap=0
service=0
uninstall=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --user) prefix="$HOME/.local" ;;
        --prefix) prefix="${2:?--prefix needs a directory}"; shift ;;
        --setcap) setcap=1 ;;
        --service) service=1 ;;
        --uninstall) uninstall=1 ;;
        -h|--help) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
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
    as_needed rm -f "$dest"
    rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/ffind"
    if [[ -d /var/cache/ffind ]]; then sudo rm -rf /var/cache/ffind; fi
    echo "removed $dest and cached databases"
    exit 0
fi

[[ "$(uname -s)" == Linux ]] || { echo "ffind only supports Linux" >&2; exit 1; }
command -v cargo >/dev/null || {
    echo "cargo not found: install Rust from https://rustup.rs and re-run" >&2
    exit 1
}

echo "building ffind (release)..."
cargo build --release --locked -p ffind
as_needed mkdir -p "$bindir"
as_needed install -m 755 target/release/ffind "$dest"
echo "installed $dest"

if [[ $setcap -eq 1 ]]; then
    command -v setcap >/dev/null || { echo "setcap not found (package libcap2-bin / libcap)" >&2; exit 1; }
    sudo setcap cap_dac_read_search+ep "$dest"
    echo "granted cap_dac_read_search to $dest"
fi

if [[ $service -eq 1 ]]; then
    command -v systemctl >/dev/null || { echo "systemctl not found: --service needs systemd" >&2; exit 1; }
    sed "s|/usr/local/bin/ffind|$dest|" contrib/ffind.service | sudo tee "$unit" >/dev/null
    sudo mkdir -p /var/cache/ffind
    # Members of the "ffind" group see every file name through the daemon (like
    # Everything on Windows). Everyone else only sees what they could list themselves.
    getent group ffind >/dev/null || sudo groupadd --system ffind
    me="${SUDO_USER:-$USER}"
    if [[ -n "$me" && "$me" != root ]] && ! id -nG "$me" | tr ' ' '\n' | grep -qx ffind; then
        sudo usermod -aG ffind "$me"
        echo "added $me to the ffind group (unfiltered results); remove with: sudo gpasswd -d $me ffind"
    fi
    sudo systemctl daemon-reload
    sudo systemctl enable --now ffind.service
    echo "started ffind.service (journalctl -u ffind to see it)"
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
