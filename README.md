# tuiview

A remote desktop in a terminal pane. tuiview connects to macOS Screen Sharing (and to
ordinary VNC servers) and draws the remote screen as real pixels with the Kitty
graphics protocol, so it sits in a split next to your shells instead of in a separate
window.

```
tuiview mac@my-mac.tailnet.ts.net
scripts/tuiview-pane mac@my-mac.tailnet.ts.net    # in Rex: opens it in a pane to the right
```

It needs a terminal that speaks the Kitty graphics protocol: Rex, Ghostty, kitty and
WezTerm do; macOS Terminal does not, and tmux does not pass the images through. Run
`tuiview --print-caps` to see what your terminal supports.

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
  `--no-keychain` neither reads nor offers to save one. `--password-file` and
  `VNC_PASSWORD` still work.

### Usage

```
tuiview mac@mini.tailnet.ts.net        # the account goes before the @
tuiview --user mac 100.101.102.103     # or with --user
tuiview vnc://mac@mini.local --any-network
tuiview mac@mini --view-only           # look, don't touch
```

`Ctrl+A` then `p` opens the menu, `q` quits; see
[UPSTREAM-README.md](UPSTREAM-README.md#keys) for the rest.

### Limits

* A Mac does not resize its desktop to the pane, so tuiview scales its screen to fit
  (the "server cannot resize; scaling instead" note says so).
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
  zlib rectangles, Apple's cursor and the clipboard both ways
  (`src/rfb/apple/fake_mac.rs`).
* A real Mac on macOS 15.6, up to the host key prompt.

## Building

```
cargo build --release      # ./target/release/tuiview
cargo install --path .     # into ~/.cargo/bin
cargo test
```

## License

MIT. desktui's copyright notice is in [LICENSE](LICENSE); the ported DeskVNC files
carry theirs.
