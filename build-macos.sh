#!/bin/sh
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
build_dir=${CARGO_TARGET_DIR:-target}
bundle=../Relay.app/Contents
mkdir -p "$bundle/MacOS" "$bundle/Resources"
cp "$build_dir/release/relay" "$bundle/MacOS/relay.new"
mv -f "$bundle/MacOS/relay.new" "$bundle/MacOS/relay"
cp native/Info.plist "$bundle/Info.plist"
cp native/Relay.icns "$bundle/Resources/Relay.icns"
rm -f "$bundle/MacOS/relay-ide"
codesign --force --sign - ../Relay.app
