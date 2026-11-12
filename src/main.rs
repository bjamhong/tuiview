//! tuiview: a remote desktop client that draws with the Kitty graphics protocol,
//! one remote pixel per terminal pixel.

mod app;
mod cli;
mod remote;
mod render;
mod rfb;
mod session;
mod term;
mod trust;
mod ui;

use std::io::Write;

use anyhow::{Context, Result};
use clap::Parser;

use cli::Args;
use term::{Metrics, TerminalGuard, caps};

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    init_logging(&args);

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

    let (user, addr) = args.server_user_and_addr()?;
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
    let mut vnc = remote::vnc::Vnc::new(
        addr,
        password,
        remote::vnc::Options {
            quality: args.quality,
            compression: args.compression,
            local_cursor: !args.view_only,
            clipboard: !args.no_clipboard,
            push: !args.no_push,
            mac_home_size: args.mac_home_size,
        },
    )
    .with_account(user, known_hosts, !args.no_keychain)?;
    runtime.block_on(session::run(args, &caps, &guard, &mut vnc))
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
