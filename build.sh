#!/bin/sh
# Install-time build step (herdr plugin install runs it from the plugin root).
# Downloads this platform's helper from the GitHub release for this version
# when that release was built from exactly this source; otherwise builds from
# source with cargo.
#   sh build.sh                download or build target/release/herdr-morse
#   sh build.sh --source-hash  print the hash a release's SOURCE.sha256 must match
# HERDR_MORSE_RELEASES overrides the release download URL (used by the tests).
set -eu

releases="${HERDR_MORSE_RELEASES:-https://github.com/moltinginstar/herdr-morse/releases/download}"

if command -v sha256sum >/dev/null 2>&1; then
    sha256="sha256sum"
else
    sha256="shasum -a 256"
fi

source_hash() {
    find src Cargo.toml Cargo.lock -type f | LC_ALL=C sort | while read -r file; do
        printf '%s\n' "$file"
        cat "$file"
    done | $sha256 | cut -d' ' -f1
}

if [ "${1:-}" = "--source-hash" ]; then
    source_hash
    exit 0
fi

case "$(uname -s)" in
    Darwin) platform="macos-universal" ;;
    Linux)
        case "$(uname -m)" in
            aarch64 | arm64) platform="linux-aarch64" ;;
            x86_64 | amd64) platform="linux-x86_64" ;;
            *) platform="linux-$(uname -m)" ;;
        esac
        ;;
    *) platform="unsupported" ;;
esac

version="$(sed -n 's/^version = "\(.*\)"$/\1/p' herdr-plugin.toml)"
asset="herdr-morse-$platform"
url="$releases/v$version"

# Prints nothing and fails on any error, so a missing release, an offline
# machine or a missing curl all fall through to the source build.
fetch() {
    command -v curl >/dev/null 2>&1 &&
        curl -fsSL --retry 2 --connect-timeout 10 --max-time 120 "$1"
}

download() {
    [ "$(fetch "$url/SOURCE.sha256" 2>/dev/null)" = "$(source_hash)" ] || return 1
    fetch "$url/SHA256SUMS" >"$tmp/SHA256SUMS" 2>/dev/null || return 1
    fetch "$url/$asset" >"$tmp/$asset" 2>/dev/null || return 1
    want="$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")"
    got="$($sha256 "$tmp/$asset" | cut -d' ' -f1)"
    if [ -z "$want" ] || [ "$want" != "$got" ]; then
        echo "v$version's $asset does not match its SHA256SUMS; not installing it" >&2
        return 1
    fi
    mkdir -p target/release
    mv "$tmp/$asset" target/release/herdr-morse
    chmod 755 target/release/herdr-morse
}

tmp="$(mktemp -d)"
if download; then
    rm -rf "$tmp"
    echo "installed $asset from release v$version"
    exit 0
fi
rm -rf "$tmp"

if command -v cargo >/dev/null 2>&1; then
    echo "no release helper for $platform matches this source; building from source"
    exec cargo build --release --locked
fi

echo "no release helper for $platform matches this source (v$version), and cargo is not on PATH." >&2
echo "Install Rust (https://rustup.rs) and reinstall the plugin, or install a released version." >&2
exit 1
