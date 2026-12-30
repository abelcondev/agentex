#!/usr/bin/env bash
# Builds target/release/bundle/agentex.app, and next to it agentex.dmg (the app
# plus an Applications link to drag it to) and agentex.zip.
#
#   scripts/bundle-macos.sh [--target <triple>] [--sign <identity>]
#
# Without --sign the bundle is ad-hoc signed: it runs on this Mac; on another
# one Gatekeeper asks the user to approve it (right-click > Open).
set -euo pipefail

cd "$(dirname "$0")/.."
target=""
identity="-"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --target) target="$2"; shift 2 ;;
    --sign) identity="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# C and C++ dependencies are otherwise built for this Mac's own version, and
# then crash on an older one.
export MACOSX_DEPLOYMENT_TARGET=11.0

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release -p agentex-app ${target:+--target "$target"}
bin="target/${target:+$target/}release/agentex-app"

out="target/release/bundle"
app="$out/agentex.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/agentex"

# Icon: every size iconutil expects, from the 1024px source.
iconset=$(mktemp -d)/agentex.iconset
mkdir -p "$iconset"
src=crates/agentex-app/assets/icon.png
for s in 16 32 128 256 512; do
  sips -z $s $s "$src" --out "$iconset/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) "$src" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/agentex.icns"
rm -rf "$(dirname "$iconset")"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>agentex</string>
  <key>CFBundleDisplayName</key><string>agentex</string>
  <key>CFBundleIdentifier</key><string>dev.agentex.app</string>
  <key>CFBundleExecutable</key><string>agentex</string>
  <key>CFBundleIconFile</key><string>agentex</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>agentex listens when you dictate or talk to it. Your voice is recognized on this Mac and never leaves it.</string>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

sign=(--force --sign "$identity" --entitlements scripts/entitlements.plist)
# A real identity gets the hardened runtime and a timestamp, as notarization needs.
[[ "$identity" != "-" ]] && sign+=(--options runtime --timestamp)
codesign "${sign[@]}" "$app"
codesign --verify --strict "$app"

(cd "$out" && rm -f agentex.zip && ditto -c -k --keepParent agentex.app agentex.zip)

# Disk image: the app and a link to /Applications, compressed (UDZO).
stage=$(mktemp -d)
ditto "$app" "$stage/agentex.app"
ln -s /Applications "$stage/Applications"
rm -f "$out/agentex.dmg"
hdiutil create -quiet -volname "agentex $version" -srcfolder "$stage" \
  -fs HFS+ -format UDZO -ov "$out/agentex.dmg"
rm -rf "$stage"
[[ "$identity" != "-" ]] && codesign --force --sign "$identity" --timestamp "$out/agentex.dmg"

echo "built $app, agentex.dmg and agentex.zip ($version)"
