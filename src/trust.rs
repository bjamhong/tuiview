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

#[cfg(target_os = "macos")]
pub fn keychain_get(user: &str, addr: &str) -> Option<String> {
    let bytes = security_framework::passwords::get_generic_password(
        KEYCHAIN_SERVICE,
        &keychain_account(user, addr),
    )
    .ok()?;
    String::from_utf8(bytes).ok()
}

#[cfg(target_os = "macos")]
pub fn keychain_set(user: &str, addr: &str, password: &str) -> Result<()> {
    security_framework::passwords::set_generic_password(
        KEYCHAIN_SERVICE,
        &keychain_account(user, addr),
        password.as_bytes(),
    )
    .context("saving the password to the keychain")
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
fn tailscale_cli() -> Option<PathBuf> {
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
    fn whois_name_is_the_machine_not_the_user() {
        let text = "Machine:\n  Name:          office-mini.tail1234.ts.net\n  ID: x\nUser:\n  Name:     someone@example.com\n";
        assert_eq!(
            whois_machine_name(text).as_deref(),
            Some("office-mini.tail1234.ts.net")
        );
        assert_eq!(whois_machine_name("peer not found"), None);
    }
}
