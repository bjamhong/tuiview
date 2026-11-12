#!/bin/sh
# Build tuiview-agent.app into target/agent and sign it.
#
#   agent/build.sh                      # signs with the identity "tuiview agent signing"
#   TUIVIEW_AGENT_SIGN=- agent/build.sh # ad-hoc: macOS asks for permissions again each build
#
# The Mac that runs the agent grants Screen Recording to the signature, so signing every
# build with the same key keeps that grant across updates.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out="$here/../target/agent/tuiview-agent.app"
rm -rf "$out"
mkdir -p "$out/Contents/MacOS"
swiftc -O -swift-version 5 -target arm64-apple-macos14.0 \
    -o "$out/Contents/MacOS/tuiview-agent" "$here/TuiviewAgent.swift"
cp "$here/Info.plist" "$out/Contents/Info.plist"
codesign -f -s "${TUIVIEW_AGENT_SIGN:-tuiview agent signing}" -i dev.tuiview.agent "$out"
echo "$out"
