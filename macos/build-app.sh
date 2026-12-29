#!/bin/bash
# Builds "Actions Dispatcher.app" (the menu bar and Dock app) into target/.
#   macos/build-app.sh            build only
#   macos/build-app.sh --install  also copy it to /Applications (or ~/Applications),
#                                 keep it in the Dock, start it at login, and open it
set -euo pipefail
cd "$(dirname "$0")/.."
name="Actions Dispatcher"
cargo build --release --locked -p actions-dispatcher-app
app="target/$name.app"
rm -rf "$app" target/AppIcon.iconset
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/actions-dispatcher-app "$app/Contents/MacOS/"
target/release/actions-dispatcher-app --write-icons target/AppIcon.iconset
iconutil -c icns target/AppIcon.iconset -o "$app/Contents/Resources/AppIcon.icns"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' app/Cargo.toml | head -1)
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>$name</string>
	<key>CFBundleDisplayName</key><string>$name</string>
	<key>CFBundleIdentifier</key><string>io.github.actions-dispatcher.app</string>
	<key>CFBundleExecutable</key><string>actions-dispatcher-app</string>
	<key>CFBundleIconFile</key><string>AppIcon</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>11.0</string>
	<key>NSHighResolutionCapable</key><true/>
	<!-- The dashboard is plain http on the loopback address. -->
	<key>NSAppTransportSecurity</key><dict><key>NSAllowsLocalNetworking</key><true/></dict>
</dict>
</plist>
PLIST
codesign --force --sign - "$app" >/dev/null 2>&1   # ad-hoc signature, so macOS runs it
echo "built $app"

[ "${1:-}" = "--install" ] || exit 0
dest=/Applications
[ -w "$dest" ] || { dest="$HOME/Applications"; mkdir -p "$dest"; }
osascript -e "tell application \"$name\" to quit" >/dev/null 2>&1 || true
rm -rf "$dest/$name.app" && cp -R "$app" "$dest/"
echo "installed $dest/$name.app"

# Keep it in the Dock (once).
if ! defaults read com.apple.dock persistent-apps 2>/dev/null | grep -q "${name// /%20}.app"; then
  defaults write com.apple.dock persistent-apps -array-add \
    "<dict><key>tile-data</key><dict><key>file-data</key><dict><key>_CFURLString</key><string>file://$dest/${name// /%20}.app/</string><key>_CFURLStringType</key><integer>15</integer></dict></dict></dict>"
  killall Dock
  echo "added to the Dock"
fi

# Start it at login.
agent="$HOME/Library/LaunchAgents/io.github.actions-dispatcher.app.plist"
cat > "$agent" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key><string>io.github.actions-dispatcher.app</string>
	<key>ProgramArguments</key><array><string>/usr/bin/open</string><string>-a</string><string>$dest/$name.app</string></array>
	<key>RunAtLoad</key><true/>
</dict>
</plist>
PLIST
echo "starts at login ($agent)"
open "$dest/$name.app"
