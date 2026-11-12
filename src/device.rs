//! Which device the pane is being looked at on.
//!
//! A terminal server can be watched from more than one app: Rex, for one, shows the
//! same pane on a Mac and on a phone, sized for whichever app last took it. A phone is
//! usually on a metered connection and a small screen, so a session there is better
//! served by fewer frames.
//!
//! Only Rex can be asked. A pane it runs has `REX_BLOCK` in its environment, and
//! `rex block call size` names the app that owns the pane's size, whose platform
//! `rex client inspect` reports. Anywhere else there is nothing to ask and the watch
//! is not started.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{Notify, watch};

/// How often to ask, when nothing has suggested asking sooner. Taking the pane on
/// another device resizes it, which asks at once; this catches the rarer case of a
/// device taking the pane at the same size.
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How long one `rex` call may take before the answer is treated as unknown.
const QUERY_PATIENCE: Duration = Duration::from_secs(2);

/// The kind of device the pane is shown on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Device {
    /// Nothing could say, or no app is showing the pane.
    #[default]
    Unknown,
    /// A computer.
    Desktop,
    /// A phone or tablet. `label` is the name the device's app gives, if it gives one.
    Handheld { label: Option<String> },
}

impl Device {
    fn from_platform(platform: &str, label: Option<String>) -> Self {
        match platform {
            "ios" | "ipados" | "android" => Device::Handheld { label },
            _ => Device::Desktop,
        }
    }
}

/// A running watch: the latest answer, and a way to ask again now.
pub struct Watch {
    pub changes: watch::Receiver<Device>,
    nudge: Arc<Notify>,
}

impl Watch {
    /// A handle that asks again now, as after the pane was resized.
    pub fn nudger(&self) -> Arc<Notify> {
        self.nudge.clone()
    }
}

/// Start watching, if the terminal is one that can be asked.
pub fn watch() -> Option<Watch> {
    let block = std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty())?;
    let (tx, rx) = watch::channel(Device::Unknown);
    let nudge = Arc::new(Notify::new());
    let woken = nudge.clone();
    tokio::spawn(async move {
        let mut owner: Option<String> = None;
        loop {
            let now = owner_of(&block).await;
            if now != owner {
                let device = match &now {
                    Some(client) => device_of(client).await,
                    None => Device::Unknown,
                };
                tracing::info!("the pane is shown on {device:?}");
                owner = now;
                if tx.send(device).is_err() {
                    return;
                }
            }
            tokio::select! {
                _ = woken.notified() => {}
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
                _ = tx.closed() => return,
            }
        }
    });
    Some(Watch { changes: rx, nudge })
}

/// The client that owns the pane's size, if any.
async fn owner_of(block: &str) -> Option<String> {
    let size = rex(&["block", "call", "-b", block, "size"]).await?;
    size.get("owner")?.as_str().map(str::to_owned)
}

async fn device_of(client: &str) -> Device {
    let Some(found) = rex(&["client", "inspect", client, "--json"]).await else {
        return Device::Unknown;
    };
    let info = &found["client"]["info"];
    match info["platform"].as_str() {
        Some(platform) => {
            Device::from_platform(platform, info["label"].as_str().map(str::to_owned))
        }
        None => Device::Unknown,
    }
}

/// Run `rex` with these arguments and parse what it prints, or `None` for any failure:
/// no `rex`, an error, a slow answer, or output that is not JSON.
async fn rex(args: &[&str]) -> Option<Value> {
    let mut command = Command::new("rex");
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(QUERY_PATIENCE, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_and_tablets_are_handheld() {
        for platform in ["ios", "ipados", "android"] {
            assert!(
                matches!(
                    Device::from_platform(platform, None),
                    Device::Handheld { .. }
                ),
                "{platform}"
            );
        }
        for platform in ["macos", "linux", "windows", "something new"] {
            assert_eq!(
                Device::from_platform(platform, None),
                Device::Desktop,
                "{platform}"
            );
        }
    }
}
