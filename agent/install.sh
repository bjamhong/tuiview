#!/bin/sh
# Install tuiview-agent on the Mac at DEST (an SSH destination), and say whether it
# has the Screen Recording permission it needs.
#
#   agent/install.sh mac@studio
#
# Builds the agent first if there is no build, or the source is newer. Copies it to
# ~/Applications on DEST through a staging folder, checks the copy's signature there,
# then swaps it in, so a failed copy never replaces a working agent. A running agent
# keeps going on the old copy until its viewer leaves.
#
# The permission is the one step no script can take: macOS only accepts it from a
# click on DEST's own screen. When it is missing, this opens the request there and
# says so. Running it again afterwards reports the answer.
set -eu
dest=${1:-}
if [ -z "$dest" ] || [ "${dest#-}" != "$dest" ]; then
    echo "usage: agent/install.sh [user@]host" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
app="$here/../target/agent/tuiview-agent.app"
bin="$app/Contents/MacOS/tuiview-agent"

if [ ! -x "$bin" ] || [ "$here/TuiviewAgent.swift" -nt "$bin" ] || [ "$here/Info.plist" -nt "$bin" ]; then
    echo "building the agent"
    "$here/build.sh" >/dev/null
fi
codesign --verify --strict "$app"
signer=$(codesign -dvv "$app" 2>&1 | sed -n 's/^Authority=//p' | head -1)
echo "agent: $(defaults read "$app/Contents/Info.plist" CFBundleShortVersionString), signed by ${signer:-nobody (ad hoc)}"

ssh_() { ssh -o BatchMode=yes -o ConnectTimeout=10 "$dest" "$@"; }
if ! ssh_ true; then
    echo "cannot reach $dest over SSH without a password. Check: ssh $dest true" >&2
    exit 1
fi

echo "copying to $dest"
(cd "$app/.." && COPYFILE_DISABLE=1 tar -cf - tuiview-agent.app) |
    ssh_ 'set -e; s="$HOME/Applications/.tuiview-stage"; rm -rf "$s"; mkdir -p "$s"; tar -C "$s" -xf -'
ssh_ 'set -e
s="$HOME/Applications/.tuiview-stage/tuiview-agent.app"
codesign --verify --strict "$s"
[ "$(defaults read "$s/Contents/Info.plist" CFBundleIdentifier)" = dev.tuiview.agent ]
rm -rf "$HOME/Applications/tuiview-agent.app"
mv "$s" "$HOME/Applications/tuiview-agent.app"
rmdir "$HOME/Applications/.tuiview-stage"'

# Asked through `open`, so macOS checks the agent and not SSH.
status=$(ssh_ 'f=$(mktemp); open -W -n -g "$HOME/Applications/tuiview-agent.app" --stdout "$f" --args --status; cat "$f"; rm -f "$f"')
echo "$status"
case $status in
*"screen recording: granted"*)
    echo "ready: tuiview $dest uses it" ;;
*)
    ssh_ 'open -n "$HOME/Applications/tuiview-agent.app" --args --request-permissions'
    echo "Screen Recording is not granted yet. On $dest's screen (or through tuiview), allow"
    echo "tuiview-agent in the dialog, or in System Settings > Privacy & Security > Screen"
    echo "& System Audio Recording. Then run this again to check."
    exit 3 ;;
esac
