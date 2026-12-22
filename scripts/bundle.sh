#!/bin/bash
# Builds Lowline.app and prints where it is.
#
# It is signed with an Apple Development certificate if the keychain has one, else ad hoc. Releases are signed
# again by release.yml. macOS remembers the microphone
# permission by the signature: with a certificate it survives an update, with an ad-hoc signature it
# does not.
set -euo pipefail
cd "$(dirname "$0")/.."
if command -v build-volume >/dev/null; then build-volume check || true; fi

export MACOSX_DEPLOYMENT_TARGET=14.2
target="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --release --locked
version=$(cargo pkgid | sed 's/.*[#@]//')
id=io.github.hollarob.lowline

app="$target/bundle/Lowline.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$target/release/lowline" "$app/Contents/MacOS/lowline"
cp LICENSE "$app/Contents/Resources/LICENSE"
cp assets/Lowline.icns "$app/Contents/Resources/Lowline.icns"
cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin |
    python3 scripts/third-party.py >"$app/Contents/Resources/THIRD-PARTY.txt"

cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>lowline</string>
    <key>CFBundleIconFile</key>
    <string>Lowline</string>
    <key>CFBundleIdentifier</key>
    <string>$id</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Lowline</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.2</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>Lowline sends the inputs of your audio devices through your plugins to their outputs.</string>
</dict>
</plist>
PLIST
plutil -lint -s "$app/Contents/Info.plist"

identity=$(security find-identity -v -p codesigning | awk '/"Apple Development: /{print $2; exit}')
scripts/sign.sh "$app" "${identity:--}"
if [ -n "$identity" ]; then
    echo "signed with a certificate"
else
    echo "signed ad hoc: the microphone permission is lost with every update"
fi
echo "$app"
