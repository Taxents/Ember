#!/bin/bash
# Puts a built ember into Ember.app and signs it:
#   tools/mac/bundle.sh target/release/ember out
# EMBER_SIGN: the certificate to sign with. Without one it's signed for no one ("-"): it runs, but
# to the Keychain every such build is another program, so it asks about the sign-ins again.
set -euo pipefail
exe=$1 out=$2
here=$(cd "$(dirname "$0")" && pwd)
root=$here/../..
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/app/Cargo.toml" | head -1)
app=$out/Ember.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/" "$here/Info.plist" > "$app/Contents/Info.plist"
cp "$exe" "$app/Contents/MacOS/ember"
cp "$root/app/icons/ember.icns" "$app/Contents/Resources/ember.icns"
plutil -lint -s "$app/Contents/Info.plist"
codesign --force --sign "${EMBER_SIGN:--}" --identifier io.github.taxents.ember "$app"
codesign --verify --strict "$app"
echo "$app $version"
