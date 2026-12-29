#!/bin/bash
# Build a local arm64 preview. Signing is ad hoc, not Developer ID distribution.
set -euo pipefail

cd "$(dirname "$0")/.."
project="$(pwd -P)"
if [[ "$(uname -s)" != Darwin || "$(uname -m)" != arm64 ]]; then
    echo "请在 Apple Silicon Mac 的原生终端中构建 TideTTY。" >&2
    exit 1
fi

# Homebrew rustup may be on PATH without its Cargo or rustc proxies.
if command -v rustup >/dev/null 2>&1; then
    cargo_path="$(rustup which cargo)"
    export PATH="$(dirname "$cargo_path"):$PATH"
fi
command -v cargo >/dev/null || { echo "找不到 Cargo，请先安装 Rust 工具链。" >&2; exit 1; }
/usr/bin/plutil -lint packaging/Info.plist
if [[ ! -f Cargo.lock ]]; then
    echo "首次解析依赖并生成 Cargo.lock"
    cargo generate-lockfile
fi

target_dir="${CARGO_TARGET_DIR:-$project/target}"
flags=(--locked --target-dir "$target_dir")
cargo test "${flags[@]}" --features ui-tests
# Avoid embedding the developer's home, dependency cache and checkout
# paths in Rust source locations in the distributable binary.
if [[ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
    export CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS}"$'\x1f'"--remap-path-prefix=$HOME=/build"$'\x1f'"--remap-path-prefix=$project=/src/tidetty"
elif [[ -n "${RUSTFLAGS:-}" ]]; then
    export RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$HOME=/build --remap-path-prefix=$project=/src/tidetty"
else
    export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=/build"$'\x1f'"--remap-path-prefix=$project=/src/tidetty"
fi
cargo build "${flags[@]}" --release --bin tidetty
binary="$target_dir/release/tidetty"
/usr/bin/lipo "$binary" -verify_arch arm64

# Package and validate in a private staging directory before replacing a build.
out="${TIDETTY_DIST_DIR:-$project/dist}"
mkdir -p "$out"
staging="$(mktemp -d "$out/.packaging.XXXXXXXX")"
trap 'rm -rf -- "$staging"' EXIT
bundle="$staging/TideTTY.app"
contents="$bundle/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
install -m 755 "$binary" "$contents/MacOS/tidetty"
install -m 644 packaging/Info.plist "$contents/Info.plist"
if [[ -f packaging/TideTTY.icns ]]; then
    install -m 644 packaging/TideTTY.icns "$contents/Resources/TideTTY.icns"
    /usr/bin/plutil -insert CFBundleIconFile -string TideTTY.icns "$contents/Info.plist"
fi
/usr/bin/plutil -lint "$contents/Info.plist"
/usr/bin/codesign --force --sign - --timestamp=none "$bundle"
/usr/bin/codesign --verify --strict --verbose=2 "$bundle"

dest="$out/TideTTY.app"
previous=""
if [[ -e "$dest" || -L "$dest" ]]; then
    previous="$(mktemp -d "$out/previous.XXXXXXXX")/TideTTY.app"
    mv "$dest" "$previous"
fi
if ! mv "$bundle" "$dest"; then
    if [[ -n "$previous" ]]; then mv "$previous" "$dest"; fi
    exit 1
fi
printf '已构建本机预览版 %s\n' "$dest"
if [[ -n "$previous" ]]; then printf '上一版保留在 %s\n' "$previous"; fi
