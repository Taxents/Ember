#!/bin/bash
# Ember.app in a disk image, beside where to drag it:
#   tools/mac/dmg.sh out/Ember.app out/Ember.dmg
set -euo pipefail
app=$1 dmg=$2
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
ditto "$app" "$dir/Ember.app"
ln -s /Applications "$dir/Applications"
hdiutil create -quiet -ov -volname Ember -srcfolder "$dir" -format ULFO "$dmg"
echo "$dmg"
