//! Which machine to connect to: Tailscale's list of them, what tuiview remembers
//! about each, and a picker for when no machine was named.
//!
//! Nothing has to be registered. The machines are the tailnet's own, with the names
//! Tailscale gives them (rename one in the Tailscale admin console and the new name
//! works here). What tuiview adds is remembered after the first successful
//! connection, in `~/.config/tuiview/hosts`: the account to log in as, the display
//! size to leave a Mac at, and a short name of your own if you want one.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::trust;

/// One machine on the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// The machine's own name, such as "Office Mac mini".
    pub host_name: String,
    /// The first label of its MagicDNS name, such as "office-mini".
    pub dns_label: String,
    pub os: String,
    pub online: bool,
    pub ips: Vec<IpAddr>,
}

impl Peer {
    /// Its first IPv4 address, as `ip:5900`.
    pub fn addr(&self) -> Option<String> {
        self.ips
            .iter()
            .find(|ip| ip.is_ipv4())
            .or(self.ips.first())
            .map(|ip| match ip {
                IpAddr::V4(v4) => format!("{v4}:5900"),
                IpAddr::V6(v6) => format!("[{v6}]:5900"),
            })
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.trim().trim_end_matches('.').to_lowercase();
        let host = self.host_name.to_lowercase();
        q == self.dns_label.to_lowercase()
            || q == host
            || q == host.replace(['’', '\''], "").replace(' ', "-")
            || self.ips.iter().any(|ip| ip.to_string() == q)
            || q.split('.').next() == Some(&self.dns_label.to_lowercase())
    }
}

/// The tailnet's other machines, from `tailscale status --json`.
pub fn tailnet_peers() -> Result<Vec<Peer>> {
    let cli = trust::tailscale_cli().context("the tailscale command was not found")?;
    let out = std::process::Command::new(&cli)
        .args(["status", "--json"])
        .output()
        .with_context(|| format!("running {} status --json", cli.display()))?;
    anyhow::ensure!(
        out.status.success(),
        "tailscale status failed; is Tailscale running?"
    );
    parse_status(&out.stdout)
}

fn parse_status(json: &[u8]) -> Result<Vec<Peer>> {
    let v: serde_json::Value = serde_json::from_slice(json).context("reading tailscale status")?;
    let mut peers = Vec::new();
    if let Some(map) = v.get("Peer").and_then(|p| p.as_object()) {
        for peer in map.values() {
            let s = |k: &str| {
                peer.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let dns = s("DNSName");
            peers.push(Peer {
                host_name: s("HostName"),
                dns_label: dns.split('.').next().unwrap_or("").to_string(),
                os: s("OS"),
                online: peer
                    .get("Online")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                ips: peer
                    .get("TailscaleIPs")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().filter_map(|i| i.as_str()?.parse().ok()).collect())
                    .unwrap_or_default(),
            });
        }
    }
    peers.sort_by(|a, b| a.dns_label.cmp(&b.dns_label));
    Ok(peers)
}

/// The peer a name on the command line means, if it names one.
pub fn find_peer<'a>(peers: &'a [Peer], query: &str) -> Option<&'a Peer> {
    peers.iter().find(|p| p.matches(query))
}

/// Which of `peers` answer on the Screen Sharing port, checked all at once.
pub fn sharing(peers: &[Peer]) -> Vec<Peer> {
    let handles: Vec<_> = peers
        .iter()
        .filter(|p| p.online)
        .cloned()
        .map(|p| {
            std::thread::spawn(move || {
                let addr: SocketAddr = p.addr()?.parse().ok()?;
                TcpStream::connect_timeout(&addr, Duration::from_millis(600)).ok()?;
                Some(p)
            })
        })
        .collect();
    handles
        .into_iter()
        .filter_map(|h| h.join().ok().flatten())
        .collect()
}

// ---------------------------------------------------------------------------
// What tuiview remembers
// ---------------------------------------------------------------------------

/// What tuiview remembers about one machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Saved {
    /// A short name of your own, such as "mini".
    pub name: Option<String>,
    /// The account to log in to a Mac as.
    pub user: Option<String>,
    /// The display size to leave a Mac at on the way out.
    pub home: Option<(u16, u16)>,
}

/// `~/.config/tuiview/hosts`: one machine per line, `host:port key=value ...`.
#[derive(Debug, Clone)]
pub struct Hosts {
    path: PathBuf,
    entries: BTreeMap<String, Saved>,
}

impl Hosts {
    pub fn open() -> Result<Self> {
        Self::at(trust::config_dir()?.join("hosts"))
    }

    pub fn at(path: PathBuf) -> Result<Self> {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut entries = BTreeMap::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut words = line.split_whitespace();
            let Some(addr) = words.next() else { continue };
            let mut saved = Saved::default();
            for word in words {
                match word.split_once('=') {
                    Some(("name", v)) => saved.name = Some(v.to_string()),
                    Some(("user", v)) => saved.user = Some(v.to_string()),
                    Some(("home", v)) => {
                        saved.home = v
                            .split_once('x')
                            .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    }
                    _ => {}
                }
            }
            entries.insert(addr.to_string(), saved);
        }
        Ok(Self { path, entries })
    }

    pub fn get(&self, addr: &str) -> Saved {
        self.entries.get(addr).cloned().unwrap_or_default()
    }

    /// The address saved under a short name of your own.
    pub fn by_name(&self, name: &str) -> Option<String> {
        self.entries
            .iter()
            .find(|(_, s)| {
                s.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .map(|(a, _)| a.clone())
    }

    /// Merge what is known about `addr` and write the file.
    pub fn remember(&mut self, addr: &str, update: Saved) -> Result<()> {
        let entry = self.entries.entry(addr.to_string()).or_default();
        if update.name.is_some() {
            entry.name = update.name;
        }
        if update.user.is_some() {
            entry.user = update.user;
        }
        if update.home.is_some() {
            entry.home = update.home;
        }
        let mut text = String::from(
            "# tuiview: what it remembers about each machine. host:port, then any of\n\
             # name=<short name>  user=<Mac account>  home=<WxH display to leave it at>\n",
        );
        for (addr, s) in &self.entries {
            text.push_str(addr);
            if let Some(n) = &s.name {
                text.push_str(&format!(" name={n}"));
            }
            if let Some(u) = &s.user {
                text.push_str(&format!(" user={u}"));
            }
            if let Some((w, h)) = s.home {
                text.push_str(&format!(" home={w}x{h}"));
            }
            text.push('\n');
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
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
// The picker
// ---------------------------------------------------------------------------

/// One line of the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub detail: String,
    pub addr: String,
}

/// The machines worth offering: every tailnet Mac answering on the Screen Sharing
/// port, by your name for it if you gave one.
pub fn choices(peers: &[Peer], hosts: &Hosts) -> Vec<Choice> {
    let mut out: Vec<Choice> = sharing(peers)
        .into_iter()
        .filter_map(|p| {
            let addr = p.addr()?;
            let saved = hosts.get(&addr);
            let label = saved.name.clone().unwrap_or_else(|| p.dns_label.clone());
            let mut detail = p.host_name.clone();
            if let Some(user) = &saved.user {
                detail.push_str(&format!(", as {user}"));
            }
            Some(Choice {
                label,
                detail,
                addr,
            })
        })
        .collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}

/// Ask which machine to connect to. Raw mode is already on, so the list is drawn and
/// the keys read by hand: arrows and Enter, a digit, or q to give up.
pub fn pick(choices: &[Choice]) -> Result<Choice> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    anyhow::ensure!(
        !choices.is_empty(),
        "no machine on your tailnet answers on the Screen Sharing port (5900). Turn on \
         Screen Sharing on the Mac, or name a machine: tuiview user@host"
    );
    let mut out = std::io::stdout();
    let mut at = 0usize;
    let draw = |out: &mut std::io::Stdout, at: usize, first: bool| -> Result<()> {
        if !first {
            // Back to the top of the list to draw it again.
            write!(out, "\x1b[{}A", choices.len() + 1)?;
        }
        write!(
            out,
            "\r\x1b[KWhich machine? (arrows and Enter, a number, or q)\r\n"
        )?;
        for (i, c) in choices.iter().enumerate() {
            let mark = if i == at { "\x1b[7m>" } else { " " };
            write!(
                out,
                "\r\x1b[K{mark} {}. {}\x1b[0m  \x1b[2m{} ({})\x1b[0m\r\n",
                i + 1,
                c.label,
                c.detail,
                c.addr
            )?;
        }
        out.flush()?;
        Ok(())
    };
    draw(&mut out, at, true)?;
    loop {
        let Event::Key(key) = read()? else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => at = at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => at = (at + 1).min(choices.len() - 1),
            KeyCode::Enter => break,
            KeyCode::Char(d) if d.is_ascii_digit() && d != '0' => {
                let i = (d as usize) - ('1' as usize);
                if i < choices.len() {
                    at = i;
                    draw(&mut out, at, false)?;
                    break;
                }
            }
            KeyCode::Char('q') | KeyCode::Esc => anyhow::bail!("cancelled"),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                anyhow::bail!("cancelled")
            }
            _ => continue,
        }
        draw(&mut out, at, false)?;
    }
    Ok(choices[at].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{
      "Self": {"HostName": "Ben’s MacBook Pro", "OS": "macOS"},
      "Peer": {
        "a": {"HostName": "Office Mac mini", "DNSName": "office-mini.tail1234.ts.net.",
              "OS": "macOS", "Online": true,
              "TailscaleIPs": ["100.101.102.103", "fd7a:115c:a1e0::1"]},
        "b": {"HostName": "localhost", "DNSName": "phone.tail1234.ts.net.",
              "OS": "iOS", "Online": true, "TailscaleIPs": ["100.101.102.104"]}
      }
    }"#;

    #[test]
    fn peers_come_from_tailscale_status() {
        let peers = parse_status(STATUS.as_bytes()).unwrap();
        assert_eq!(peers.len(), 2);
        let mini = find_peer(&peers, "office-mini").unwrap();
        assert_eq!(mini.addr().as_deref(), Some("100.101.102.103:5900"));
        // By MagicDNS name, by the machine's own name, by address.
        assert!(find_peer(&peers, "office-mini.tail1234.ts.net").is_some());
        assert!(find_peer(&peers, "Office Mac mini").is_some());
        assert!(find_peer(&peers, "100.101.102.103").is_some());
        assert!(find_peer(&peers, "nobody").is_none());
    }

    #[test]
    fn hosts_remember_and_merge() {
        let dir = std::env::temp_dir().join(format!("tuiview-hosts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut hosts = Hosts::at(dir.join("hosts")).unwrap();
        hosts
            .remember(
                "100.101.102.103:5900",
                Saved {
                    name: Some("mini".into()),
                    user: Some("mac".into()),
                    home: Some((1920, 1080)),
                },
            )
            .unwrap();
        hosts
            .remember(
                "100.101.102.103:5900",
                Saved {
                    user: Some("other".into()),
                    ..Saved::default()
                },
            )
            .unwrap();
        let again = Hosts::at(dir.join("hosts")).unwrap();
        let saved = again.get("100.101.102.103:5900");
        assert_eq!(saved.name.as_deref(), Some("mini"));
        assert_eq!(saved.user.as_deref(), Some("other"));
        assert_eq!(saved.home, Some((1920, 1080)));
        assert_eq!(
            again.by_name("MINI").as_deref(),
            Some("100.101.102.103:5900")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
