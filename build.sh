#!/bin/sh
# Install-time build step (herdr plugin install runs it from the plugin root).
# Uses the committed prebuilt helper for this platform when it was built from
# exactly this source; otherwise builds from source with cargo.
#   sh build.sh                build or install target/release/herdr-morse
#   sh build.sh --source-hash  print the hash prebuilt/SOURCE.sha256 must match
set -eu

source_hash() {
    if command -v sha256sum >/dev/null 2>&1; then
        hash="sha256sum"
    else
        hash="shasum -a 256"
    fi
    find src Cargo.toml Cargo.lock -type f | LC_ALL=C sort | while read -r file; do
        printf '%s\n' "$file"
        cat "$file"
    done | $hash | cut -d' ' -f1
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

prebuilt="prebuilt/$platform/herdr-morse"
if [ -f "$prebuilt" ] && [ -f prebuilt/SOURCE.sha256 ] &&
    [ "$(source_hash)" = "$(cat prebuilt/SOURCE.sha256)" ]; then
    mkdir -p target/release
    cp "$prebuilt" target/release/herdr-morse
    chmod 755 target/release/herdr-morse
    echo "installed prebuilt $prebuilt"
    exit 0
fi

if command -v cargo >/dev/null 2>&1; then
    echo "no matching prebuilt helper for $platform; building from source"
    exec cargo build --release --locked
fi

echo "no prebuilt helper for $platform matches this source, and cargo is not on PATH." >&2
echo "Install Rust (https://rustup.rs) and reinstall the plugin." >&2
exit 1
