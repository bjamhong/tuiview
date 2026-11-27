//! The RFB backend.
//!
//! Everything RFB-shaped that the session used to carry is here: which encodings to
//! negotiate, the fence flags behind a latency probe, and the continuous-updates
//! dance. The session is left with the two facts it acts on -- whether frames arrive
//! unasked, and whether a round trip can be measured -- which arrive as
//! [`Update::Pushing`] and [`Update::LatencyAvailable`].

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpStream;

use super::{Connect, ConnectError, Input, Rect, ResizeStatus, Update};
use crate::rfb::{
    AppleAccount, ClipboardCaps, PixelFormat, VncClient, VncConnector, VncEncoding, VncError,
    VncEvent, X11Event,
};
use crate::trust::{self, KnownHosts};

/// How long to wait for the TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Marks a fence as our own latency probe rather than a synchronisation request.
const RTT_PROBE_MARKER: &[u8] = b"tuiview-rtt";

/// What to ask the server for, once connected.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub quality: Option<u8>,
    pub compression: Option<u8>,
    /// Ask the server for the cursor shape, so the pointer can be drawn locally
    /// instead of waiting for a round trip.
    pub local_cursor: bool,
    /// Offer to exchange clipboards at all.
    pub clipboard: bool,
    /// Let the server push frames instead of answering one request at a time.
    ///
    /// Cheaper by a round trip per frame, and unbounded: a server pushing as fast as it
    /// can encode decides how hard both ends work, and every update has to be decoded
    /// whether or not there is time to draw it. Turning it off puts the pace back in the
    /// client's hands, at a round trip per frame.
    pub push: bool,
    /// The display size to leave a Mac at on the way out, if tuiview resized it.
    pub mac_home_size: Option<(u16, u16)>,
}

/// Where the password in hand came from, which decides what a refusal means and
/// whether to offer to keep it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasswordSource {
    /// `--password-file` or `VNC_PASSWORD`.
    Given,
    Keychain,
    Prompted,
}

/// An RFB server, and what it takes to connect to it.
pub struct Vnc {
    addr: String,
    password: Option<String>,
    password_source: Option<PasswordSource>,
    opts: Options,
    /// The account to log in as on a Mac.
    user: Option<String>,
    /// Keep a prompted Mac password in the keychain if the user agrees.
    use_keychain: bool,
    known_hosts: Option<KnownHosts>,
    /// The pin for this host, from `known_hosts` or approved in this run.
    host_key_pin: Option<String>,
    /// The pin was approved in this run and is not saved yet.
    pin_is_new: bool,
    /// Where to remember the account and the Mac's own display size.
    hosts: Option<crate::hosts::Hosts>,
    #[allow(dead_code)] // For notes and logs; the hosts file keys on the address.
    label: Option<String>,
    /// The display size the last connection found the server at.
    found_size: std::sync::Mutex<Option<(u16, u16)>>,
    /// An SSH destination where tuiview-agent can be started, for the fast path.
    agent_host: Option<String>,
}

impl Vnc {
    pub fn new(addr: String, password: Option<String>, opts: Options) -> Self {
        let password_source = password.as_ref().map(|_| PasswordSource::Given);
        Self {
            addr,
            password,
            password_source,
            opts,
            user: None,
            use_keychain: false,
            known_hosts: None,
            host_key_pin: None,
            pin_is_new: false,
            hosts: None,
            label: None,
            agent_host: None,
            found_size: std::sync::Mutex::new(None),
        }
    }

    /// Remember the account and the Mac's own display size in `hosts` after a
    /// successful login, under `label` if given.
    /// Take the picture from tuiview-agent on `host` (an SSH destination) whenever it
    /// can, keeping Screen Sharing for everything else and for when it cannot.
    pub fn with_agent(mut self, host: Option<String>) -> Self {
        self.agent_host = host;
        self
    }

    pub fn remembering(
        mut self,
        hosts: Option<crate::hosts::Hosts>,
        label: Option<String>,
    ) -> Self {
        self.hosts = hosts;
        self.label = label;
        self
    }

    /// Log in to a Mac as `user`, with pins from `known_hosts` and, when
    /// `use_keychain`, a password from the keychain.
    pub fn with_account(
        mut self,
        user: Option<String>,
        known_hosts: Option<KnownHosts>,
        use_keychain: bool,
    ) -> Result<Self> {
        if let Some(hosts) = &known_hosts {
            self.host_key_pin = hosts.get(&self.addr)?;
        }
        if use_keychain
            && self.password.is_none()
            && let Some(user) = &user
            && let Some(password) = trust::keychain_get(user, &self.addr)
        {
            self.password = Some(password);
            self.password_source = Some(PasswordSource::Keychain);
        }
        self.user = user;
        self.known_hosts = known_hosts;
        self.use_keychain = use_keychain;
        Ok(self)
    }
}

impl Connect for Vnc {
    type Backend = VncBackend;

    fn address(&self) -> &str {
        &self.addr
    }

    fn use_password(&mut self, password: String) {
        self.password = Some(password);
        self.password_source = Some(PasswordSource::Prompted);
    }

    fn approve_host_key(&mut self, fingerprint: String) {
        self.host_key_pin = Some(fingerprint);
        self.pin_is_new = true;
    }

    fn after_connect(&mut self) -> Result<()> {
        if let Some(hosts) = self.hosts.as_mut() {
            let saved = hosts.get(&self.addr);
            let found = self.found_size.lock().ok().and_then(|f| *f);
            // The Mac's own size, the first time it is seen, and only if it looks like
            // a real display rather than a pane-sized one an earlier session left.
            let home = found.filter(|&(w, h)| saved.home.is_none() && w >= 1024 && h >= 768);
            // No name: the tailnet's own is used until you give one in the hosts file.
            let update = crate::hosts::Saved {
                name: None,
                user: self.user.clone().filter(|u| saved.user.as_ref() != Some(u)),
                home,
            };
            if update != crate::hosts::Saved::default()
                && let Err(err) = hosts.remember(&self.addr, update)
            {
                tracing::warn!("could not remember {}: {err:#}", self.addr);
            }
        }
        if self.pin_is_new
            && let (Some(hosts), Some(pin)) = (&self.known_hosts, &self.host_key_pin)
        {
            // Only now: the Mac has proved it holds the account's verifier, which a
            // key substituted on the way could not do.
            hosts.set(&self.addr, pin)?;
            self.pin_is_new = false;
        }
        if self.use_keychain
            && self.password_source == Some(PasswordSource::Prompted)
            && let (Some(user), Some(password)) = (&self.user, &self.password)
        {
            let question = format!(
                "Keep the password for {user}@{} in your keychain?",
                self.addr
            );
            if crate::prompt_yes_no(&question, true)? {
                trust::keychain_set(user, &self.addr, password)?;
            }
            self.password_source = Some(PasswordSource::Keychain);
        }
        Ok(())
    }

    async fn connect(&self) -> Result<Self::Backend, ConnectError> {
        match self.try_connect().await {
            Ok(client) => {
                // Seeded from ServerInit rather than left at zero: the server may
                // answer SetEncodings before it sends a single rectangle, and
                // continuous updates enabled for a 0x0 rectangle is a black screen.
                let size = client.resolution().await;
                let apple = client.is_apple().await;
                if let Ok(mut found) = self.found_size.lock() {
                    *found = Some(size);
                }
                Ok(VncBackend::new(
                    client,
                    size,
                    self.opts,
                    apple,
                    self.agent_host.as_deref(),
                ))
            }
            Err(VncError::NoPassword) => Err(ConnectError::NeedsPassword),
            Err(VncError::HostKeyUnknown { fingerprint, bits }) => {
                Err(ConnectError::UnknownHostKey { fingerprint, bits })
            }
            // Refused passwords can be asked for again, unless they were given on
            // the command line, where asking would surprise a script.
            Err(VncError::AuthFailed(why))
                if self.password_source != Some(PasswordSource::Given) =>
            {
                Err(ConnectError::BadPassword(why))
            }
            Err(VncError::WrongPassword) if self.password_source != Some(PasswordSource::Given) => {
                Err(ConnectError::BadPassword("wrong password".into()))
            }
            Err(err) => Err(ConnectError::Failed(
                anyhow::anyhow!("{err}").context(format!("connecting to {}", self.addr)),
            )),
        }
    }
}

impl Vnc {
    async fn try_connect(&self) -> Result<VncClient, VncError> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&self.addr))
            .await
            .map_err(|_| VncError::General(format!("timed out connecting to {}", self.addr)))?
            .map_err(VncError::IoError)?;
        // Input latency is the whole point; do not let Nagle sit on a click.
        stream.set_nodelay(true).map_err(VncError::IoError)?;

        let password = self.password.clone();
        VncConnector::new(stream)
            .set_auth_method(async move { password.ok_or(VncError::NoPassword) })
            // Only used if the server turns out to be a Mac.
            .set_apple_account(AppleAccount {
                username: self.user.clone().unwrap_or_default(),
                host_key_pin: self.host_key_pin.clone(),
                home_size: self.opts.mac_home_size,
            })
            // Order is preference order. Tight first: it is what every modern server
            // does best, and its JPEG rectangles are the cheapest way to move a busy
            // screen.
            .add_encoding(VncEncoding::Tight)
            .add_encoding(VncEncoding::Zrle)
            .add_encoding(VncEncoding::CopyRect)
            .add_encoding(VncEncoding::Raw)
            .add_encoding(VncEncoding::ExtendedDesktopSizePseudo)
            .add_encoding(VncEncoding::DesktopSizePseudo)
            .add_encoding(VncEncoding::LastRectPseudo)
            // Ask the server to push frames rather than answer a request each time, which
            // saves a round trip per frame; Fence is what makes that safe to negotiate.
            //
            // Not advertised with --no-push. A server announces the extension by answering
            // `SetEncodings`, and only a client that asked for it may enable it -- so
            // leaving it out here is what makes the whole arrangement never happen, rather
            // than being offered and declined later. Fence stays either way: it is a
            // separate extension, and the latency probe is built on it.
            .add_encodings(if self.opts.push {
                &[VncEncoding::ContinuousUpdatesPseudo][..]
            } else {
                &[]
            })
            .add_encoding(VncEncoding::FencePseudo)
            // And to tell us its lock-key state, so a caps lock that disagrees with the
            // local keyboard can be corrected instead of shouting.
            .add_encoding(VncEncoding::QemuLedStatePseudo)
            // Asking for the cursor shape stops the server drawing the pointer into the
            // framebuffer, which is what lets it move at local speed instead of waiting for
            // a round trip. Not asked for in a view-only session: there is no local pointer
            // worth drawing there, and letting the server composite its own is the only way
            // to see where the real one is.
            .add_encodings(if self.opts.local_cursor {
                &[VncEncoding::CursorPseudo][..]
            } else {
                &[]
            })
            // The clipboard in UTF-8 rather than Latin-1, and announced rather than
            // pushed. Left out entirely with --no-clipboard: the encoding is a standing
            // offer to exchange clipboards, and a session that wants none should not
            // make it.
            .add_encodings(if self.opts.clipboard {
                &[VncEncoding::ExtendedClipboardPseudo][..]
            } else {
                &[]
            })
            .set_quality(self.opts.quality)
            .set_compression(self.opts.compression)
            .allow_shared(true)
            // BGRA is what an x86 server produces natively, so this is the format
            // that costs neither side a swizzle on the wire. The pack to RGB happens
            // once per tile at the end of the pipeline.
            .set_pixel_format(PixelFormat::bgra())
            .build()?
            .try_start()
            .await?
            .finish()
    }
}

/// What the backend has to remember between events.
#[derive(Default)]
struct State {
    /// Replies the protocol owes the server, waiting to go out.
    ///
    /// Queued rather than sent on the spot because [`Backend::recv`] is cancelled
    /// every time a keystroke or a render tick beats it, and awaiting a send after
    /// an update has been taken off the wire would lose that update. Nothing here
    /// waits long: the session is back in `recv` within microseconds, and the queue
    /// is flushed before anything else is read.
    outbox: VecDeque<X11Event>,
    /// A fence has been seen, so the server understands them.
    fence_seen: bool,
    /// Continuous updates are on, and for which framebuffer size.
    ///
    /// The server remembers the rectangle it was told to push and a resize does not
    /// change its mind, so this has to be said again after one -- the difference
    /// between a desktop that grows and one that grows a black band down two sides.
    pushing_for: Option<(u16, u16)>,
    /// Whether the server is allowed to push at all. False under `--no-push`, where the
    /// extension is never offered -- and a server that announces it regardless is not
    /// taken up on it, since the point is the pace and not the negotiation.
    push_wanted: bool,
    /// The framebuffer size, tracked so a resize can re-arm the above.
    ///
    /// A second copy of what the engine already knows, because deciding to re-arm
    /// happens inside a lock with nothing to await on. Both are derived the same
    /// way: a reported resolution, or a layout the server stands behind.
    size: (u16, u16),
    /// What the server accepts on the extended clipboard, once its `caps` message has
    /// arrived. `None` means the extension is not in play and the Latin-1 `CutText`
    /// messages are all there is.
    clipboard: Option<ClipboardCaps>,
    /// Text we have told the server we hold and have not been asked for yet.
    ///
    /// The extension moves ownership before it moves data: a local paste announces
    /// itself, and the bytes go over when something on the remote side pastes. Kept
    /// rather than taken when that happens, because it can be pasted more than once.
    announced: Option<String>,
    /// Whether the session asked for clipboards to be exchanged at all.
    clipboard_wanted: bool,
}

/// A live RFB session.
pub struct VncBackend {
    client: VncClient,
    state: Mutex<State>,
    /// macOS Screen Sharing, where a resize is a virtual display rebuilt.
    apple: bool,
    /// tuiview-agent's picture, when there is an agent to take it from.
    agent: Option<AgentLink>,
}

/// The agent's stream and what it has decided about the picture.
struct AgentLink {
    host: String,
    stream: Mutex<Option<super::agent::AgentStream>>,
    /// Kept to hand a restarted stream.
    tx: tokio::sync::mpsc::Sender<super::agent::AgentEvent>,
    events: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<super::agent::AgentEvent>>,
    /// Since when the agent's pictures have been the wrong size, if they are.
    mismatched_since: Mutex<Option<std::time::Instant>>,
    /// The frame rate the session asked for, for a restarted stream.
    fps: std::sync::atomic::AtomicU32,
    /// Pictures are coming from the agent: Screen Sharing is asked for updates only
    /// often enough to keep the pointer's shape current.
    active: std::sync::atomic::AtomicBool,
    /// When Screen Sharing was last asked for an update while the agent was active.
    asked_at: Mutex<std::time::Instant>,
    /// Updates to hand over before reading anything else: a picture's end.
    pending: Mutex<VecDeque<Update>>,
}

/// How often Screen Sharing is still asked while the agent supplies the picture: its
/// answers carry the pointer's shape, which the agent leaves out.
const AGENT_SIDE_REFRESH: Duration = Duration::from_secs(1);

/// How long the agent's pictures may be the wrong size before it is started again.
const AGENT_RESTART_AFTER: Duration = Duration::from_millis(1500);

/// How long a Mac's pane has to hold its size before a new display is asked for.
/// About the time a Mac takes to rebuild its display (0.3 s on a Mac mini): long
/// enough that a burst of resizes becomes one request, short enough not to feel slow.
const APPLE_RESIZE_SETTLE: Duration = Duration::from_millis(300);

/// How long a Mac is left after a resize before the next: see `Backend::resize_gap`.
const APPLE_RESIZE_GAP: Duration = Duration::from_secs(1);

impl VncBackend {
    fn new(
        client: VncClient,
        size: (u16, u16),
        opts: Options,
        apple: bool,
        agent_host: Option<&str>,
    ) -> Self {
        let agent = match agent_host {
            Some(host) if apple => {
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                match super::agent::AgentStream::start(host, 60, 8_000_000, tx.clone()) {
                    Ok(stream) => {
                        tracing::info!("starting tuiview-agent on {host}");
                        Some(AgentLink {
                            host: host.to_string(),
                            stream: Mutex::new(Some(stream)),
                            tx,
                            events: tokio::sync::Mutex::new(rx),
                            mismatched_since: Mutex::new(None),
                            fps: std::sync::atomic::AtomicU32::new(60),
                            active: std::sync::atomic::AtomicBool::new(false),
                            asked_at: Mutex::new(std::time::Instant::now()),
                            pending: Mutex::new(VecDeque::new()),
                        })
                    }
                    Err(err) => {
                        tracing::warn!("tuiview-agent could not be started on {host}: {err:#}");
                        None
                    }
                }
            }
            _ => None,
        };
        Self {
            client,
            apple,
            agent,
            state: Mutex::new(State {
                size,
                clipboard_wanted: opts.clipboard,
                push_wanted: opts.push,
                ..State::default()
            }),
        }
    }

    /// Send whatever the protocol owes the server.
    ///
    /// Called before reading, never after: cancellation here costs nothing, because
    /// an event that fails to go out is still in the queue.
    async fn flush(&self) -> Result<()> {
        loop {
            let Some(event) = self.state.lock().unwrap().outbox.front().cloned() else {
                return Ok(());
            };
            self.client
                .input(event)
                .await
                .map_err(|err| anyhow::anyhow!("{err}"))
                .context("failed to answer the server")?;
            self.state.lock().unwrap().outbox.pop_front();
        }
    }

    /// Turn one RFB event into an update, queueing whatever reply it obliges.
    fn translate(&self, event: VncEvent) -> Option<Update> {
        self.state.lock().unwrap().translate(event)
    }
}

impl State {
    /// Turn one RFB event into an update, queueing whatever reply it obliges.
    ///
    /// `None` means the event was pure protocol and the session has no business
    /// hearing about it.
    fn translate(&mut self, event: VncEvent) -> Option<Update> {
        match event {
            VncEvent::RawImage(rect, data) => Some(Update::Bgra(rect, data)),
            VncEvent::JpegImage(rect, data) => Some(Update::Jpeg(rect, data)),
            VncEvent::Copy(dst, src) => Some(Update::Copy {
                dst,
                from: (src.x, src.y),
            }),
            VncEvent::SetResolution(screen) => {
                self.adopt_size((screen.width, screen.height));
                Some(Update::Resolution(screen))
            }
            VncEvent::DesktopLayout(layout) => {
                // A refused reply leaves the dimensions undefined, so only adopt a
                // size the server actually stands behind.
                if !layout.is_reply_to_us() || layout.status == ResizeStatus::Success {
                    self.adopt_size((layout.screen.width, layout.screen.height));
                }
                Some(Update::Layout(layout))
            }
            VncEvent::FramebufferUpdateEnd => Some(Update::FrameEnd),
            VncEvent::SetCursor(rect, pixels) => Some(Update::Cursor {
                size: (rect.width, rect.height),
                // The rectangle's x and y are the hotspot rather than a position,
                // which is a trap worth leaving behind the seam.
                hotspot: (rect.x, rect.y),
                bgra: pixels,
            }),
            VncEvent::Text(text) => Some(Update::Clipboard(text)),
            VncEvent::ClipboardCaps(caps) => {
                // The extension is live from here: the clipboard is UTF-8 in both
                // directions, and a remote selection arrives as an announcement rather
                // than as a copy of itself. Only worth telling the session if the caps
                // actually cover text going the other way -- a server that takes none
                // leaves us on the lossy path regardless.
                tracing::debug!("extended clipboard negotiated: {caps:?}");
                self.clipboard = Some(caps);
                // Our own caps, which the server is owed and which nothing above
                // decides: text is the only format a terminal can hold, and the
                // unsolicited size of zero says we would rather be told the clipboard
                // changed than handed a copy of every remote selection. This is the
                // first extended message we are allowed to send, and it has to go
                // before any notify or provide.
                self.outbox.push_back(X11Event::ClipboardCaps);
                Some(Update::ClipboardLossy(!self.clipboard_is_usable()))
            }
            VncEvent::ClipboardNotify { text } => {
                // Nothing has been transferred yet -- that is the point of a notify --
                // so ask for it. With the extension never advertised this cannot
                // arrive; the check is belt and braces around a server that sends one
                // anyway.
                if text && self.clipboard_wanted {
                    self.outbox.push_back(X11Event::ClipboardRequest);
                }
                None
            }
            VncEvent::ClipboardRequest => {
                // Something on the remote side pasted, so the text we announced is
                // wanted now.
                match self.announced.clone() {
                    Some(text) if self.clipboard_wanted => {
                        tracing::debug!("sending the announced clipboard, {} bytes", text.len());
                        self.outbox.push_back(X11Event::ClipboardProvide(text));
                    }
                    _ => tracing::debug!("server asked for a clipboard we never announced"),
                }
                None
            }
            VncEvent::Bell => Some(Update::Bell),
            VncEvent::LedState { num, caps, .. } => Some(Update::LockKeys { num, caps }),
            VncEvent::SetPixelFormat(pf) => {
                // Nothing above acts on this: the connector pinned the format.
                tracing::debug!("server pixel format: {pf:?}");
                None
            }
            VncEvent::EndOfContinuousUpdates => {
                // The first one of these is the server saying the extension exists.
                // Any later one means it stopped, and asking again is how it restarts.
                //
                // Ignored outright under `--no-push`, including a server that announces
                // the extension without being asked: what that flag buys is the pace, and
                // taking this up would hand it back.
                if !self.push_wanted {
                    return None;
                }
                self.pushing_for = None;
                self.enable_pushing();
                Some(Update::Pushing(true))
            }
            VncEvent::Fence { flags, payload } => {
                // A fence at all means the server understands them, which is what
                // makes a latency probe possible.
                let first = !std::mem::replace(&mut self.fence_seen, true);

                if flags & crate::rfb::fence::REQUEST != 0 {
                    // A fence with the request bit set has to come back with that bit
                    // cleared, along with any flag we do not understand. Ours arrive
                    // in order and are handled one at a time, which is what
                    // BlockBefore and BlockAfter ask for, so echoing is all there is
                    // to do.
                    let echo =
                        flags & (crate::rfb::fence::BLOCK_BEFORE | crate::rfb::fence::BLOCK_AFTER);
                    self.outbox.push_back(X11Event::Fence {
                        flags: echo,
                        payload,
                    });
                    // The session hears about the capability, not the fence.
                    return first.then_some(Update::LatencyAvailable);
                }

                if payload == RTT_PROBE_MARKER {
                    return Some(Update::LatencyProbe);
                }
                tracing::debug!("unsolicited fence response, flags {flags:#x}");
                first.then_some(Update::LatencyAvailable)
            }
            VncEvent::Error(err) => Some(Update::Error(err)),
        }
    }

    /// Note a new framebuffer size, re-arming continuous updates if they were on.
    fn adopt_size(&mut self, size: (u16, u16)) {
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return;
        }
        self.size = size;
        if self.pushing_for.is_some() {
            self.pushing_for = None;
            self.enable_pushing();
        }
    }

    /// Does the extension cover text in both directions?
    ///
    /// A server may answer the `SetEncodings` and still decline text, or decline to be
    /// given any, which leaves the legacy Latin-1 message as the only way across.
    fn clipboard_is_usable(&self) -> bool {
        self.clipboard
            .is_some_and(|caps| caps.takes_text() && caps.takes_provide())
    }

    /// Which message carries locally pasted text, and whether it goes now.
    ///
    /// Over the extension the text goes as UTF-8 and arrives whole. Without it the
    /// payload is Latin-1 and everything outside it has to be substituted, which is
    /// why a server that negotiated the extension is worth the extra round trip.
    fn paste(&mut self, text: String) -> X11Event {
        if let Some(caps) = self.clipboard.filter(|_| self.clipboard_is_usable()) {
            // The size the server's limit applies to is the text as it goes on the
            // wire: CRLF line endings, and the terminating null that the length counts.
            let wire_len = text.len() + text.matches('\n').count() + 1;
            if wire_len as u64 <= u64::from(caps.unsolicited_text()) || !caps.takes_notify() {
                // Either small enough to push unasked, or a server that offered no way
                // to announce it, which leaves pushing it the only thing left to try.
                return X11Event::ClipboardProvide(text);
            }
            // Announce it and keep it. The server asks when something over there
            // pastes, which is the point: a clipboard nobody reads costs one small
            // message instead of the whole text.
            self.announced = Some(text);
            return X11Event::ClipboardNotify;
        }

        // Legacy `ClientCutText` is Latin-1 only. Substitute rather than drop:
        // deleting characters silently shortens the text and moves everything after
        // them, where a question mark leaves the shape intact and is visibly a
        // substitution. noVNC does the same. The session has already warned about it,
        // having been told the clipboard is lossy.
        X11Event::CopyText(
            text.chars()
                .map(|c| if (c as u32) > 0xff { '?' } else { c })
                .collect(),
        )
    }

    /// Ask the server to push updates for the whole framebuffer.
    fn enable_pushing(&mut self) {
        if self.pushing_for == Some(self.size) {
            return;
        }
        let (width, height) = self.size;
        self.outbox.push_back(X11Event::EnableContinuousUpdates {
            enable: true,
            rect: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
        });
        self.pushing_for = Some(self.size);
        tracing::debug!("continuous updates enabled for {width}x{height}");
    }
}

impl VncBackend {
    /// Turn one of the agent's events into an update, if it is one.
    fn agent_update(&self, link: &AgentLink, event: super::agent::AgentEvent) -> Option<Update> {
        use super::agent::AgentEvent;
        use std::sync::atomic::Ordering;
        match event {
            AgentEvent::Frame(frame) => {
                let size = self.state.lock().unwrap().size;
                // A picture of another size is from before or after a resize this
                // session has not caught up with, and Screen Sharing's is on screen.
                if (frame.width, frame.height) != (u32::from(size.0), u32::from(size.1)) {
                    // An agent that has not noticed the display change is started
                    // again, and takes the display as it is now.
                    let since = *link
                        .mismatched_since
                        .lock()
                        .unwrap()
                        .get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() >= AGENT_RESTART_AFTER {
                        *link.mismatched_since.lock().unwrap() = None;
                        tracing::info!("restarting tuiview-agent for the new display size");
                        let mut stream = link.stream.lock().unwrap();
                        *stream = None;
                        match super::agent::AgentStream::start(
                            &link.host,
                            60,
                            8_000_000,
                            link.tx.clone(),
                        ) {
                            Ok(fresh) => {
                                let fps = link.fps.load(Ordering::Relaxed);
                                if fps != 60 {
                                    fresh.set_frame_rate(fps);
                                }
                                *stream = Some(fresh)
                            }
                            Err(err) => tracing::warn!("tuiview-agent did not restart: {err:#}"),
                        }
                    }
                    // Until the agent catches up, Screen Sharing has the picture.
                    if link.active.swap(false, Ordering::Relaxed) {
                        tracing::info!(
                            "tuiview-agent sends {}x{} for a {}x{} display; Screen Sharing \
                             shows it meanwhile",
                            frame.width,
                            frame.height,
                            size.0,
                            size.1
                        );
                    }
                    return None;
                }
                *link.mismatched_since.lock().unwrap() = None;
                if !link.active.swap(true, Ordering::Relaxed) {
                    tracing::info!("pictures now come from tuiview-agent");
                }
                link.pending.lock().unwrap().push_back(Update::FrameEnd);
                Some(Update::Bgra(
                    Rect {
                        x: 0,
                        y: 0,
                        width: size.0,
                        height: size.1,
                    },
                    frame.bgra,
                ))
            }
            AgentEvent::Format(w, h) => {
                tracing::info!("tuiview-agent is capturing {w}x{h}");
                None
            }
            AgentEvent::Clock { .. } => None,
            AgentEvent::Locked(locked) => {
                tracing::info!(
                    "the Mac's screen {}",
                    if locked {
                        "locked; Screen Sharing shows it"
                    } else {
                        "unlocked"
                    }
                );
                if locked {
                    link.active.store(false, Ordering::Relaxed);
                    // The lock screen, from Screen Sharing, at once.
                    self.state
                        .lock()
                        .unwrap()
                        .outbox
                        .push_back(X11Event::FullRefresh);
                }
                None
            }
            AgentEvent::Gone(why) => {
                tracing::warn!("tuiview-agent stopped ({why}); Screen Sharing carries on");
                link.active.store(false, Ordering::Relaxed);
                self.state
                    .lock()
                    .unwrap()
                    .outbox
                    .push_back(X11Event::FullRefresh);
                None
            }
        }
    }
}

impl super::Backend for VncBackend {
    async fn recv(&self) -> Result<Update> {
        loop {
            if let Some(link) = &self.agent
                && let Some(update) = link.pending.lock().unwrap().pop_front()
            {
                return Ok(update);
            }
            // Before reading, so that a cancellation costs at most a repeated flush.
            self.flush().await?;
            let Some(link) = &self.agent else {
                let event = self
                    .client
                    .recv_event()
                    .await
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                // No await between taking the event and returning it, or a keystroke
                // winning the race in `select!` would drop a frame.
                if let Some(update) = self.translate(event) {
                    return Ok(update);
                }
                continue;
            };
            tokio::select! {
                event = self.client.recv_event() => {
                    let event = event.map_err(|err| anyhow::anyhow!("{err}"))?;
                    if let Some(update) = self.translate(event) {
                        return Ok(update);
                    }
                }
                event = async { link.events.lock().await.recv().await } => {
                    match event {
                        Some(event) => {
                            if let Some(update) = self.agent_update(link, event) {
                                return Ok(update);
                            }
                        }
                        // The thread is gone and said why; nothing more will come.
                        None => std::future::pending::<()>().await,
                    }
                }
            }
        }
    }

    async fn send(&self, input: Input) -> Result<()> {
        // Keep our own replies ahead of the session's traffic.
        self.flush().await?;
        // The agent has the picture: Screen Sharing need only be asked now and then,
        // for the pointer's shape.
        if let Input::Refresh { .. } = input
            && let Some(link) = &self.agent
            && link.active.load(std::sync::atomic::Ordering::Relaxed)
        {
            let mut asked = link.asked_at.lock().unwrap();
            if asked.elapsed() < AGENT_SIDE_REFRESH {
                return Ok(());
            }
            *asked = std::time::Instant::now();
        }
        let event = match input {
            Input::Refresh { incremental: true } => X11Event::Refresh,
            Input::Refresh { incremental: false } => X11Event::FullRefresh,
            Input::Key(key) => X11Event::KeyEvent(key),
            Input::Pointer(pointer) => X11Event::PointerEvent(pointer),
            Input::Clipboard(text) => self.state.lock().unwrap().paste(text),
            // No block flags: the server can answer immediately, which is the point.
            Input::ProbeLatency => X11Event::Fence {
                flags: crate::rfb::fence::REQUEST,
                payload: RTT_PROBE_MARKER.to_vec(),
            },
            Input::Resize {
                width,
                height,
                screens,
            } => X11Event::SetDesktopSize {
                width,
                height,
                screens,
            },
        };
        self.client
            .input(event)
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    async fn resolution(&self) -> (u16, u16) {
        self.client.resolution().await
    }

    async fn name(&self) -> String {
        self.client.name().await
    }

    async fn close(&self) {
        self.client.close().await;
    }

    fn resize_settle(&self) -> Duration {
        if self.apple {
            APPLE_RESIZE_SETTLE
        } else {
            Duration::ZERO
        }
    }

    fn paste_modifier(&self) -> u32 {
        if self.apple {
            crate::term::keysym::sym::SUPER_L
        } else {
            crate::term::keysym::sym::CONTROL_L
        }
    }

    fn set_frame_rate(&self, fps: u32) {
        if let Some(link) = &self.agent {
            link.fps.store(fps, std::sync::atomic::Ordering::Relaxed);
            if let Some(stream) = link.stream.lock().unwrap().as_ref() {
                stream.set_frame_rate(fps);
            }
        }
    }

    fn resize_gap(&self) -> Duration {
        if self.apple {
            APPLE_RESIZE_GAP
        } else {
            Duration::ZERO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{Screen, ScreenLayout};

    /// Every test here drives the state machine, which is the whole of the
    /// translation and needs no socket behind it.
    /// A backend's state as a session without `--no-push` has it: willing to be pushed to,
    /// which is the default and what all but one of these tests are about.
    fn state() -> State {
        State {
            push_wanted: true,
            ..State::default()
        }
    }

    fn request(flags: u32, payload: &[u8]) -> VncEvent {
        VncEvent::Fence {
            flags,
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn a_server_fence_is_echoed_without_the_request_bit() {
        let mut state = state();
        let update = state.translate(request(
            crate::rfb::fence::REQUEST
                | crate::rfb::fence::BLOCK_BEFORE
                | crate::rfb::fence::SYNC_NEXT,
            b"server's own",
        ));
        // The session hears that latency can be measured, not about the fence.
        assert!(matches!(update, Some(Update::LatencyAvailable)));

        match state.outbox.pop_front().unwrap() {
            X11Event::Fence { flags, payload } => {
                // Request cleared, BlockBefore kept, SyncNext dropped: we do not
                // implement it and must not claim to.
                assert_eq!(flags, crate::rfb::fence::BLOCK_BEFORE);
                assert_eq!(payload, b"server's own");
            }
            other => panic!("expected a fence, got {other:?}"),
        }
    }

    #[test]
    fn only_the_first_fence_announces_the_capability() {
        let mut state = state();
        assert!(matches!(
            state.translate(request(crate::rfb::fence::REQUEST, b"")),
            Some(Update::LatencyAvailable)
        ));
        assert!(
            state
                .translate(request(crate::rfb::fence::REQUEST, b""))
                .is_none()
        );
        // Both were still echoed.
        assert_eq!(state.outbox.len(), 2);
    }

    #[test]
    fn our_own_probe_coming_back_is_a_measurement() {
        let mut state = state();
        // The server proves fences work first, the way a real one does.
        state.translate(request(crate::rfb::fence::REQUEST, b""));
        state.outbox.clear();

        let update = state.translate(request(0, RTT_PROBE_MARKER));
        assert!(matches!(update, Some(Update::LatencyProbe)));
        // A reply is answered with nothing.
        assert!(state.outbox.is_empty());
    }

    #[test]
    fn end_of_continuous_updates_asks_for_them_again() {
        let mut state = state();
        state.size = (800, 600);

        let update = state.translate(VncEvent::EndOfContinuousUpdates);
        assert!(matches!(update, Some(Update::Pushing(true))));
        match state.outbox.pop_front().unwrap() {
            X11Event::EnableContinuousUpdates { enable, rect } => {
                assert!(enable);
                assert_eq!((rect.width, rect.height), (800, 600));
            }
            other => panic!("expected an enable, got {other:?}"),
        }
    }

    #[test]
    fn a_resize_re_arms_continuous_updates_for_the_new_size() {
        // The bug this guards: the server remembers the rectangle it was told to
        // push, so without saying it again a desktop that grows gains a black band
        // down two sides.
        let mut state = state();
        state.size = (800, 600);
        state.translate(VncEvent::EndOfContinuousUpdates);
        state.outbox.clear();

        state.translate(VncEvent::SetResolution(Screen {
            width: 1600,
            height: 900,
        }));
        match state.outbox.pop_front().unwrap() {
            X11Event::EnableContinuousUpdates { rect, .. } => {
                assert_eq!((rect.width, rect.height), (1600, 900));
            }
            other => panic!("expected an enable, got {other:?}"),
        }
    }

    #[test]
    fn pushing_is_enabled_for_the_size_known_at_connect_time() {
        // The regression this guards: a server may answer SetEncodings before it
        // sends a single rectangle, so waiting for a resolution event to learn the
        // size means enabling continuous updates for a 0x0 rectangle -- which is a
        // black screen. The size comes from ServerInit instead.
        let mut state = State {
            size: (1024, 768),
            ..state()
        };
        state.translate(VncEvent::EndOfContinuousUpdates);
        match state.outbox.pop_front().unwrap() {
            X11Event::EnableContinuousUpdates { rect, .. } => {
                assert_eq!((rect.width, rect.height), (1024, 768));
            }
            other => panic!("expected an enable, got {other:?}"),
        }
    }

    #[test]
    fn no_push_ignores_a_server_that_announces_the_extension_anyway() {
        // The flag is about the pace, not the negotiation: a server that sends
        // `EndOfContinuousUpdates` without being asked -- and the encoding is never
        // offered under it -- must not end up pushing regardless.
        let mut state = State {
            size: (800, 600),
            push_wanted: false,
            ..state()
        };
        assert!(
            state.translate(VncEvent::EndOfContinuousUpdates).is_none(),
            "told the session frames were being pushed"
        );
        assert!(
            state.outbox.is_empty(),
            "asked the server to push anyway: {:?}",
            state.outbox
        );
    }

    #[test]
    fn a_resize_says_nothing_when_updates_were_never_being_pushed() {
        let mut state = state();
        state.translate(VncEvent::SetResolution(Screen {
            width: 1600,
            height: 900,
        }));
        assert!(state.outbox.is_empty());
    }

    #[test]
    fn a_refused_resize_does_not_move_the_remembered_size() {
        let mut state = state();
        state.size = (800, 600);
        state.translate(VncEvent::EndOfContinuousUpdates);
        state.outbox.clear();

        // The spec leaves the dimensions of a refusal undefined, so adopting them
        // would re-arm pushing for a rectangle that does not exist.
        state.translate(VncEvent::DesktopLayout(ScreenLayout {
            screen: (4096, 4096).into(),
            screens: vec![],
            reason: 1,
            status: ResizeStatus::Prohibited,
        }));
        assert_eq!(state.size, (800, 600));
        assert!(state.outbox.is_empty());
    }

    fn caps_taking(limit: u32) -> ClipboardCaps {
        ClipboardCaps::taking_text_up_to(limit)
    }

    #[test]
    fn negotiated_caps_take_the_clipboard_off_the_lossy_path() {
        let mut state = State {
            clipboard_wanted: true,
            ..State::default()
        };
        let update = state.translate(VncEvent::ClipboardCaps(ClipboardCaps::taking_text_up_to(
            1024,
        )));
        assert!(matches!(update, Some(Update::ClipboardLossy(false))));
    }

    #[test]
    fn our_caps_answer_the_servers_and_are_not_offered_before_them() {
        // The extension's handshake runs one way only: the pseudo-encoding in
        // `SetEncodings` is the offer, the server's caps are the acceptance, and ours
        // are the reply. Sending ours unasked cost the whole session against macOS
        // Screen Sharing, which reads the negative length of an extended
        // `ClientCutText` as a protocol error and hangs up mid-handshake.
        let mut state = State {
            clipboard_wanted: true,
            ..State::default()
        };
        assert!(
            state.outbox.is_empty(),
            "nothing extended may go out before the server's caps"
        );

        state.translate(VncEvent::ClipboardCaps(caps_taking(1024)));

        assert!(
            matches!(state.outbox.pop_front(), Some(X11Event::ClipboardCaps)),
            "the server's caps are owed a reply, and it comes first"
        );
    }

    #[test]
    fn a_paste_the_server_will_take_unasked_goes_straight_over() {
        let mut state = State {
            clipboard: Some(caps_taking(1024)),
            clipboard_wanted: true,
            ..State::default()
        };
        match state.paste("small".into()) {
            X11Event::ClipboardProvide(text) => assert_eq!(text, "small"),
            other => panic!("expected a provide, got {other:?}"),
        }
        // Nothing is being held for later: it has already gone.
        assert!(state.announced.is_none());
    }

    #[test]
    fn a_paste_over_the_servers_limit_is_announced_and_kept() {
        // The point of the extension: a clipboard nobody reads costs one small message
        // instead of the whole text.
        let mut state = State {
            clipboard: Some(caps_taking(8)),
            clipboard_wanted: true,
            ..State::default()
        };
        let long = "x".repeat(100);
        assert!(matches!(
            state.paste(long.clone()),
            X11Event::ClipboardNotify
        ));
        assert_eq!(state.announced.as_deref(), Some(long.as_str()));

        // And it goes over when the remote side pastes -- kept, not taken, because it
        // can be pasted more than once.
        assert!(state.translate(VncEvent::ClipboardRequest).is_none());
        match state.outbox.pop_front().unwrap() {
            X11Event::ClipboardProvide(text) => assert_eq!(text, long),
            other => panic!("expected a provide, got {other:?}"),
        }
        assert!(state.announced.is_some());
    }

    #[test]
    fn the_wire_length_counts_line_endings_and_the_terminating_null() {
        // Ten bytes on the wire: eight characters, one of which becomes CRLF and so
        // costs an extra byte, plus the null the length counts. A limit of ten takes it
        // and nine does not.
        let text = "abc\ndefg";
        assert_eq!(text.len() + text.matches('\n').count() + 1, 10);
        let paste = |limit| {
            State {
                clipboard: Some(caps_taking(limit)),
                clipboard_wanted: true,
                ..State::default()
            }
            .paste(text.into())
        };
        assert!(matches!(paste(10), X11Event::ClipboardProvide(_)));
        assert!(matches!(paste(9), X11Event::ClipboardNotify));
    }

    #[test]
    fn without_the_extension_a_paste_is_coerced_to_latin1() {
        // The session has already warned about this, having been told the clipboard is
        // lossy; coercing here is what stops UTF-8 bytes going out under a Latin-1
        // message.
        let mut state = state();
        match state.paste("piñata — ok".into()) {
            X11Event::CopyText(text) => {
                assert_eq!(text, "piñata ? ok");
                assert!(text.chars().all(|c| (c as u32) <= 0xff));
            }
            other => panic!("expected a legacy cut text, got {other:?}"),
        }
    }

    #[test]
    fn a_remote_selection_is_fetched_rather_than_waited_for() {
        let mut state = State {
            clipboard_wanted: true,
            ..State::default()
        };
        // A notify carries nothing, so the text has to be asked for.
        assert!(
            state
                .translate(VncEvent::ClipboardNotify { text: true })
                .is_none()
        );
        assert!(matches!(
            state.outbox.pop_front().unwrap(),
            X11Event::ClipboardRequest
        ));

        // An empty remote clipboard is not worth a round trip.
        state.translate(VncEvent::ClipboardNotify { text: false });
        assert!(state.outbox.is_empty());
    }

    #[test]
    fn no_clipboard_ignores_a_notify_the_server_sent_anyway() {
        let mut state = state();
        state.translate(VncEvent::ClipboardNotify { text: true });
        assert!(state.outbox.is_empty());
    }

    #[test]
    fn a_cursor_rectangle_becomes_a_size_and_a_hotspot() {
        let mut state = state();
        let update = state.translate(VncEvent::SetCursor(
            Rect {
                x: 3,
                y: 4,
                width: 16,
                height: 16,
            },
            vec![0; 16 * 16 * 4],
        ));
        match update {
            Some(Update::Cursor { size, hotspot, .. }) => {
                assert_eq!(size, (16, 16));
                assert_eq!(hotspot, (3, 4));
            }
            other => panic!("expected a cursor, got {other:?}"),
        }
    }
}
