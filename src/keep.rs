//! `tuiview keep NAME [on|off]`: hold a Mac unlocked while nobody is viewing it.
//!
//! A Mac unlocked through Screen Sharing locks again when its last Screen Sharing
//! session ends, which is when tuiview quits. `keep NAME on` starts one more session
//! on that Mac, from the Mac to itself, that draws nothing; while it is open, closing
//! tuiview leaves the Mac unlocked, so agents there can keep using its windows.
//! `keep NAME off` ends it, and the Mac locks.
//!
//! - It never unlocks anything: `on` refuses while the Mac is locked. A person
//!   unlocks it in tuiview first.
//! - The Mac's password stays in this computer's keychain. `on` sends it over SSH to
//!   the keeper's standard input, and the keeper keeps it in memory only, so nothing
//!   on the Mac holds it on disk.
//! - The keeper runs on the Mac, so closing this computer doesn't end it. It doesn't
//!   start again after the Mac restarts (the Mac is locked then anyway).
//!
//! On the Mac the keeper is this same program, copied to `~/.local/bin/tuiview` by
//! `on` when it is missing or a different version.

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;

use crate::cli::Args;
use crate::remote::{Backend, Connect, Input};
use crate::trust;

/// Where the keeper connects: the Mac's own Screen Sharing.
const SELF_ADDR: &str = "127.0.0.1:5900";
/// Where `on` puts this program on the Mac (relative to its home folder).
const REMOTE_BIN: &str = ".local/bin/tuiview";
/// How often the keeper asks the Mac for anything, so its session isn't dropped as idle.
const KEEPALIVE: Duration = Duration::from_secs(60);

const USAGE: &str = "\
usage:
  tuiview keep NAME        is the keeper on, and is NAME locked?
  tuiview keep NAME on     keep NAME unlocked until `off` (NAME must be unlocked now)
  tuiview keep NAME off    stop keeping it; NAME locks

NAME is a Mac you have connected to with tuiview, so its account, password and
host key are known here.";

/// `args` is what follows `keep` on the command line.
pub fn main(args: &[String]) -> ExitCode {
    let done = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        // On the Mac, run over SSH by the commands below.
        ["--remote-start", "--user", user, "--fingerprint", fp] => remote_start(user, fp),
        ["--remote-hold", "--user", user] => remote_hold(user),
        ["--remote-stop"] => remote_stop(),
        ["--remote-status"] => remote_status(),
        // Here.
        [name] if !name.starts_with('-') => status(name),
        [name, "on"] => on(name),
        [name, "off"] => off(name),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(text) => {
            if !text.is_empty() {
                println!("{}", text.trim_end());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("tuiview keep: {err:#}");
            ExitCode::FAILURE
        }
    }
}

// --- Here: the commands people and agents run ----------------------------------------

/// What tuiview knows about the Mac called `name`.
struct Mac {
    label: String,
    addr: String,
    user: String,
    /// `user@host` for SSH.
    ssh: String,
}

fn find(name: &str) -> Result<Mac> {
    let args = Args::parse_from(["tuiview", name]);
    let target = crate::resolve_target(&args)?;
    let Some(user) = target.user.clone() else {
        bail!(
            "tuiview doesn't know the Mac account for {name}; connect to it once with \
             `tuiview {name}` first"
        );
    };
    let ssh = crate::default_agent_host(&target.label, Some(&user))
        .with_context(|| format!("can't make an SSH destination from {}", target.label))?;
    Ok(Mac {
        label: target.label,
        addr: target.addr,
        user,
        ssh,
    })
}

fn on(name: &str) -> Result<String> {
    let mac = find(name)?;
    let password = trust::keychain_get(&mac.user, &mac.addr).with_context(|| {
        format!(
            "no password for {}@{} in this computer's keychain; connect once with \
             `tuiview {name}` and let it save the password",
            mac.user, mac.addr
        )
    })?;
    let fingerprint = trust::KnownHosts::open()?
        .get(&mac.addr)?
        .with_context(|| {
            format!(
                "{}'s host key isn't pinned here; connect once with `tuiview {name}`",
                mac.addr
            )
        })?;
    install(&mac)?;
    let out = ssh(
        &mac.ssh,
        &format!(
            "{REMOTE_BIN} keep --remote-start --user {} --fingerprint {fingerprint}",
            mac.user
        ),
        Some(&password),
    )?;
    Ok(out.replace("this Mac", &mac.label))
}

fn off(name: &str) -> Result<String> {
    let mac = find(name)?;
    let out = ssh(&mac.ssh, &format!("{REMOTE_BIN} keep --remote-stop"), None)?;
    Ok(out.replace("this Mac", &mac.label))
}

fn status(name: &str) -> Result<String> {
    let mac = find(name)?;
    let out = ssh(
        &mac.ssh,
        &format!(
            "if [ -x {REMOTE_BIN} ]; then {REMOTE_BIN} keep --remote-status; \
             else echo 'the keeper is off (tuiview is not installed on this Mac)'; fi"
        ),
        None,
    )?;
    Ok(out.replace("this Mac", &mac.label))
}

/// Copy this program to the Mac unless the same version is already there.
fn install(mac: &Mac) -> Result<()> {
    let mine = format!("tuiview {}", env!("CARGO_PKG_VERSION"));
    let theirs = ssh(
        &mac.ssh,
        &format!("{REMOTE_BIN} --version 2>/dev/null || true"),
        None,
    )?;
    let exe = std::env::current_exe().context("can't find this program to copy")?;
    // Same version string isn't proof of the same build; compare sizes too.
    let size = std::fs::metadata(&exe)?.len();
    let their_size = ssh(
        &mac.ssh,
        &format!("stat -f %z {REMOTE_BIN} 2>/dev/null || true"),
        None,
    )?;
    if theirs.trim() == mine && their_size.trim() == size.to_string() {
        return Ok(());
    }
    let staged = format!("{REMOTE_BIN}.new");
    ssh(&mac.ssh, "mkdir -p .local/bin", None)?;
    let copied = Command::new("scp")
        .args(["-q", "-o", "BatchMode=yes"])
        .arg(&exe)
        .arg(format!("{}:{staged}", mac.ssh))
        .status()
        .context("failed to run scp")?;
    if !copied.success() {
        bail!("couldn't copy tuiview to {}", mac.ssh);
    }
    // Replace by renaming, so a keeper running the old copy is left alone.
    ssh(
        &mac.ssh,
        &format!("chmod 755 {staged} && mv -f {staged} {REMOTE_BIN}"),
        None,
    )?;
    Ok(())
}

/// Run `command` on `host` and return what it printed. `stdin` is sent as one line.
fn ssh(host: &str, command: &str, stdin: Option<&str>) -> Result<String> {
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-T",
            host,
            command,
        ])
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run ssh")?;
    if let Some(line) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        pipe.write_all(line.as_bytes())?;
        pipe.write_all(b"\n")?;
    }
    let out = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim().trim_start_matches("tuiview keep: ");
        bail!("{}", if err.is_empty() { text.trim() } else { err });
    }
    Ok(text)
}

// --- On the Mac -------------------------------------------------------------------------

fn state_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME isn't set")?;
    let dir = PathBuf::from(home).join(".local/state/tuiview");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn pid_file() -> Result<PathBuf> {
    Ok(state_dir()?.join("keep.pid"))
}

fn log_file() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME isn't set")?;
    let dir = PathBuf::from(home).join("Library/Logs/tuiview");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("keep.log"))
}

/// The running keeper's pid and when it started holding, if one is running.
fn running() -> Result<Option<(i32, String)>> {
    let path = pid_file()?;
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let mut parts = text.splitn(2, ' ');
    let Some(pid) = parts.next().and_then(|p| p.trim().parse::<i32>().ok()) else {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    };
    let since = parts.next().unwrap_or("").trim().to_string();
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    if unsafe { libc::kill(pid, 0) } != 0 {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    Ok(Some((pid, since)))
}

/// Whether this Mac's screen is locked, from the console session's own flag.
fn locked() -> Result<bool> {
    let out = Command::new("ioreg")
        .args(["-n", "Root", "-d1", "-a"])
        .output()
        .context("failed to run ioreg")?;
    Ok(String::from_utf8_lossy(&out.stdout).contains("CGSSessionScreenIsLocked"))
}

fn lock_word() -> String {
    match locked() {
        Ok(true) => "locked".into(),
        Ok(false) => "unlocked".into(),
        Err(_) => "lock state unknown".into(),
    }
}

fn now() -> String {
    Command::new("date")
        .arg("+%Y-%m-%d %H:%M")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn read_password() -> Result<String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    if line.is_empty() {
        bail!("no password was given on standard input");
    }
    Ok(line)
}

fn remote_status() -> Result<String> {
    Ok(match running()? {
        Some((pid, since)) => {
            format!(
                "the keeper is on (since {since}, pid {pid}); this Mac is {}",
                lock_word()
            )
        }
        None => format!("the keeper is off; this Mac is {}", lock_word()),
    })
}

fn remote_start(user: &str, fingerprint: &str) -> Result<String> {
    let password = read_password()?;
    if let Some((pid, since)) = running()? {
        return Ok(format!(
            "the keeper is already on (since {since}, pid {pid})"
        ));
    }
    if locked()? {
        bail!("this Mac is locked: unlock it in tuiview first, then turn the keeper on");
    }
    // The fingerprint was pinned for this Mac's Tailscale address; it is the same
    // server, reached here at its own loopback address.
    trust::KnownHosts::open()?.set(SELF_ADDR, fingerprint)?;

    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file()?)?;
    let exe = std::env::current_exe()?;
    let mut child = {
        use std::os::unix::process::CommandExt;
        Command::new(exe)
            .args(["keep", "--remote-hold", "--user", user])
            .stdin(Stdio::piped())
            .stdout(log.try_clone()?)
            .stderr(log)
            // Its own process group: nothing sent to this SSH session reaches it.
            .process_group(0)
            .spawn()
            .context("failed to start the keeper")?
    };
    {
        let mut pipe = child.stdin.take().context("no pipe to the keeper")?;
        pipe.write_all(password.as_bytes())?;
        pipe.write_all(b"\n")?;
    }
    // Wait until it is holding (it writes the pid file) or gives up.
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            let mut tail = String::new();
            let _ = std::fs::File::open(log_file()?).and_then(|mut f| f.read_to_string(&mut tail));
            let last = tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            bail!("the keeper stopped ({status}): {last}");
        }
        if let Some((pid, since)) = running()?
            && pid == child.id() as i32
        {
            return Ok(format!(
                "the keeper is on (since {since}, pid {pid}); this Mac stays unlocked until \
                 `tuiview keep NAME off`"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("the keeper didn't connect within 20 s (log: ~/Library/Logs/tuiview/keep.log)")
}

fn remote_stop() -> Result<String> {
    let Some((pid, _)) = running()? else {
        return Ok(format!(
            "the keeper was already off; this Mac is {}",
            lock_word()
        ));
    };
    // SAFETY: plain signals to a pid read from our own pid file.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && unsafe { libc::kill(pid, 0) } == 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let _ = std::fs::remove_file(pid_file()?);
    // macOS locks a moment after the last session ends.
    std::thread::sleep(Duration::from_secs(2));
    Ok(format!("the keeper is off; this Mac is {}", lock_word()))
}

/// The keeper itself: one quiet Screen Sharing session to this Mac, held until stopped.
fn remote_hold(user: &str) -> Result<String> {
    let password = read_password()?;
    // SAFETY: before any threads exist; the session's SSH connection going away must
    // not end the keeper.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .try_init();

    let defaults = Args::parse_from(["tuiview"]);
    let vnc = crate::remote::vnc::Vnc::new(
        SELF_ADDR.to_string(),
        Some(password),
        crate::remote::vnc::Options {
            quality: defaults.quality,
            compression: defaults.compression,
            local_cursor: false,
            clipboard: false,
            push: false,
            // Leave the display as it is.
            mac_home_size: None,
        },
    )
    .with_account(
        Some(user.to_string()),
        trust::KnownHosts::open().ok(),
        false,
    )?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("failed to start the async runtime")?;
    runtime.block_on(async {
        let backend = vnc.connect().await.map_err(|err| {
            anyhow::anyhow!("couldn't connect to this Mac's Screen Sharing: {err}")
        })?;
        let pid = std::process::id();
        let since = now();
        std::fs::write(pid_file()?, format!("{pid} {since}\n"))?;
        tracing::info!(pid, "holding this Mac unlocked");
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut tick = tokio::time::interval(KEEPALIVE);
        let why = loop {
            tokio::select! {
                _ = term.recv() => break "turned off".to_string(),
                _ = tokio::signal::ctrl_c() => break "interrupted".to_string(),
                _ = tick.tick() => {
                    let _ = backend.send(Input::Refresh { incremental: true }).await;
                }
                update = backend.recv() => if let Err(err) = update {
                    break format!("the session ended: {err:#}");
                },
            }
        };
        backend.close().await;
        // Only remove the pid file if it is still ours.
        if let Ok(text) = std::fs::read_to_string(pid_file()?)
            && text.starts_with(&format!("{pid} "))
        {
            let _ = std::fs::remove_file(pid_file()?);
        }
        tracing::info!("let go: {why}");
        Ok(String::new())
    })
}

#[cfg(test)]
mod tests {
    use super::main;

    #[test]
    fn wrong_arguments_print_usage_and_fail() {
        assert_eq!(main(&[]), std::process::ExitCode::from(2));
        assert_eq!(
            main(&["mini".into(), "maybe".into()]),
            std::process::ExitCode::from(2)
        );
        assert_eq!(
            main(&["--remote-hold".into()]),
            std::process::ExitCode::from(2)
        );
    }
}
