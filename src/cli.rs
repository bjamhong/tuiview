//! Command line surface.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// A pixel-perfect VNC client for terminals that speak the Kitty graphics protocol.
#[derive(Debug, Clone, Parser)]
#[command(name = "tuiview", version, about, long_about = None)]
pub struct Args {
    /// Server to connect to, as `[user@]host`, `host:display` or `host::port`.
    ///
    /// A bare `host` uses port 5900. A single colon is interpreted the way every
    /// other VNC client does it: `host:1` means display 1, i.e. port 5901. Use a
    /// double colon to give a raw port number: `host::5900`. A Mac needs the name
    /// of an account on it, given as `user@host` (or with --user). A `vnc://`
    /// prefix is accepted, so the same address works with `open`.
    ///
    /// A machine on your tailnet can be named the way Tailscale names it, such as
    /// `office-mini`, or by a short name of your own from `~/.config/tuiview/hosts`.
    /// With no machine at all, tuiview lists the tailnet's Macs to pick from.
    #[arg(value_name = "[USER@]HOST[:DISPLAY]")]
    pub server: Option<String>,

    /// The account to log in as on a Mac, if not given as `user@host`.
    #[arg(long, value_name = "NAME")]
    pub user: Option<String>,

    /// Connect even when the server is not one of your Tailscale devices.
    ///
    /// By default tuiview connects only to tailnet devices: Tailscale encrypts the
    /// link and proves which machine is at the other end.
    #[arg(long)]
    pub any_network: bool,

    /// The display size to leave a Mac at when tuiview quits, as WIDTHxHEIGHT.
    ///
    /// In native scaling tuiview gives a Mac a virtual display the size of the pane,
    /// and macOS keeps that size after everyone disconnects. On the way out tuiview
    /// puts back the size the Mac had when it connected, or this one if given.
    #[arg(long, value_name = "WxH", value_parser = parse_size)]
    pub mac_home_size: Option<(u16, u16)>,

    /// Neither read a Mac password from the keychain nor offer to keep one there.
    #[arg(long)]
    pub no_keychain: bool,

    /// Read the VNC password from this file (first line, trailing newline stripped).
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,

    /// How remote pixels map onto terminal pixels.
    #[arg(long, value_enum, default_value_t = ScaleMode::Native)]
    pub scale: ScaleMode,

    /// How image data reaches the terminal.
    #[arg(long, value_enum, default_value_t = Transfer::Auto)]
    pub transfer: Transfer,

    /// JPEG quality for Tight, 0 (worst) to 9 (best).
    ///
    /// Unset means no JPEG at all: the protocol says Tight only uses JPEG when a
    /// quality level is given, so leaving this alone is how to ask for a lossless
    /// picture. Set it on a slow link, where lossless is unaffordable.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=9))]
    pub quality: Option<u8>,

    /// Compression level, 0 (least) to 9 (most).
    ///
    /// Lossless either way; this trades the server's CPU against bandwidth. Unset
    /// leaves the choice to the server.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=9))]
    pub compression: Option<u8>,

    /// How big the remote interface looks, as a percentage, where the server can
    /// resize to the terminal (`--scale native`): above 100 asks for a smaller
    /// desktop and enlarges it, below 100 a larger one shrunk to fit, for more room.
    /// `Ctrl+]` then `+`, `-` or `0` changes it while connected.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(25..=400), value_name = "PERCENT")]
    pub zoom: u16,

    /// Target frame rate. Frames are dropped rather than queued when the
    /// terminal cannot keep up.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: u32,

    /// Frame rate while the pane is shown on a phone or tablet, to save its data and
    /// battery. 0 keeps --fps there too. Only Rex says which device shows a pane.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(0..=240), value_name = "FPS")]
    pub phone_fps: u32,

    /// Take the picture from tuiview-agent, started on this SSH destination: hardware
    /// video at up to 60 fps. Screen Sharing still carries the keyboard, the pointer
    /// and the display's size, and takes the picture back if the agent's stops. Tried
    /// by default on the Mac's own name, as the account Screen Sharing logs in as;
    /// a Mac without the agent, or without SSH, just keeps Screen Sharing's picture.
    #[arg(long, value_name = "SSH_HOST")]
    pub agent: Option<String>,

    /// Take the picture from Screen Sharing only, without trying tuiview-agent.
    #[arg(long, conflicts_with = "agent")]
    pub no_agent: bool,

    /// Save a lossless PNG of the whole screen to PATH through tuiview-agent (needs
    /// --agent), readable only by you, and exit. No Screen Sharing connection: the
    /// Mac's lock and anyone viewing it are left alone.
    #[arg(long, value_name = "PATH", requires = "agent")]
    pub screenshot: Option<PathBuf>,

    /// With --screenshot, include the pointer.
    #[arg(long, requires = "screenshot")]
    pub screenshot_pointer: bool,

    /// Measure tuiview-agent's picture path for this many seconds (needs --agent) and
    /// print a summary: frame rate, bitrate, encode and decode times, what changed.
    /// No Screen Sharing connection and no terminal output; add --stats for every frame.
    #[arg(long, value_name = "SECONDS", requires = "agent",
          value_parser = clap::value_parser!(u32).range(1..=600))]
    pub bench: Option<u32>,

    /// With --bench, show this test scene on the Mac while measuring. It covers the
    /// screen, so anyone watching it sees it, and takes itself down afterwards.
    #[arg(long, value_enum, requires = "bench")]
    pub scene: Option<crate::remote::agent::Scene>,

    /// Zoom while the pane is shown on a phone or tablet, kept apart from --zoom. At a
    /// whole 200% or 300% the terminal does the enlarging, so it sends a quarter or a
    /// ninth of the pixels.
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u16).range(25..=400), value_name = "PERCENT")]
    pub phone_zoom: u16,

    /// Never send input to the server.
    #[arg(long)]
    pub view_only: bool,

    /// Do not synchronise clipboards in either direction.
    #[arg(long)]
    pub no_clipboard: bool,

    /// Ask for each frame instead of letting the server push them.
    ///
    /// Pushed frames save a round trip each, and cost the pace: a server pushing as
    /// fast as it can encode decides how hard both ends work, and every update has to
    /// be decoded whether or not there is time to draw it. On a busy screen -- a page
    /// being scrolled -- that can saturate the server, this end, or both. Asking for
    /// one frame at a time gives the pace back, at a round trip per frame.
    #[arg(long)]
    pub no_push: bool,

    /// Local command prefix key, as a single character interpreted as Ctrl+<char>.
    /// Ctrl+] by default: shells and editors leave it alone, so Ctrl+A (start of line)
    /// and the rest reach the remote.
    #[arg(long, default_value = "]", value_name = "CHAR")]
    pub prefix: char,

    /// Reconnect automatically, with backoff, when the session drops.
    #[arg(long)]
    pub reconnect: bool,

    /// Render even if the terminal does not answer the Kitty graphics probe.
    #[arg(long)]
    pub force: bool,

    /// Report terminal capabilities and exit.
    #[arg(long)]
    pub print_caps: bool,

    /// Render a synthetic test pattern instead of connecting to a server.
    #[arg(long)]
    pub test_pattern: bool,

    /// Append diagnostics to this file. Logging is off when unset, because
    /// anything written to stdout would corrupt the graphics stream.
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Append a JSON record of every picture's path to this file: what changed on
    /// the Mac, encode, decode and terminal times, bytes. For diagnosis; see
    /// `src/stats.rs` for the fields.
    #[arg(long, value_name = "PATH")]
    pub stats: Option<PathBuf>,
}

/// How the remote framebuffer is mapped onto the terminal's pixel area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScaleMode {
    /// Ask the server to resize its desktop to exactly the terminal's pixel
    /// area, so one remote pixel is one terminal pixel. Falls back to `fit` if
    /// the server refuses.
    Native,
    /// Scale to fit, preserving aspect ratio, letterboxing the remainder.
    Fit,
    /// Largest whole-number scale factor that fits. Never interpolates.
    Integer,
    /// No scaling: show a 1:1 window onto the remote desktop and pan it.
    #[value(name = "1:1")]
    OneToOne,
}

impl ScaleMode {
    /// The next scaling mode in the cycle, in declaration order and wrapping round.
    pub fn next(self) -> Self {
        match self {
            ScaleMode::Native => ScaleMode::Fit,
            ScaleMode::Fit => ScaleMode::Integer,
            ScaleMode::Integer => ScaleMode::OneToOne,
            ScaleMode::OneToOne => ScaleMode::Native,
        }
    }
}

impl Transfer {
    /// Pick a concrete medium.
    ///
    /// Shared memory needs two things: a terminal that answered the `t=s` probe,
    /// and a terminal on this machine. Over SSH the object would be created on the
    /// wrong side of the connection, and an unprobed terminal would fail silently,
    /// because frames go out with responses suppressed.
    pub fn resolve(self, caps: &crate::term::caps::Caps) -> crate::render::Transfer {
        match self {
            Transfer::Direct => crate::render::Transfer::Direct,
            // An explicit request is honoured, but say so if the terminal never
            // agreed to it.
            Transfer::Shm => {
                if !caps.shm_graphics {
                    tracing::warn!(
                        "shared memory was requested but the terminal did not \
                         answer the t=s probe; expect a blank screen"
                    );
                }
                if !crate::term::shm::terminal_is_local() {
                    tracing::warn!(
                        "shared memory was requested but this looks like an ssh \
                         session; the object would be created on the wrong machine"
                    );
                }
                crate::render::Transfer::Shm
            }
            // Shared memory whenever it is actually available, because the gap is
            // not small. Measured on a full-screen 1600x832 update in 91 tiles
            // (`cargo test --release --test perf -- --ignored --nocapture`):
            //
            //   pack BGRA->RGB into a buffer     1.1 ms/frame
            //   direct: +zlib +base64           14.0 ms/frame   ->   71 fps ceiling
            //   shm: object per tile             1.6 ms/frame   ->  633 fps ceiling
            //   shm: per tile, packed in place   0.9 ms/frame   -> 1124 fps ceiling
            //
            // zlib is the whole story on the direct path. On the shared memory one it
            // is the pack: writing into the mapping rather than into a buffer for a
            // copy to follow is most of the difference between the last two rows. One
            // object for the whole frame would be faster still -- 0.7 ms/frame, also
            // measured -- but an object can be placed only once, because the terminal
            // unlinks what it reads; see RENDERING.md. The probe is what makes this
            // safe to default to --
            // frames go out with responses suppressed, so a medium the terminal
            // cannot handle would fail invisibly, and silence about `t=s` sends us
            // down the path that always works.
            Transfer::Auto => {
                if caps.shm_graphics && crate::term::shm::terminal_is_local() {
                    crate::render::Transfer::Shm
                } else {
                    crate::render::Transfer::Direct
                }
            }
        }
    }
}

/// Which Kitty graphics transmission medium to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Transfer {
    /// Whatever is known to work everywhere, currently the same as `direct`.
    Auto,
    /// Base64 in the escape sequence itself. Works everywhere, including SSH.
    Direct,
    /// POSIX shared memory: skips base64 and compression, at six syscalls per
    /// tile. Worth it for heavy motion on a local terminal, and useless over SSH,
    /// where the object would be created on the wrong machine.
    Shm,
}

impl Args {
    /// Resolve the `host[:display]` argument into a socket address string.
    #[allow(dead_code)]
    pub fn server_addr(&self) -> anyhow::Result<String> {
        Ok(self.server_user_and_addr()?.1)
    }

    /// The account (from `user@host` or --user) and `host:port`.
    pub fn server_user_and_addr(&self) -> anyhow::Result<(Option<String>, String)> {
        let spec = self
            .server
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no server given"))?;
        let (user, host) = split_user(spec);
        let user = match (user, &self.user) {
            (Some(u), Some(flag)) if u != *flag => {
                anyhow::bail!("two accounts given: {u} in the address and {flag} with --user")
            }
            (Some(u), _) => Some(u),
            (None, flag) => flag.clone(),
        };
        Ok((user, parse_server(host)?))
    }

    /// The prefix key as a control byte, e.g. `a` -> 0x01.
    pub fn prefix_char(&self) -> char {
        self.prefix.to_ascii_lowercase()
    }
}

/// `1920x1080` as a pair.
fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("expected WIDTHxHEIGHT, got {s}"))?;
    let w: u16 = w.trim().parse().map_err(|_| format!("bad width in {s}"))?;
    let h: u16 = h.trim().parse().map_err(|_| format!("bad height in {s}"))?;
    if w < 320 || h < 240 {
        return Err(format!("{s} is smaller than 320x240"));
    }
    Ok((w, h))
}

/// Split `vnc://user@host...` into the account, if there is one, and the rest.
///
/// The last `@` before the host decides, so an account name with an `@` in it
/// (an email-style Apple account) still works.
pub fn split_user(spec: &str) -> (Option<String>, &str) {
    let spec = spec.trim();
    let spec = spec.strip_prefix("vnc://").unwrap_or(spec);
    let spec = spec.trim_end_matches('/');
    match spec.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() => (Some(user.to_string()), host),
        Some((_, host)) => (None, host),
        None => (None, spec),
    }
}

/// Turn a VNC server spec into `host:port`.
///
/// * `host`         -> `host:5900`
/// * `host:1`       -> `host:5901`   (display number, as per convention)
/// * `host:5901`    -> `host:5901`   (values >= 5900 are taken as ports)
/// * `host::5901`   -> `host:5901`   (explicit port)
/// * `[::1]:1`      -> `[::1]:5901`  (bracketed IPv6)
pub fn parse_server(spec: &str) -> anyhow::Result<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        anyhow::bail!("empty server address");
    }

    // `fe80::1` is a valid IPv6 address and also looks exactly like
    // `host::port`. Resolve the ambiguity by testing for an address first: no
    // hostname can parse as one, so this only ever wins when it should.
    if spec.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(format!("[{spec}]:5900"));
    }

    // Split off the host part first so IPv6 colons don't confuse us.
    let (host, rest) = if let Some(stripped) = spec.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| anyhow::anyhow!("unterminated IPv6 address in `{spec}`"))?;
        (&stripped[..end], &stripped[end + 1..])
    } else {
        match spec.split_once(':') {
            // A bare IPv6 literal has more than one colon and no brackets.
            Some((_, tail)) if tail.contains(':') && !tail.starts_with(':') => (spec, ""),
            Some((host, _)) => (host, &spec[host.len()..]),
            None => (spec, ""),
        }
    };

    if host.is_empty() {
        anyhow::bail!("missing host in `{spec}`");
    }

    let port = if let Some(explicit) = rest.strip_prefix("::") {
        explicit
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("invalid port `{explicit}` in `{spec}`"))?
    } else if let Some(display) = rest.strip_prefix(':') {
        let n: u32 = display
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid display or port `{display}` in `{spec}`"))?;
        if n >= 5900 {
            u16::try_from(n).map_err(|_| anyhow::anyhow!("port {n} out of range"))?
        } else {
            u16::try_from(5900 + n).map_err(|_| anyhow::anyhow!("display {n} out of range"))?
        }
    } else if rest.is_empty() {
        5900
    } else {
        anyhow::bail!("trailing junk `{rest}` in `{spec}`");
    };

    if host.contains(':') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{ScaleMode, parse_server};

    #[test]
    fn bare_host_defaults_to_5900() {
        assert_eq!(parse_server("desk").unwrap(), "desk:5900");
    }

    #[test]
    fn single_colon_is_a_display_number() {
        assert_eq!(parse_server("desk:1").unwrap(), "desk:5901");
        assert_eq!(parse_server("desk:0").unwrap(), "desk:5900");
    }

    #[test]
    fn large_single_colon_values_are_ports() {
        assert_eq!(parse_server("desk:5901").unwrap(), "desk:5901");
    }

    #[test]
    fn double_colon_is_an_explicit_port() {
        assert_eq!(parse_server("desk::5999").unwrap(), "desk:5999");
        assert_eq!(parse_server("desk::80").unwrap(), "desk:80");
    }

    #[test]
    fn ipv6_needs_brackets_for_a_display() {
        assert_eq!(parse_server("[::1]:1").unwrap(), "[::1]:5901");
        assert_eq!(parse_server("[::1]::5900").unwrap(), "[::1]:5900");
        // Unbracketed IPv6 is accepted as a host with the default port.
        assert_eq!(parse_server("fe80::1").unwrap(), "[fe80::1]:5900");
    }

    #[test]
    fn rejects_nonsense() {
        assert!(parse_server("").is_err());
        assert!(parse_server(":1").is_err());
        assert!(parse_server("desk:abc").is_err());
        assert!(parse_server("[::1").is_err());
    }

    #[test]
    fn the_scale_modes_cycle_and_come_back_round() {
        let mut mode = ScaleMode::Native;
        let mut seen = vec![mode];
        for _ in 0..3 {
            mode = mode.next();
            seen.push(mode);
        }
        assert_eq!(
            seen,
            vec![
                ScaleMode::Native,
                ScaleMode::Fit,
                ScaleMode::Integer,
                ScaleMode::OneToOne,
            ]
        );
        assert_eq!(mode.next(), ScaleMode::Native);
    }
}
