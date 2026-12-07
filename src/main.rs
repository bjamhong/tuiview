//! tuiview: a remote desktop client that draws with the Kitty graphics protocol,
//! one remote pixel per terminal pixel.

mod app;
mod bench;
mod cli;
mod device;
mod hosts;
mod keep;
mod remote;
mod render;
mod rfb;
mod session;
mod stats;
mod term;
mod trust;
mod ui;

use std::io::Write;

use anyhow::{Context, Result};
use clap::Parser;

use cli::Args;
use term::{Metrics, TerminalGuard, caps};

fn main() -> std::process::ExitCode {
    // `tuiview keep NAME [on|off]`: its own small command (see keep.rs).
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("keep") {
        return keep::main(&argv[2..]);
    }
    let args = Args::parse();
    init_logging(&args);
    if let Some(path) = &args.stats
        && let Err(err) = stats::open(path)
    {
        let _ = writeln!(
            std::io::stderr(),
            "tuiview: cannot write stats to {}: {err}",
            path.display()
        );
        return std::process::ExitCode::FAILURE;
    }
    // The agent on its own: no terminal to take over and no Screen Sharing.
    if let Some(host) = &args.agent {
        let done = match (args.bench, &args.screenshot) {
            (Some(seconds), shot) => Some(bench::run(
                host,
                seconds,
                args.scene,
                shot.as_deref(),
                args.screenshot_pointer,
            )),
            (None, Some(path)) => Some(bench::screenshot(host, path, args.screenshot_pointer)),
            (None, None) => None,
        };
        match done {
            Some(Ok(report)) => {
                println!("{}", report.trim_end());
                return std::process::ExitCode::SUCCESS;
            }
            Some(Err(err)) => {
                let _ = writeln!(std::io::stderr(), "tuiview: {err:#}");
                return std::process::ExitCode::FAILURE;
            }
            None => {}
        }
    }

    match run(&args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            // The guard is gone by now, so the terminal is back to normal and
            // this lands on the primary screen where the user can read it.
            let _ = writeln!(std::io::stderr(), "tuiview: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<()> {
    // Raw mode first: probing needs it, and it must happen before the alternate
    // screen so an unsupported terminal can be refused without a screen flash.
    let guard = TerminalGuard::enter()?;
    let caps = caps::probe().context("failed to probe the terminal")?;
    let metrics = Metrics::query()?;

    if args.print_caps {
        drop(guard);
        print_caps(&caps, &metrics);
        return Ok(());
    }

    if !caps.kitty_graphics && !args.force {
        drop(guard);
        anyhow::bail!(
            "this terminal did not answer the Kitty graphics query{}\n\
             \n\
             tuiview draws the remote screen as real pixels, which needs that \
             protocol.\n\
             Known-good terminals: Ghostty, kitty, WezTerm.\n\
             Run with --force to try anyway, or --print-caps to see what was \
             detected.",
            match &caps.da1 {
                Some(da1) => format!(" (it identifies itself as CSI ?{da1}c)"),
                None => " (it answered nothing at all)".to_string(),
            }
        );
    }

    if args.test_pattern {
        return app::run_test_pattern(args, &caps, &guard);
    }

    let target = resolve_target(args)?;
    let mut args = args.clone();
    if target.tailnet {
        // Named or picked from the tailnet: the way it is used day to day, so a
        // dropped connection comes back, and there is a log to look at afterwards.
        args.reconnect = true;
        if args.log_file.is_none() {
            args.log_file = default_log(&target.label);
            init_logging(&args);
        }
    }
    let args = &args;
    let (user, addr) = (target.user.clone(), target.addr.clone());
    let password = resolve_password(args)?;

    // Tailscale is what encrypts the link end to end and proves which machine is
    // at the other end, so by default nothing else is connected to.
    if !args.any_network {
        let device = trust::require_tailnet(&addr)?;
        tracing::info!(%addr, %device, "the server is a tailnet device");
    }
    let known_hosts = match trust::KnownHosts::open() {
        Ok(hosts) => Some(hosts),
        Err(err) => {
            tracing::warn!("host keys will not be remembered: {err:#}");
            None
        }
    };

    // The session is the only part that needs async, so the runtime is built here
    // rather than wrapping main: --print-caps and --test-pattern stay synchronous.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("failed to start the async runtime")?;
    let agent = agent_host(args, &target);
    let mut vnc = remote::vnc::Vnc::new(
        addr,
        password,
        remote::vnc::Options {
            quality: args.quality,
            compression: args.compression,
            local_cursor: !args.view_only,
            clipboard: !args.no_clipboard,
            push: !args.no_push,
            mac_home_size: args.mac_home_size.or(target.home),
        },
    )
    .with_account(user, known_hosts, !args.no_keychain)?
    .remembering(target.hosts, target.tailnet.then(|| target.label.clone()))
    .with_agent(agent);
    runtime.block_on(session::run(args, &caps, &guard, &mut vnc))
}

/// Where to start tuiview-agent: `--agent` if given, nothing with `--no-agent`, and
/// otherwise the Mac's own name, logged in to as the account Screen Sharing uses.
fn agent_host(args: &Args, target: &Target) -> Option<String> {
    if args.no_agent {
        return None;
    }
    args.agent
        .clone()
        .or_else(|| default_agent_host(&target.label, target.user.as_deref()))
}

/// `user@host` from what the Mac is called here: the name without a display or port
/// after it. `None` for anything SSH would not take as a destination.
fn default_agent_host(label: &str, user: Option<&str>) -> Option<String> {
    let name = label.strip_prefix("vnc://").unwrap_or(label);
    let (named_user, host) = match name.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, name),
    };
    // One colon is a display or a port; more is an IPv6 address, kept whole.
    let host = match host.matches(':').count() {
        1 => host.split(':').next().unwrap_or(host),
        _ => host,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%'))
    };
    if !ok(host) {
        return None;
    }
    match named_user.or(user) {
        Some(user) if ok(user) && !user.contains(':') => Some(format!("{user}@{host}")),
        Some(_) => None,
        None => Some(host.to_string()),
    }
}

/// The machine to connect to, and what is known about it.
struct Target {
    addr: String,
    user: Option<String>,
    /// What to call it: your short name for it, its tailnet name, or the address.
    label: String,
    /// Picked from, or named on, the tailnet.
    tailnet: bool,
    home: Option<(u16, u16)>,
    hosts: Option<hosts::Hosts>,
}

/// Work out the machine from the command line, or ask.
///
/// A name is tried as a short name of your own, then as a tailnet machine's name;
/// anything else (an address, a DNS name, `host:display`) is used as it is. With no
/// name at all, the tailnet's Macs are listed to pick from.
fn resolve_target(args: &Args) -> Result<Target> {
    let mut saved_hosts = match hosts::Hosts::open() {
        Ok(h) => Some(h),
        Err(err) => {
            tracing::warn!("machines will not be remembered: {err:#}");
            None
        }
    };
    let (spec_user, addr, label, tailnet) = match args.server.as_deref() {
        None => {
            let peers = hosts::tailnet_peers()?;
            let empty = hosts::Hosts::at(std::path::PathBuf::from("/nonexistent/tuiview"))?;
            let choices = hosts::choices(&peers, saved_hosts.as_ref().unwrap_or(&empty));
            let choice = hosts::pick(&choices)?;
            (None, choice.addr, choice.label, true)
        }
        Some(spec) => {
            let (spec_user, host) = cli::split_user(spec);
            let by_name = saved_hosts.as_ref().and_then(|h| h.by_name(host));
            if let Some(addr) = by_name {
                (spec_user, addr, host.to_string(), true)
            } else if !host.contains(':')
                && let Ok(peers) = hosts::tailnet_peers()
                && let Some(peer) = hosts::find_peer(&peers, host)
                && let Some(addr) = peer.addr()
            {
                (spec_user, addr, peer.dns_label.clone(), true)
            } else {
                (spec_user, cli::parse_server(host)?, host.to_string(), false)
            }
        }
    };
    let saved = saved_hosts
        .as_mut()
        .map(|h| h.get(&addr))
        .unwrap_or_default();
    let label = saved.name.clone().unwrap_or(label);
    let mut user = args.user.clone().or(spec_user).or(saved.user);
    if user.is_none() && tailnet {
        // A Mac logs in as one of its accounts. Asked once; remembered after a login.
        let answer = prompt_line(&format!("Account to log in to {label} as: "))?;
        user = Some(answer).filter(|u| !u.is_empty());
    }
    Ok(Target {
        addr,
        user,
        label,
        tailnet,
        home: saved.home,
        hosts: saved_hosts,
    })
}

/// `~/Library/Logs/tuiview/<name>.log`, with the previous run's kept as `.log.1`.
fn default_log(label: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = std::path::PathBuf::from(home).join("Library/Logs/tuiview");
    std::fs::create_dir_all(&dir).ok()?;
    let name: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = dir.join(format!("{name}.log"));
    let _ = std::fs::rename(&path, dir.join(format!("{name}.log.1")));
    Some(path)
}

/// Ask for a line of text on the terminal, echoed. Raw mode is on.
fn prompt_line(question: &str) -> Result<String> {
    use std::io::Read;
    let mut out = std::io::stdout();
    write!(out, "{question}")?;
    out.flush()?;
    let mut line: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    let mut stdin = std::io::stdin();
    loop {
        if stdin.read(&mut byte)? == 0 {
            break;
        }
        match byte[0] {
            b'\r' | b'\n' => break,
            0x03 | 0x04 => {
                writeln!(out, "\r")?;
                anyhow::bail!("cancelled");
            }
            0x7f | 0x08 => {
                while let Some(b) = line.pop() {
                    if b & 0xC0 != 0x80 {
                        break;
                    }
                }
                write!(out, "\x08 \x08")?;
            }
            // Escape sequences (arrows, key releases) are not part of a name: skip to
            // the final byte of a CSI sequence.
            0x1b => {
                let mut b = [0u8; 1];
                if stdin.read(&mut b)? == 1 && b[0] == b'[' {
                    while stdin.read(&mut b)? == 1 && !(0x40..=0x7e).contains(&b[0]) {}
                }
            }
            b if b >= 0x20 => {
                line.push(b);
                out.write_all(&[b])?;
            }
            _ => {}
        }
        out.flush()?;
    }
    write!(out, "\r\n")?;
    out.flush()?;
    Ok(String::from_utf8_lossy(&line).trim().to_string())
}

/// A password from the arguments or the environment, if either has one.
///
/// Otherwise `None`, and the session prompts only if the server actually asks.
fn resolve_password(args: &Args) -> Result<Option<String>> {
    if let Some(path) = &args.password_file {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read the password file {}", path.display()))?;
        let line = contents.lines().next().unwrap_or_default().to_string();
        anyhow::ensure!(!line.is_empty(), "{} is empty", path.display());
        return Ok(Some(line));
    }
    if let Ok(password) = std::env::var("VNC_PASSWORD")
        && !password.is_empty()
    {
        return Ok(Some(password));
    }
    Ok(None)
}

/// Ask for a password on the terminal.
///
/// Raw mode is already on, so nothing is echoed and the read has to be done a
/// byte at a time. Called only when the server has said it wants one.
pub fn prompt_password(addr: &str) -> Result<String> {
    use std::io::Read;

    let mut out = std::io::stdout();
    write!(out, "Password for {addr}: ")?;
    out.flush()?;

    // Bytes, not chars: a password is UTF-8 like everything else, and pushing
    // each byte as a char would turn "é" into two Latin-1 characters.
    let mut password: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    let mut stdin = std::io::stdin();
    loop {
        if stdin.read(&mut byte)? == 0 {
            break;
        }
        match byte[0] {
            b'\r' | b'\n' => break,
            // Ctrl+C and Ctrl+D abandon the attempt.
            0x03 | 0x04 => {
                writeln!(out, "\r")?;
                anyhow::bail!("cancelled");
            }
            0x7f | 0x08 => {
                // Remove a whole character, continuation bytes included.
                while let Some(b) = password.pop() {
                    if b & 0xC0 != 0x80 {
                        break;
                    }
                }
            }
            b => password.push(b),
        }
    }
    write!(out, "\r\n")?;
    out.flush()?;
    String::from_utf8(password).map_err(|_| anyhow::anyhow!("the password was not valid UTF-8"))
}

/// Print a line before the session starts. Raw mode is on, so the carriage
/// return is ours to send.
pub fn say(text: &str) -> Result<()> {
    let mut out = std::io::stdout();
    write!(out, "{}\r\n", text.replace('\n', "\r\n"))?;
    out.flush()?;
    Ok(())
}

/// Ask a yes-or-no question on the terminal. Enter takes `default`.
pub fn prompt_yes_no(question: &str, default: bool) -> Result<bool> {
    use std::io::Read;
    let mut out = std::io::stdout();
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    write!(out, "{question} {hint} ")?;
    out.flush()?;
    let mut byte = [0u8; 1];
    let mut stdin = std::io::stdin();
    let answer = loop {
        if stdin.read(&mut byte)? == 0 {
            break default;
        }
        match byte[0] {
            b'y' | b'Y' => break true,
            b'n' | b'N' => break false,
            b'\r' | b'\n' => break default,
            0x03 | 0x04 => {
                writeln!(out, "\r")?;
                anyhow::bail!("cancelled");
            }
            _ => {}
        }
    };
    write!(out, "{}\r\n", if answer { "yes" } else { "no" })?;
    out.flush()?;
    Ok(answer)
}

/// Show a Mac's host key the first time it is seen and ask whether to trust it.
pub fn prompt_host_key(addr: &str, fingerprint: &str, bits: usize) -> Result<bool> {
    say(&format!(
        "The Mac at {addr} presented a host key this computer has not seen before.\n\
         {bits}-bit RSA, SHA-256 fingerprint:\n  {fingerprint}\n\
         It is remembered only after a login with it succeeds."
    ))?;
    prompt_yes_no("Trust it and continue?", false)
}

fn print_caps(caps: &caps::Caps, metrics: &Metrics) {
    let yes_no = |b: bool| if b { "yes" } else { "no" };

    println!("terminal");
    println!(
        "  TERM={}  TERM_PROGRAM={}",
        std::env::var("TERM").unwrap_or_else(|_| "?".into()),
        std::env::var("TERM_PROGRAM").unwrap_or_else(|_| "?".into()),
    );
    if let Some(da1) = &caps.da1 {
        println!("  primary DA           CSI ?{da1}c");
    }
    println!();
    println!("capabilities");
    println!("  kitty graphics       {}", yes_no(caps.kitty_graphics));
    println!(
        "  pixel mouse (1016)   {}{}",
        yes_no(caps.pixel_mouse),
        if caps.pixel_mouse {
            ""
        } else {
            "   [pointer falls back to cell centres]"
        }
    );
    println!(
        "  sync output (2026)   {}{}",
        yes_no(caps.sync_output),
        if caps.sync_output {
            ""
        } else {
            "   [multi-tile frames may tear]"
        }
    );
    println!(
        "  kitty keyboard       {}{}",
        yes_no(caps.kitty_keyboard),
        if caps.kitty_keyboard {
            ""
        } else {
            "   [a key release is made up after each press]"
        }
    );
    println!(
        "  shared memory (t=s)  {}{}",
        yes_no(caps.shm_graphics),
        if caps.shm_graphics {
            ""
        } else {
            "   [frames go through base64 and zlib]"
        }
    );
    println!();
    println!("geometry");
    println!(
        "  grid                 {} x {} cells",
        metrics.cols, metrics.rows
    );
    println!("  ioctl pixel area     {} x {}", metrics.px_w, metrics.px_h);
    match caps.text_area_px {
        Some((w, h)) => println!("  CSI 14 t             {w} x {h}"),
        None => println!("  CSI 14 t             (no answer)"),
    }
    println!(
        "  derived cell         {} x {}",
        metrics.cell_w, metrics.cell_h
    );
    match caps.cell_px {
        Some((w, h)) => println!("  CSI 16 t cell        {w} x {h}"),
        None => println!("  CSI 16 t cell        (no answer)"),
    }
    let (area_w, area_h) = metrics.image_area();
    println!("  usable image area    {area_w} x {area_h} pixels");

    // A mismatch here is the HiDPI trap: if one source reports device pixels and
    // the other reports points, everything downstream is off by the scale factor.
    let mut warned = false;
    if let Some((w, h)) = caps.text_area_px
        && (w, h) != (metrics.px_w, metrics.px_h)
    {
        println!();
        println!(
            "warning: ioctl says {}x{} but CSI 14 t says {w}x{h}",
            metrics.px_w, metrics.px_h
        );
        warned = true;
    }
    if let Some((w, h)) = caps.cell_px
        && (w, h) != (metrics.cell_w, metrics.cell_h)
    {
        if !warned {
            println!();
        }
        println!(
            "warning: derived cell size {}x{} disagrees with CSI 16 t's {w}x{h}",
            metrics.cell_w, metrics.cell_h
        );
    }
}

/// Logging goes to a file or nowhere. Anything written to stdout would land in
/// the middle of a graphics escape sequence.
fn init_logging(args: &Args) {
    let Some(path) = &args.log_file else {
        return;
    };
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("TUIVIEW_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(file)
        .with_ansi(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::default_agent_host;

    #[test]
    fn the_agent_is_tried_on_the_macs_own_name_as_its_account() {
        assert_eq!(
            default_agent_host("studio", Some("mac")).as_deref(),
            Some("mac@studio")
        );
        assert_eq!(
            default_agent_host("studio", None).as_deref(),
            Some("studio")
        );
        assert_eq!(
            default_agent_host("studio.tailnet.ts.net:5900", Some("mac")).as_deref(),
            Some("mac@studio.tailnet.ts.net")
        );
        assert_eq!(
            default_agent_host("vnc://ann@mini.local", Some("mac")).as_deref(),
            Some("ann@mini.local"),
            "the account in the name wins"
        );
        assert_eq!(
            default_agent_host("fd7a::1", None).as_deref(),
            Some("fd7a::1")
        );
    }

    #[test]
    fn nothing_ssh_could_mistake_for_an_option_or_a_command() {
        assert_eq!(default_agent_host("-oProxyCommand=x", None), None);
        assert_eq!(default_agent_host("mini", Some("-x")), None);
        assert_eq!(default_agent_host("mini;rm", None), None);
        assert_eq!(default_agent_host("", Some("mac")), None);
    }
}
