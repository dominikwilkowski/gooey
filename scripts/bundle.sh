#!/usr/bin/env bash
set -euo pipefail

# builds target/Gooey.app from the cargo build, usage: ./scripts/bundle.sh [debug|release]
cd "$(dirname "$0")/.."
profile="${1:-debug}"
app="target/Gooey.app"
iconset="target/Gooey.iconset"

# the about window says which commit the app was built from
GOOEY_BUILD="$(git rev-parse --short HEAD)"
export GOOEY_BUILD

case "$profile" in
	debug) cargo build --offline --locked ;;
	release) cargo build --offline --locked --release ;;
	*) echo "Usage: ./scripts/bundle.sh [debug|release]" >&2; exit 1 ;;
esac

rm -rf "$app" "$iconset"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$iconset"
cp "target/$profile/gooey" "$app/Contents/MacOS/Gooey"
# the licenses of the icons ask to go wherever the icons go
cp LICENSE THIRD-PARTY-NOTICES.txt "$app/Contents/Resources/"

# the icon is made from the finished png and never redrawn
for size in 16 32 128 256 512; do
	sips --resampleHeightWidth "$size" "$size" assets/icon.png --out "$iconset/icon_${size}x${size}.png" > /dev/null
	sips --resampleHeightWidth "$((size * 2))" "$((size * 2))" assets/icon.png --out "$iconset/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil --convert icns --output "$app/Contents/Resources/Gooey.icns" "$iconset"
rm -rf "$iconset"

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
# an update is only installed over an app with the same identifier, so a new one would cut off every copy out there
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>Gooey</string>
	<key>CFBundleDisplayName</key>
	<string>Gooey</string>
	<key>CFBundleIdentifier</key>
	<string>com.dominikwilkowski.gooey</string>
	<key>CFBundleExecutable</key>
	<string>Gooey</string>
	<key>CFBundleIconFile</key>
	<string>Gooey</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<key>CFBundleDocumentTypes</key>
	<array>
		<dict>
			<key>CFBundleTypeName</key>
			<string>Folder</string>
			<key>CFBundleTypeRole</key>
			<string>Viewer</string>
			<key>LSHandlerRank</key>
			<string>None</string>
			<key>LSItemContentTypes</key>
			<array>
				<string>public.folder</string>
			</array>
		</dict>
	</array>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
PLIST

echo "Built $app"
