#!/bin/bash
# Build Spotifast.app from a GUI binary, on a macOS machine.
#
#   packaging/macos/bundle.sh <binary> <output.app> <version>
#
# Set CODESIGN_IDENTITY to sign with a Developer ID; the default is an ad-hoc
# signature, which arm64 requires before the app will launch at all.
#
# Set PROVISIONING_PROFILE as well to a Developer ID provisioning profile for
# the app's identifier, from a team whose App ID has the ShazamKit service:
# the profile is embedded and its team and application identifiers signed in,
# so live radio can name the songs a station leaves unannounced
# (src/mac_shazam.rs). macOS kills an app signed with those identifiers that
# carries no matching profile, so without one the app is signed without them
# and simply cannot recognise songs.
#
# The .icns is generated here from the committed 1024px PNG, because iconutil
# only exists on macOS. Set ICON_PNG to another 1024px PNG to use it instead.
# The Info.plist template lives next to this script.
set -euo pipefail

binary="$1"
app="$2"
version="$3"
here="$(cd "$(dirname "$0")" && pwd)"
icon="${ICON_PNG:-$here/icon-1024.png}"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

executable=Spotifast
identifier=rocks.spotifast.Spotifast
cp "$binary" "$app/Contents/MacOS/$executable"
chmod 755 "$app/Contents/MacOS/$executable"
# The build number has to be numbers: a release candidate's -rc1 comes off.
build="${version%%-*}"
sed -e "s/__VERSION__/$version/g" -e "s/__BUILD__/$build/g" \
    -e "s/__EXECUTABLE__/$executable/g" -e "s/__IDENTIFIER__/$identifier/g" "$here/Info.plist" \
    > "$app/Contents/Info.plist"
# Starting in the tray at login: a login item cannot pass --start-hidden, so
# SMAppService registers this agent from the bundle instead (#122).
mkdir -p "$app/Contents/Library/LaunchAgents"
cp "$here/autostart.plist" "$app/Contents/Library/LaunchAgents/$identifier.autostart.plist"

iconset="$(mktemp -d)/spotifast.iconset"
mkdir -p "$iconset"
# iconutil reads only these base sizes, each with an optional @2x. It ignores
# an icon_64x64 without saying so, so generating one is two wasted sips calls.
for size in 16 32 128 256 512; do
    sips -z $size $size "$icon" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double "$icon" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/spotifast.icns"

# arm64 refuses to launch an unsigned bundle, so sign one way or another.
if [ -n "${CODESIGN_IDENTITY:-}" ] && [ -n "${PROVISIONING_PROFILE:-}" ]; then
    profile="$(mktemp -d)"
    security cms -D -i "$PROVISIONING_PROFILE" > "$profile/profile.plist"
    granted() { /usr/libexec/PlistBuddy -c "Print :Entitlements:$1" "$profile/profile.plist"; }
    application="$(granted com.apple.application-identifier)"
    if [ "${application#*.}" != "$identifier" ]; then
        echo "$PROVISIONING_PROFILE is for $application, not $identifier" >&2
        exit 1
    fi
    # PlistBuddy, not plutil: plutil reads the dots in these keys as a path.
    entitle() { /usr/libexec/PlistBuddy -c "Add :$1 string $2" "$profile/entitlements.plist" >/dev/null; }
    entitle com.apple.application-identifier "$application"
    entitle com.apple.developer.team-identifier "$(granted com.apple.developer.team-identifier)"
    cp "$PROVISIONING_PROFILE" "$app/Contents/embedded.provisionprofile"
    codesign --force --timestamp --options runtime \
        --entitlements "$profile/entitlements.plist" --sign "$CODESIGN_IDENTITY" "$app"
    rm -rf "$profile"
elif [ -n "${CODESIGN_IDENTITY:-}" ]; then
    codesign --force --timestamp --options runtime \
        --sign "$CODESIGN_IDENTITY" "$app"
else
    codesign --force --sign - "$app"
fi
codesign --verify --strict "$app"

echo "$app"
