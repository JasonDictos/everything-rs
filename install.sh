#!/usr/bin/env bash
# fe installer: builds from source with cargo and installs the `fe` binary.
#
#   ./install.sh               install to /usr/local/bin (uses sudo if needed)
#   ./install.sh --user        install to ~/.local/bin
#   ./install.sh --prefix DIR  install to DIR/bin
#   ./install.sh --setcap      also grant cap_dac_read_search, so a normal user gets the
#                              raw ext4 index (single-user machines only, see USAGE.md)
#   ./install.sh --uninstall   remove the binary and the cached databases
set -euo pipefail

prefix=/usr/local
setcap=0
uninstall=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --user) prefix="$HOME/.local" ;;
        --prefix) prefix="${2:?--prefix needs a directory}"; shift ;;
        --setcap) setcap=1 ;;
        --uninstall) uninstall=1 ;;
        -h|--help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

bindir="$prefix/bin"
dest="$bindir/fe"
cd "$(dirname "$0")"

# Run a command directly if we can write the target, otherwise through sudo.
as_needed() {
    if [[ -w "$bindir" || ( ! -e "$bindir" && -w "$(dirname "$bindir")" ) ]]; then "$@"; else sudo "$@"; fi
}

if [[ $uninstall -eq 1 ]]; then
    as_needed rm -f "$dest"
    rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/fe"
    if [[ -d /var/cache/fe ]]; then sudo rm -rf /var/cache/fe; fi
    echo "removed $dest and cached databases"
    exit 0
fi

[[ "$(uname -s)" == Linux ]] || { echo "fe only supports Linux" >&2; exit 1; }
command -v cargo >/dev/null || {
    echo "cargo not found: install Rust from https://rustup.rs and re-run" >&2
    exit 1
}

echo "building fe (release)..."
cargo build --release --locked -p fe
as_needed mkdir -p "$bindir"
as_needed install -m 755 target/release/fe "$dest"
echo "installed $dest"

if [[ $setcap -eq 1 ]]; then
    command -v setcap >/dev/null || { echo "setcap not found (package libcap2-bin / libcap)" >&2; exit 1; }
    sudo setcap cap_dac_read_search+ep "$dest"
    echo "granted cap_dac_read_search to $dest"
fi

case ":$PATH:" in
    *":$bindir:"*) ;;
    *) echo "note: $bindir is not in your PATH" ;;
esac

cat <<MSG

Next:
  sudo fe --stats -c zzz     # build the ext4 index now (a few seconds)
  sudo fe passwd             # instant search from then on
  fe --help                  # options; full guide in USAGE.md
MSG
