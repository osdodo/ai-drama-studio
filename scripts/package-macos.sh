#!/usr/bin/env bash
# Builds dist/AI Drama Studio.app (and a zip of it) from a release build.
# ffmpeg is not bundled: the app detects it and explains how to install.
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
cargo build --release -p ai-drama-studio

app="dist/AI Drama Studio.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/ai-drama-studio "$app/Contents/MacOS/ai-drama-studio"
iconset=$(mktemp -d)/AppIcon.iconset
mkdir -p "$iconset"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/logo.png --out "$iconset/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) assets/logo.png --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>AI Drama Studio</string>
  <key>CFBundleDisplayName</key><string>AI Drama Studio</string>
  <key>CFBundleIdentifier</key><string>dev.ai-drama-studio</string>
  <key>CFBundleVersion</key><string>${version}</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleExecutable</key><string>ai-drama-studio</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
# Ad-hoc signature so Gatekeeper lets a local copy run; distribute with a Developer ID instead.
codesign --force --deep --sign - "$app"
(cd dist && ditto -c -k --keepParent "AI Drama Studio.app" "AI-Drama-Studio-${version}-macos-$(uname -m).zip")
echo "dist/AI-Drama-Studio-${version}-macos-$(uname -m).zip"
