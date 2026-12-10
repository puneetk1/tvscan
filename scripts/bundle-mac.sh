#!/usr/bin/env bash
# Build tvscan.app and tvscan.dmg for macOS.
#   ./scripts/bundle-mac.sh            -> dist/tvscan.app, dist/tvscan-<version>.dmg
#   ./scripts/bundle-mac.sh --install  -> also copies tvscan.app into /Applications
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
APP=dist/tvscan.app

# Where licence requests are emailed: set REKOGNITION_LICENSE_EMAIL, or keep it in
# ~/.config/rekognition/build.env (not in the repository).
if [ -z "${REKOGNITION_LICENSE_EMAIL:-}" ] && [ -f "$HOME/.config/rekognition/build.env" ]; then
  . "$HOME/.config/rekognition/build.env"
fi
export REKOGNITION_LICENSE_EMAIL="${REKOGNITION_LICENSE_EMAIL:-}"
cargo build --release --bins

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/tvscan-app "$APP/Contents/MacOS/tvscan-app"
cp target/release/tvscan "$APP/Contents/MacOS/tvscan"
cp target/release/tvscan-chart "$APP/Contents/MacOS/tvscan-chart"
cp tvscan.example.toml "$APP/Contents/Resources/"

# App icon: render a simple icon with sips/iconutil if no icon is checked in.
if [ -f assets/tvscan.icns ]; then
  cp assets/tvscan.icns "$APP/Contents/Resources/tvscan.icns"
fi

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>tvscan</string>
  <key>CFBundleDisplayName</key><string>tvscan</string>
  <key>CFBundleIdentifier</key><string>io.github.tvscan</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleExecutable</key><string>tvscan-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>tvscan</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.finance</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSAppleEventsUsageDescription</key>
  <string>tvscan reads the symbol of the TradingView chart open in your browser and can switch it to a stock you pick.</string>
</dict>
</plist>
PLIST

# Ad-hoc sign so macOS keeps Keychain and Automation permissions between launches.
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true

DMG="dist/tvscan-${VERSION}.dmg"
STAGE=$(mktemp -d)
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname tvscan -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"

echo "Built $APP"
echo "Built $DMG"

if [ "${1:-}" = "--install" ]; then
  rm -rf /Applications/tvscan.app
  cp -R "$APP" /Applications/
  echo "Installed /Applications/tvscan.app"
fi
