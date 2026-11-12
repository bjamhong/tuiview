//! What this client remembers and checks about the machines it connects to.
//!
//! * **Host keys.** A Mac's Screen Sharing host key is pinned on first use, the way
//!   SSH does it, in `known_hosts` under the config directory. A key that changes
//!   later stops the connection.
//! * **Passwords.** The password for a Mac account goes in the login keychain,
//!   never in a file or the environment, and only when the user says so.
//! * **The network.** By default a connection must go to one of the user's own
//!   Tailscale devices. Tailscale encrypts the link and proves the other end is the
//!   device it claims to be, which covers what a VNC login does not.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result};

/// The keychain service name entries are stored under.
const KEYCHAIN_SERVICE: &str = "tuiview";

/// `$XDG_CONFIG_HOME/tuiview`, else `~/.config/tuiview`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("tuiview"));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config").join("tuiview"))
}

// ---------------------------------------------------------------------------
// Host key pins
// ---------------------------------------------------------------------------

/// Pinned host keys: one `host:port fingerprint` per line.
#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn open() -> Result<Self> {
        Ok(Self {
            path: config_dir()?.join("known_hosts"),
        })
    }

    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn entries(&self) -> Result<Vec<(String, String)>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| {
                let (host, fp) = l.split_once(char::is_whitespace)?;
                Some((host.to_string(), fp.trim().to_string()))
            })
            .collect())
    }

    /// The fingerprint pinned for `addr`, if any.
    pub fn get(&self, addr: &str) -> Result<Option<String>> {
        Ok(self
            .entries()?
            .into_iter()
            .find(|(h, _)| h == addr)
            .map(|(_, fp)| fp))
    }

    /// Pin `fingerprint` for `addr`, replacing any earlier pin.
    pub fn set(&self, addr: &str, fingerprint: &str) -> Result<()> {
        let mut entries = self.entries()?;
        entries.retain(|(h, _)| h != addr);
        entries.push((addr.to_string(), fingerprint.to_string()));
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut text = String::from(
            "# tuiview: pinned macOS Screen Sharing host keys (SHA-256 of the RSA key)\n",
        );
        for (h, fp) in &entries {
            text.push_str(&format!("{h} {fp}\n"));
        }
        std::fs::write(&self.path, text)
            .with_context(|| format!("writing {}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Keychain
// ---------------------------------------------------------------------------

/// The keychain account an entry is stored under: `user@host:port`.
pub fn keychain_account(user: &str, addr: &str) -> String {
    format!("{user}@{addr}")
}

/// Apple's keychain tool. tuiview reaches the keychain through it rather than the
/// Security framework because macOS ties an item's access list to the exact program:
/// an unsigned build is a new program every time it is rebuilt, so every update of
/// tuiview asked again. `security` is signed by Apple and stays the same program,
/// so once allowed it stays allowed.
#[cfg(target_os = "macos")]
const SECURITY: &str = "/usr/bin/security";

/// How long the keychain may take before it is taken to be asking for approval in a
/// dialog. That dialog is on the Mac's own screen, which someone using the session
/// from elsewhere (Rex on a phone) cannot reach, so the password is asked for in the
/// terminal instead.
#[cfg(target_os = "macos")]
const KEYCHAIN_PATIENCE: std::time::Duration = std::time::Duration::from_secs(4);

/// Run `security`, feeding it `input`, and give up after [`KEYCHAIN_PATIENCE`].
/// `None` means it was still waiting, most likely on an approval dialog.
#[cfg(target_os = "macos")]
fn security(args: &[&str], input: Option<&[u8]>) -> Option<std::process::Output> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    let mut child = Command::new(SECURITY)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(data);
    }
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = Vec::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_end(&mut stderr);
                }
                return Some(std::process::Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                });
            }
            Ok(None) if started.elapsed() < KEYCHAIN_PATIENCE => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::warn!(
                    "the keychain did not answer in {KEYCHAIN_PATIENCE:?}; it is probably asking for approval on the Mac's screen"
                );
                return None;
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub fn keychain_get(user: &str, addr: &str) -> Option<String> {
    // `-g` rather than `-w`: `-w` prints a password with any non-ASCII byte as bare
    // hex, which a password that happens to be hex digits cannot be told apart from.
    let account = keychain_account(user, addr);
    let args = [
        "find-generic-password",
        "-s",
        KEYCHAIN_SERVICE,
        "-a",
        &account,
        "-g",
    ];
    let Some(out) = security(&args, None) else {
        let _ = crate::say(
            "The keychain wants approval on this Mac's screen (choose Always Allow there \
             to stop it asking). Asking here instead.",
        );
        return None;
    };
    if !out.status.success() {
        return None;
    }
    parse_password_line(&String::from_utf8_lossy(&out.stderr))
}

/// The password from `security find-generic-password -g`'s `password:` line: either
/// `"text"` for printable ASCII, or `0x<hex>  "<escaped>"` for anything else.
fn parse_password_line(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.strip_prefix("password: "))?;
    if let Some(hex) = line.strip_prefix("0x") {
        let hex = hex.split_whitespace().next()?;
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        return String::from_utf8(bytes).ok();
    }
    // Printable passwords come between quotes, with nothing inside escaped.
    line.strip_prefix('"')?
        .strip_suffix('"')
        .map(str::to_string)
}

/// Quote a word for `security -i`, which splits its input the way a shell does.
fn security_quote(word: &str) -> String {
    format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(target_os = "macos")]
pub fn keychain_set(user: &str, addr: &str, password: &str) -> Result<()> {
    anyhow::ensure!(
        !password.contains(['\n', '\r']),
        "a password with a line break cannot be kept in the keychain this way"
    );
    let account = keychain_account(user, addr);
    // Fed through stdin to `security -i` so the password never appears in a process
    // listing, as `-w password` on the command line would. `-T` lets `security`
    // itself read the item without asking.
    let command = format!(
        "add-generic-password -U -s {} -a {} -l {} -T {SECURITY} -w {}\n",
        security_quote(KEYCHAIN_SERVICE),
        security_quote(&account),
        security_quote(&format!("tuiview: {account}")),
        security_quote(password),
    );
    let out = security(&["-i"], Some(command.as_bytes())).context(
        "the keychain wants approval on this Mac's screen to save the password; it was not saved",
    )?;
    anyhow::ensure!(
        out.status.success(),
        "saving the password to the keychain failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn keychain_get(_user: &str, _addr: &str) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn keychain_set(_user: &str, _addr: &str, _password: &str) -> Result<()> {
    anyhow::bail!("there is no keychain on this system")
}

// ---------------------------------------------------------------------------
// Tailscale
// ---------------------------------------------------------------------------

/// The Tailscale command: on the PATH, else inside the Mac app.
pub fn tailscale_cli() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join("tailscale"))
            .find(|p| p.is_file())
    });
    on_path.or_else(|| {
        let app = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
        app.is_file().then_some(app)
    })
}

/// Check that `addr` (`host:port`) is one of this tailnet's devices, and return
/// the device's name.
///
/// Every address the name resolves to has to be a tailnet peer: a name that
/// resolves to a tailnet address and a LAN one would otherwise let the connection
/// leave the tailnet.
pub fn require_tailnet(addr: &str) -> Result<String> {
    use std::net::ToSocketAddrs;
    let ips: Vec<std::net::IpAddr> = addr
        .to_socket_addrs()
        .with_context(|| format!("resolving {addr}"))?
        .map(|a| a.ip())
        .collect();
    anyhow::ensure!(!ips.is_empty(), "{addr} resolved to no address");

    let cli = tailscale_cli().context(
        "tuiview only connects over Tailscale by default, and the tailscale command was not \
         found. Install Tailscale, or pass --any-network to connect anyway",
    )?;
    let mut name = String::new();
    for ip in &ips {
        let out = Command::new(&cli)
            .arg("whois")
            .arg(ip.to_string())
            .output()
            .with_context(|| format!("running {} whois", cli.display()))?;
        anyhow::ensure!(
            out.status.success(),
            "{ip} is not one of your Tailscale devices. tuiview connects only over Tailscale \
             by default, which encrypts the link and proves which machine is at the other end. \
             Use the Mac's Tailscale name or 100.x address, or pass --any-network to connect \
             anyway"
        );
        if name.is_empty() {
            name = whois_machine_name(&String::from_utf8_lossy(&out.stdout)).unwrap_or_default();
        }
    }
    Ok(name)
}

/// The `Name:` under `Machine:` in `tailscale whois` output.
fn whois_machine_name(text: &str) -> Option<String> {
    let mut in_machine = false;
    for line in text.lines() {
        if line.starts_with("Machine:") {
            in_machine = true;
            continue;
        }
        if in_machine {
            if !line.starts_with(char::is_whitespace) {
                break;
            }
            if let Some(name) = line.trim().strip_prefix("Name:") {
                return Some(name.trim().trim_end_matches('.').to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_round_trip_and_replace() {
        let dir = std::env::temp_dir().join(format!("tuiview-known-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hosts = KnownHosts::at(dir.join("known_hosts"));
        assert_eq!(hosts.get("mac:5900").unwrap(), None);
        hosts.set("mac:5900", "AA:BB").unwrap();
        hosts.set("other:5900", "CC:DD").unwrap();
        hosts.set("mac:5900", "EE:FF").unwrap();
        assert_eq!(hosts.get("mac:5900").unwrap().as_deref(), Some("EE:FF"));
        assert_eq!(hosts.get("other:5900").unwrap().as_deref(), Some("CC:DD"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(hosts.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keychain_passwords_parse_in_both_of_security_s_forms() {
        assert_eq!(
            parse_password_line("password: \"ca\"fe 12\"\n").as_deref(),
            Some("ca\"fe 12")
        );
        let hex =
            "password: 0x70C3A4737377C3B6726420C3A9  \"p\\303\\244ssw\\303\\266rd \\303\\251\"";
        assert_eq!(parse_password_line(hex).as_deref(), Some("pässwörd é"));
        // A printable password made of hex digits stays text.
        assert_eq!(
            parse_password_line("password: \"cafe1234\"").as_deref(),
            Some("cafe1234")
        );
        assert_eq!(parse_password_line("keychain: \"x\""), None);
        assert_eq!(security_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    /// Against the real keychain, with an item of its own that it removes again.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "touches the login keychain; run with --ignored"]
    fn keychain_round_trip() {
        let user = "tuiview-selftest";
        let addr = "probe:1";
        for pw in [
            "plain",
            "with \"quotes\" and \\ backslash",
            "pässwörd é",
            "cafe1234",
        ] {
            keychain_set(user, addr, pw).unwrap();
            assert_eq!(keychain_get(user, addr).as_deref(), Some(pw));
        }
        let _ = Command::new(SECURITY)
            .args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a"])
            .arg(keychain_account(user, addr))
            .output();
    }

    #[test]
    fn whois_name_is_the_machine_not_the_user() {
        let text = "Machine:\n  Name:          office-mini.tail1234.ts.net\n  ID: x\nUser:\n  Name:     someone@example.com\n";
        assert_eq!(
            whois_machine_name(text).as_deref(),
            Some("office-mini.tail1234.ts.net")
        );
        assert_eq!(whois_machine_name("peer not found"), None);
    }
}
