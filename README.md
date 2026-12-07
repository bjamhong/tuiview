# tuiview

A remote desktop in a terminal pane. tuiview connects to macOS Screen Sharing (and to
ordinary VNC servers) and draws the remote screen as real pixels with the Kitty
graphics protocol, so it sits in a split next to your shells instead of in a separate
window.

```
tuiview                  # pick one of your tailnet's Macs from a list
tuiview mini            # by a short name of your own, or by its tailnet name
tuiview mac@my-mac.tailnet.ts.net
scripts/tuiview-pane mini    # in Rex: in a split to the right instead of this pane
```

It needs a terminal that speaks the Kitty graphics protocol: Rex, Ghostty, kitty and
WezTerm do; macOS Terminal does not, and tmux does not pass the images through. Run
`tuiview --print-caps` to see what your terminal supports.

**Setting up:** [SETUP.md](SETUP.md) has every step on both Macs, each with a check,
written so a person or a coding agent can follow it.

## Where it comes from

tuiview is [desktui](https://github.com/mishushakov/desktui) (MIT, Mish Ushakov) with
macOS Screen Sharing added. desktui does the hard part: drawing a remote framebuffer
into a terminal tile by tile, without tearing, at up to 60 fps. Its notes on keys,
scaling, rendering and performance are in [UPSTREAM-README.md](UPSTREAM-README.md),
[RENDERING.md](RENDERING.md) and [TESTING.md](TESTING.md), and still apply.

The macOS Screen Sharing support is ported from
[DeskVNC](https://github.com/psmux/DeskVNC) (MIT OR Apache-2.0, Godwin Sam Josh),
which worked out Apple's private login and encryption against real Macs. Each ported
file says where it came from and what changed. desktui's own RFB layer is vendored
from `vnc-rs` (see `src/rfb/LICENSE-MIT`).

## macOS Screen Sharing

A Mac announces itself as `RFB 003.889` and offers only Apple's own security types.
tuiview uses:

* **Type 33**, SRP inside an RSA envelope. Your account password never crosses the
  wire: the client and the Mac prove to each other that they know it (SRP-6a, 4096-bit
  group, PBKDF2-SHA512), and the account name is encrypted to the Mac's RSA host key.
* **Type 36**, the same SRP with the account name in clear, only when a Mac does not
  offer 33.

After the login, everything travels inside Apple's AES-128 record layer, keyed from
the SRP session, with an integrity check on every record and rekeys mid-session.

**Type 30**, Apple's older Diffie-Hellman login, is not implemented: it protects the
password but leaves the session that follows, including everything you type,
unencrypted. Neither is the classic VNC password, which macOS only offers when
"VNC viewers may control screen with password" is turned on.

### What it checks and remembers

* **Tailscale only, by default.** tuiview connects only to your own Tailscale devices
  (it asks `tailscale whois`). Tailscale encrypts the link and proves which machine is
  at the other end. `--any-network` turns this off, for a Mac on a network you trust
  or a VM on this machine.
* **The Mac's host key**, pinned on first use the way SSH does it. The first
  connection shows the key's SHA-256 fingerprint and asks; the pin is saved, in
  `~/.config/tuiview/known_hosts`, only after a login with that key has succeeded.
  A different key later stops the connection.
* **Your password**, in the login keychain if you agree when asked, never in a file.
  tuiview reaches the keychain through Apple's `/usr/bin/security`, so macOS asks
  once whether that tool may read the entry, and not again after each rebuild of
  tuiview. That question is a dialog on the Mac's own screen; if it has not been
  answered in 4 seconds (you are on a phone, say), tuiview asks for the password in
  the terminal instead. `--no-keychain` neither reads nor offers to save one. `--password-file`
  and `VNC_PASSWORD` still work.

### Fitting the Mac to the pane

In the default `--scale native`, tuiview asks the Mac for a virtual display exactly
the size of the pane, so one Mac pixel is one pane pixel, and asks again when the pane
is resized, once the pane has held its size for 0.3 s: a Mac rebuilds the display for
every request, and a Mac mini hung up after about 25 of them in 7 seconds. After a
Mac answers one, tuiview waits a second before the next: asked again 7 ms after a
resize, a Mac mini's screen capture for the session broke, sending a sheared picture
and then nothing, until the viewer reconnected. If a Mac sends no picture at all for
10 s after being asked for the whole screen, tuiview reconnects. macOS 15.6
replaces its main display with the virtual one: windows move onto it, and every viewer
sees that size. After the last viewer leaves it can keep that size for a while (on a
Mac mini, from about a minute to eight minutes) before going back to its own, so on the
way out tuiview puts the display back to the size it found, or to `--mac-home-size WxH`
if given. A tuiview that is killed rather than quit cannot do that. `--scale fit`
leaves the Mac's display alone and scales it into the pane instead.

Every request tells the Mac the display may grow to 5120x2880. macOS fixes that
maximum when it makes the display and ignores later requests past it, which with the
pane's own size as the maximum stopped the display from ever growing again.

Zoom changes how big the Mac's interface looks, the way Cmd-plus and Cmd-minus do in a
browser: `Ctrl+]` then `+` makes it bigger, `-` makes it smaller for more room, and
`0` goes back to actual size (or start with `--zoom 125`). Zooming out asks for a
desktop larger than the pane and shrinks it to fit; zooming in asks for a smaller one
and enlarges it, which is softer. Zoom works with any server that can resize, not
only Macs.

### On a phone

Rex shows a pane on every device its apps run on, sized for whichever one last took
it. tuiview asks Rex which device that is, and on a phone or tablet draws at most 10
frames a second (`--phone-fps`, or 0 for no limit) and asks the Mac for updates no
faster, since everything drawn there goes over the phone's connection. Outside Rex
there is no one to ask and nothing changes.

A phone also has its own zoom, 200% to begin with (`--phone-zoom`), kept apart from the
computer's: a phone's screen has three pixels to the point, so the Mac's interface at
one pixel per pixel is a third of its size there. At a whole 200% or 300% tuiview sends
the Mac's own pixels and has the terminal enlarge them, a quarter or a ninth of the
pixels the same zoom would cost enlarged here, for text a little softer. A status line
too narrow for everything drops the sizes before the zoom buttons.

Whatever the device, a tile goes to the terminal only if its pixels changed: a Mac
often re-sends more of the screen than changed. The log gets a line every 30 s of
frames, tiles and bytes sent, which is the way to see where a phone's data went.

### Keeping a Mac unlocked without a viewer: `tuiview keep`

A Mac unlocked through Screen Sharing locks again when its last Screen Sharing session ends, which is when
tuiview quits, and a locked Mac refuses its apps' input to agents. `keep` starts one more session, from the Mac
to itself, that draws nothing:

```
tuiview keep mini        # is the keeper on, and is the Mac locked?
tuiview keep mini on     # hold it unlocked until `off` (the Mac must be unlocked now: it never unlocks)
tuiview keep mini off    # stop; the Mac locks
```

`on` copies tuiview to the Mac's `~/.local/bin` if needed and sends the Mac's password from this computer's
keychain over SSH to the keeper's standard input. The keeper keeps it in memory only, so nothing on the Mac holds
it on disk or on a command line. It does not restart with the Mac; after a restart the Mac is locked until
someone unlocks it. The keeper's log is `~/Library/Logs/tuiview/keep.log` on the Mac.

### A faster path: tuiview-agent

Apple's standard Screen Sharing compresses every changed pixel in software, one request
at a time: about 30 frames a second for a moving browser page, and under 3 for a
full-screen video. `tuiview-agent` is a small app for the Mac being viewed. It captures
the screen with ScreenCaptureKit when it changes, compresses it with the hardware H.264
encoder, and hands it to tuiview, which decodes it with VideoToolbox. On the same Mac
mini that is 55-57 frames a second for the browser page at about 0.5 Mbit/s, and the
video's own 30 for the full-screen one.

tuiview tries the agent by default, over SSH to the Mac's own name as the account
Screen Sharing logs in as (`tuiview mini` as `mac` tries `ssh mac@mini`). A Mac
without the agent, or without SSH, keeps Screen Sharing's picture, as before.

```
tuiview mini                          # agent if it is there, Screen Sharing if not
tuiview mini --agent admin@mini.lan   # a different SSH destination for the same Mac
tuiview mini --no-agent               # Screen Sharing's picture only
```

Screen Sharing stays connected beside it, for the keyboard, the pointer, the clipboard
and the display's size, and takes the picture back whenever the agent's does not fit or
the agent stops.

**What it can reach.** The agent opens no network port. tuiview runs it with `ssh`,
which starts it with `open` in the Mac's login session and joins its Unix socket with
`nc -U`. The socket sits in the user's private temporary directory, mode 0600, and the
agent takes one viewer running as the same user and exits when that viewer goes. SSH
does the authentication and the encryption.

**Setting it up** is part 2 of [SETUP.md](SETUP.md): `agent/signing-identity.sh` once,
then `agent/install.sh ACCOUNT@NAME`, and a click to allow Screen Recording on that
Mac. macOS grants Screen Recording to a signature, so every build is signed with the
same identity to keep the grant across updates. The agent is always started with
`open`, never directly over SSH: macOS would then ask on behalf of SSH, and a
permission granted to SSH reaches every SSH session.

**Screenshots, benchmarks and diagnosis.** These use the agent on its own: no terminal
and no Screen Sharing, so they leave the Mac's lock and anyone viewing it alone.

```
tuiview --agent mini --screenshot shot.png        # lossless PNG of the whole screen
tuiview --agent mini --bench 10 --scene stripes   # measure the picture path for 10 s
tuiview mini --stats frames.jsonl                 # a session, recording every frame
```

`--screenshot` saves the screen at full resolution, whatever the pane shows, readable
only by you. `--bench` prints the frame rate, bitrate, encode and decode times, the time
from capture on the Mac to a decoded picture here (corrected for the two clocks, which
it measures), and which rectangles macOS said changed. `--scene stripes` or `square`
covers the Mac's screen with a test animation while it measures, which anyone watching
that screen will see. `--stats FILE` writes one JSON line per event along the way; the
fields are described in `src/stats.rs`.

### Machines

With no machine named, tuiview asks Tailscale for the tailnet's machines, keeps the
ones answering on the Screen Sharing port, and lists them to pick from. A machine can
also be named the way Tailscale names it (`office-mini`; rename it in the Tailscale
admin console and the new name works) or by a short name of your own.

Nothing has to be registered. After a successful login tuiview remembers the account
it logged in as and, the first time, the Mac's own display size, in
`~/.config/tuiview/hosts`:

```
100.101.102.103:5900 name=mini user=mac home=1920x1080
```

`name=` is yours to add. A machine reached through its tailnet name or the picker
reconnects by itself if the connection drops, and logs to
`~/Library/Logs/tuiview/<name>.log` (the previous run's in `<name>.log.1`).

### Usage

```
tuiview mac@mini.tailnet.ts.net        # the account goes before the @
tuiview --user mac 100.101.102.103     # or with --user
tuiview vnc://mac@mini.local --any-network
tuiview mac@mini --view-only           # look, don't touch
```

tuiview's own keys follow `Ctrl+]`: then `p` opens the menu, and `q` or `Ctrl+Q` quits
(Control can stay held for both). `Ctrl+]` alone only lights **● CMD** while it waits for
the next key. Everything else goes to the remote, `Ctrl+A` and `Ctrl+C` included, so
nothing typed for the Mac closes tuiview by accident; pressing `Ctrl+]` twice sends one.
`--prefix a` puts the prefix back on `Ctrl+A`. In Rex, which keeps Cmd+C, Cmd+A and
Option+arrows for itself, `rex/tuiview-keys.lua` passes them to the Mac in tuiview
panes (SETUP.md, part 3). The status line shows how many pictures
arrived in the last second and the round trip; its **−** and **+** zoom, and its
`ctrl+] p` opens the menu, which on a phone (Rex's app) is the way in since a tap
arrives as a click. [UPSTREAM-README.md](UPSTREAM-README.md#keys) has the rest, written
for desktui's `Ctrl+A`.

### Limits

* Standard screen sharing only. High Performance mode, Apple's video stream with
  virtual displays, is not implemented.
* The clipboard carries text.
* The account has to be allowed to share the screen on the Mac (System Settings >
  General > Sharing > Screen Sharing). A Mac that accepts the password but not the
  account says so.

### Tested

* The SRP arithmetic against RFC 5054's published vectors, PBKDF2 against published
  vectors, and the record layer against known answers (DeskVNC's tests, ported).
* Whole sessions against a fake Mac written from the server's side of the protocol:
  login, host key pinning, wrong passwords, the encrypted session, a rekey inside it,
  zlib rectangles, Apple's cursor, the clipboard both ways, and a virtual display
  request (`src/rfb/apple/fake_mac.rs`).
* A real Mac on macOS 15.6: login, the picture at Fit, and a virtual display request
  that replaced its main display with one of the size asked for.

## Building

```
cargo build --release      # ./target/release/tuiview
cargo install --path . --locked
make check                 # fmt, clippy and the tests
agent/build.sh             # the agent, into target/agent (see SETUP.md, part 2)
```

## License

MIT. desktui's copyright notice is in [LICENSE](LICENSE); the ported DeskVNC files
carry theirs.
