#!/bin/bash
# Build and verify a drag-to-install disk image without mounting it.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${TIDETTY_DIST_DIR:-$PWD/dist}"
mkdir -p "$out"
out="$(cd "$out" && pwd -P)"
if [[ $# == 0 ]]; then
    TIDETTY_DIST_DIR="$out" bash tools/build-mac.sh
elif [[ $# != 1 || "$1" != "--no-build" ]]; then
    echo "Usage: bash tools/package-mac.sh [--no-build]" >&2
    exit 2
fi
app="$out/TideTTY.app"
version=$(/usr/bin/plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")
expected=$(/usr/bin/plutil -extract CFBundleShortVersionString raw packaging/Info.plist)
[[ "$version" == "$expected" && "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "应用版本号不匹配，请重新构建。" >&2
    exit 1
}
name="TideTTY-$version-macos-arm64.dmg"
stage=$(mktemp -d "$out/.dmg.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/volume"
bundle="$stage/volume/TideTTY.app"
/usr/bin/ditto --norsrc --noextattr --noacl "$app" "$bundle"
/usr/bin/codesign --verify --strict --verbose=2 "$bundle"
/usr/bin/lipo "$bundle/Contents/MacOS/tidetty" -verify_arch arm64
ln -s /Applications "$stage/volume/Applications"
/usr/bin/hdiutil makehybrid -hfs -hfs-volume-name TideTTY -o "$stage/raw.dmg" "$stage/volume"
/usr/bin/hdiutil convert -format UDZO -o "$stage/$name" "$stage/raw.dmg"
/usr/bin/hdiutil verify "$stage/$name"
(cd "$stage" && /usr/bin/shasum -a 256 "$name" > "$name.sha256")
mv "$stage/$name" "$stage/$name.sha256" "$out/"
(cd "$out" && /usr/bin/shasum -a 256 -c "$name.sha256" && cat "$name.sha256")
printf '安装镜像 %s\n' "$out/$name"
