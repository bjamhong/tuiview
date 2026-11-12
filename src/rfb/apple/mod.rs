//! macOS Screen Sharing: Apple's SRP logins and the encrypted session after them.
//!
//! A Mac announces itself with version `RFB 003.889` and offers only its own
//! security types. Of those this client speaks 33 (SRP inside an RSA envelope,
//! which hides the account name and lets the Mac's host key be pinned) and,
//! when 33 is missing, 36 (the same SRP in clear). Type 30, Apple's older
//! Diffie-Hellman login, protects only the password and leaves the session
//! that follows unencrypted, so it is not implemented.
//!
//! After an SRP login and the ordinary ServerInit the client sends a short
//! cleartext prelude, the Mac answers with a rekey that carries the session's
//! AES key, and from then on every message in both directions travels inside
//! the record layer in [`record`]:
//!
//! ```text
//! C->S ClientInit 0xC1            S->C ServerInit
//! C->S ViewerInfo, SetEncryption(1), SetMode(1), SetEncryption(2)
//! S->C FramebufferUpdate [rekey]  (cleartext; may arrive at any point above)
//! ---- record layer from here ----
//! C->S SetEncodings, FramebufferUpdateRequest, AutoFrameBufferUpdate,
//!      AutoPasteboard
//! S->C layout, keysyms, input source, device info, cursor, then updates
//! ```
//!
//! The protocol knowledge here is DeskVNC's (see the headers of `record.rs`,
//! `wire.rs` and `srp.rs`), which worked it out against real Macs and Apple's
//! own client. `start_session` and the session state below follow its
//! `apple/mod.rs` and run loop, reshaped for this client's reader and writer
//! tasks.

#[cfg(test)]
mod fake_mac;
pub mod record;
pub mod srp;
pub mod wire;

use std::time::{Duration, Instant};

#[cfg(test)]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use crate::rfb::VncError;
pub use record::{ContentKeys, RecordStream, RekeyHandle};

pub type Result<T> = std::result::Result<T, VncError>;

/// The version a Mac announces. It expects `RFB 003.008` back.
pub const APPLE_BANNER: &[u8; 12] = b"RFB 003.889\n";

/// Messages the server may send before the first rekey that we skip.
const MAX_PRELUDE_MESSAGES: usize = 64;

/// How long a full update request may hold back incremental ones.
pub const FULL_REQUEST_PATIENCE: Duration = Duration::from_secs(4);

/// How long a full request may go without a single pixel before the Mac is taken to have
/// lost its screen capture for this session. A Mac mini on macOS 15.6, asked for a new
/// display 7 ms after finishing the last one, went on sending pointer shapes and
/// accepting requests with "screenptr not set" in its log, and never sent a picture again
/// until the viewer reconnected.
pub const CAPTURE_STALL: Duration = Duration::from_secs(10);

/// The largest size, in pixels, every virtual display request says the display may
/// grow to. macOS fixes a virtual display's maximum when it makes it (Open Screen
/// Sharing: the agent passes it on as `maximumSizeInPixels`) and ignores later
/// requests beyond it: a Mac mini on macOS 15.6 made a 640x368 display and then answered nothing to
/// 800x944, nor to 1920x1080 to put it back. 5K leaves room for any pane and for
/// zooming out.
pub const MAX_DISPLAY: (u32, u32) = (5120, 2880);

/// Smallest virtual display asked for. A pane being dragged passes through sizes no
/// one wants a desktop at.
pub const MIN_DISPLAY: (u16, u16) = (320, 240);

/// The size a Mac will make a virtual display of: it rounds each side down to a
/// multiple of 8 (asked for 540x1044, macOS 15.6 made 536x1040).
pub fn display_size(want: (u16, u16)) -> (u16, u16) {
    let snap = |v: u16, min: u16| (v.max(min) / 8) * 8;
    (snap(want.0, MIN_DISPLAY.0), snap(want.1, MIN_DISPLAY.1))
}

/// The share of the screen an update has to cover to count as the answer to a
/// full request. DeskVNC's figure.
pub const FULL_ANSWER_COVERAGE: f64 = 0.9;

pub(crate) fn map_eof(e: std::io::Error) -> VncError {
    VncError::IoError(e)
}

pub(crate) async fn read_exact_vec<R: AsyncRead + Unpin>(r: &mut R, n: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await.map_err(map_eof)?;
    Ok(buf)
}

pub(crate) async fn read_u32<R: AsyncRead + Unpin>(r: &mut R) -> Result<u32> {
    r.read_u32().await.map_err(map_eof)
}

/// Read exactly `n` bytes, refusing a length above `max` before allocating.
pub(crate) async fn read_bytes_max<R: AsyncRead + Unpin>(
    r: &mut R,
    n: usize,
    max: usize,
    what: &str,
) -> Result<Vec<u8>> {
    if n > max {
        return Err(VncError::Protocol(format!(
            "{what} of {n} bytes is larger than the {max} allowed"
        )));
    }
    read_exact_vec(r, n).await
}

pub(crate) async fn write_all<W: AsyncWrite + Unpin>(w: &mut W, bytes: &[u8]) -> Result<()> {
    w.write_all(bytes).await.map_err(map_eof)?;
    w.flush().await.map_err(map_eof)
}

/// `AA:BB:...` over SHA-256 of the key's DER, the form people compare by eye.
pub fn format_fingerprint(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Strip separators and uppercase, so a pin written either way compares.
pub fn normalize_fingerprint(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// SHA-256 of arbitrary bytes, formatted as a fingerprint.
#[cfg(test)]
pub fn fingerprint_of(bytes: &[u8]) -> String {
    format_fingerprint(&Sha256::digest(bytes))
}

/// Send the cleartext prelude and wait for the first rekey, then start the
/// record layer. Call it right after ServerInit has been read.
pub async fn start_session<S>(
    mut stream: S,
    wrap_key: &[u8; 16],
) -> Result<(RecordStream<S>, RekeyHandle)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut out = Vec::with_capacity(96);
    // Without ViewerInfo the Mac never says its clipboard changed; with a
    // shorter one it stalls. DeskVNC's notes.
    out.extend_from_slice(&wire::viewer_info());
    out.extend_from_slice(&wire::set_encryption_start());
    out.extend_from_slice(&wire::set_mode(true));
    out.extend_from_slice(&wire::set_encryption_finish());
    write_all(&mut stream, &out).await?;

    let keys = read_first_rekey(&mut stream, wrap_key).await?;
    tracing::info!(generation = keys.generation, "Apple record layer starting");
    Ok(RecordStream::new(stream, &keys))
}

/// Read cleartext server messages until the rekey rectangle arrives.
///
/// The server sends it as soon as it has SetEncryption(1). A heartbeat may
/// come first and is skipped; anything else before the rekey cannot be
/// framed without knowing the session's encodings, so it is an error.
async fn read_first_rekey<S: AsyncRead + Unpin>(
    stream: &mut S,
    wrap_key: &[u8; 16],
) -> Result<ContentKeys> {
    for _ in 0..MAX_PRELUDE_MESSAGES {
        let ty = stream.read_u8().await.map_err(map_eof)?;
        match ty {
            0 => {
                let _pad = stream.read_u8().await.map_err(map_eof)?;
                let count = stream.read_u16().await.map_err(map_eof)?;
                let mut header = [0u8; 12];
                stream.read_exact(&mut header).await.map_err(map_eof)?;
                let enc = i32::from_be_bytes(header[8..12].try_into().expect("four"));
                if enc != wire::encoding::REKEY {
                    return Err(VncError::Protocol(format!(
                        "the Mac sent encoding {enc} before the session key"
                    )));
                }
                if count != 1 {
                    tracing::warn!(count, "rekey update carries more than one rectangle");
                }
                let payload =
                    read_bytes_max(stream, record::REKEY_LEN, record::REKEY_LEN, "rekey").await?;
                return record::unwrap_rekey(wrap_key, &payload);
            }
            wire::server_msg::MISC_STATUS => {
                let cmd = wire::read_misc_status(stream).await?;
                tracing::debug!(cmd, "MiscStatus before the session key");
            }
            other => {
                return Err(VncError::Protocol(format!(
                    "the Mac sent message type {other} before the session key"
                )));
            }
        }
    }
    Err(VncError::Protocol(
        "the Mac never sent the session key".into(),
    ))
}

/// The encodings an Apple session asks for: only what this client can decode,
/// zlib first as the native viewer does, and Apple's metadata. Sent once: a
/// Mac sent a different SetEncodings mid session goes silent (DeskVNC).
pub fn session_encodings(local_cursor: bool) -> Vec<i32> {
    let mut v = vec![
        crate::rfb::VncEncoding::Zlib as i32,
        crate::rfb::VncEncoding::Zrle as i32,
        crate::rfb::VncEncoding::CopyRect as i32,
        crate::rfb::VncEncoding::Raw as i32,
        crate::rfb::VncEncoding::LastRectPseudo as i32,
        crate::rfb::VncEncoding::DesktopSizePseudo as i32,
    ];
    if local_cursor {
        v.push(crate::rfb::VncEncoding::CursorPseudo as i32);
    }
    v.extend_from_slice(&wire::encoding::ADVERTISED);
    if !local_cursor {
        // Apple's own cursor rectangle is advertised in ADVERTISED; leaving it
        // in under view-only would stop the Mac drawing its pointer into the
        // picture, which is the only way to see where the real one is.
        v.retain(|e| *e != wire::encoding::CURSOR);
    }
    v
}

/// What the reader and writer share about an Apple session.
///
/// A Mac keeps one update request, the last one it was sent, rather than the
/// union of all of them: an incremental request sent behind a full one
/// cancels the full picture. So incremental requests are held back while a
/// full one waits for its picture, for at most [`FULL_REQUEST_PATIENCE`].
#[derive(Debug)]
pub struct AppleState {
    /// A full (non-incremental) request is out and its picture has not come.
    pub full_pending: bool,
    pub full_at: Option<Instant>,
    /// Whether the full picture has been asked for again after the Mac
    /// announced its desktop.
    pub rearmed_after_announce: bool,
    /// The logical size pointer positions are given in, when the Mac's layout
    /// says it differs from the framebuffer (a HiDPI display).
    pub logical: Option<(u16, u16)>,
    /// The framebuffer size, kept here for the pointer mapping.
    pub framebuffer: (u16, u16),
    /// A virtual display of this size was asked for and has not arrived.
    pub requested: Option<(u16, u16)>,
    /// This session has asked for a virtual display at all.
    pub resized: bool,
    /// The size to leave the Mac's display at when the session closes.
    pub home: (u16, u16),
    /// The pixels the updates since the last full request have covered, as one
    /// bounding box: a Mac may answer a full request over several updates.
    pub full_damage: Option<crate::remote::Rect>,
    /// When the oldest full request that no pixel has answered went out. Unlike
    /// `full_pending`, an update of nothing but a pointer shape does not clear it.
    pub unanswered_since: Option<Instant>,
    /// The stall has been reported, so it is not reported again.
    pub stall_reported: bool,
}

impl AppleState {
    pub fn new(framebuffer: (u16, u16)) -> Self {
        Self {
            // The opening sends one.
            full_pending: true,
            full_at: Some(Instant::now()),
            rearmed_after_announce: false,
            logical: None,
            framebuffer,
            requested: None,
            resized: false,
            home: framebuffer,
            full_damage: None,
            unanswered_since: Some(Instant::now()),
            stall_reported: false,
        }
    }

    pub fn full_sent(&mut self) {
        self.full_pending = true;
        self.full_at = Some(Instant::now());
        self.full_damage = None;
        self.unanswered_since.get_or_insert_with(Instant::now);
    }

    /// The Mac has had a full request for [`CAPTURE_STALL`] and sent no pixels at all,
    /// reported once: the session is better reconnected than left on a frozen picture.
    pub fn take_stall(&mut self) -> bool {
        let stalled = self
            .unanswered_since
            .is_some_and(|at| at.elapsed() >= CAPTURE_STALL);
        stalled && !std::mem::replace(&mut self.stall_reported, true)
    }

    /// Whether an incremental request may go out now.
    pub fn incremental_allowed(&self) -> bool {
        !self.full_pending || self.full_overdue()
    }

    pub fn full_overdue(&self) -> bool {
        self.full_at
            .is_some_and(|at| at.elapsed() >= FULL_REQUEST_PATIENCE)
    }

    /// An update finished. `damage` is the bounding box of its pixel
    /// rectangles, if it had any.
    pub fn update_finished(&mut self, damage: Option<crate::remote::Rect>) {
        if damage.is_some() {
            self.unanswered_since = None;
        }
        if !self.full_pending {
            return;
        }
        if let Some(d) = damage {
            self.full_damage = Some(match self.full_damage {
                None => d,
                Some(a) => {
                    let x0 = a.x.min(d.x);
                    let y0 = a.y.min(d.y);
                    let x1 = (a.x as u32 + a.width as u32).max(d.x as u32 + d.width as u32);
                    let y1 = (a.y as u32 + a.height as u32).max(d.y as u32 + d.height as u32);
                    crate::remote::Rect {
                        x: x0,
                        y: y0,
                        width: (x1 - x0 as u32).min(u16::MAX as u32) as u16,
                        height: (y1 - y0 as u32).min(u16::MAX as u32) as u16,
                    }
                }
            });
        }
        let screen = self.framebuffer.0 as f64 * self.framebuffer.1 as f64;
        let covered = self
            .full_damage
            .map_or(0.0, |d| d.width as f64 * d.height as f64);
        if (screen > 0.0 && covered >= screen * FULL_ANSWER_COVERAGE) || self.full_overdue() {
            self.full_pending = false;
            self.full_at = None;
            self.full_damage = None;
        }
    }

    /// Map a framebuffer position to the logical one the Mac expects.
    pub fn map_pointer(&self, x: u16, y: u16) -> (u16, u16) {
        let fb = self.framebuffer;
        match self.logical {
            Some((lw, lh)) if fb.0 > 0 && fb.1 > 0 && (lw, lh) != fb => (
                ((x as u32 * lw as u32) / fb.0 as u32).min(lw.saturating_sub(1) as u32) as u16,
                ((y as u32 * lh as u32) / fb.1 as u32).min(lh.saturating_sub(1) as u32) as u16,
            ),
            _ => (x, y),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn pointer_maps_to_the_logical_size() {
        let mut a = AppleState::new((3840, 2160));
        assert_eq!(a.map_pointer(100, 50), (100, 50));
        a.logical = Some((1920, 1080));
        assert_eq!(a.map_pointer(3838, 2158), (1919, 1079));
        assert_eq!(a.map_pointer(0, 0), (0, 0));
    }

    #[test]
    fn a_full_request_holds_incremental_ones_until_its_picture() {
        let mut a = AppleState::new((100, 100));
        assert!(!a.incremental_allowed());
        // Metadata only: still waiting.
        a.update_finished(None);
        assert!(!a.incremental_allowed());
        // A small damage rectangle is the answer to something else.
        a.update_finished(Some(crate::remote::Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        }));
        assert!(!a.incremental_allowed());
        // The whole screen is the answer.
        a.update_finished(Some(crate::remote::Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        }));
        assert!(a.incremental_allowed());
    }

    #[test]
    fn a_full_answer_may_come_over_several_updates() {
        let mut a = AppleState::new((100, 100));
        a.update_finished(Some(crate::remote::Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 50,
        }));
        assert!(!a.incremental_allowed());
        a.update_finished(Some(crate::remote::Rect {
            x: 0,
            y: 50,
            width: 100,
            height: 50,
        }));
        assert!(a.incremental_allowed());
    }

    #[test]
    fn display_sizes_round_down_to_eights_with_a_floor() {
        assert_eq!(display_size((540, 1044)), (536, 1040));
        assert_eq!(display_size((900, 500)), (896, 496));
        assert_eq!(display_size((40, 30)), (320, 240));
    }

    #[test]
    fn an_unanswered_full_request_stops_holding_back_after_a_while() {
        let mut a = AppleState::new((100, 100));
        a.full_at = Some(Instant::now() - FULL_REQUEST_PATIENCE);
        assert!(a.incremental_allowed());
    }

    #[test]
    fn a_full_request_answered_by_nothing_but_pointers_is_a_stall() {
        let mut a = AppleState::new((100, 100));
        a.full_sent();
        assert!(!a.take_stall());

        // Pointer shapes come and go, the patience runs out, and still no pixel.
        a.unanswered_since = Some(Instant::now() - CAPTURE_STALL);
        a.full_at = Some(Instant::now() - FULL_REQUEST_PATIENCE);
        a.update_finished(None);
        assert!(!a.full_pending);
        assert!(a.take_stall());
        assert!(!a.take_stall(), "reported once");

        // Any picture at all answers it.
        let mut b = AppleState::new((100, 100));
        b.unanswered_since = Some(Instant::now() - CAPTURE_STALL);
        b.update_finished(Some(crate::remote::Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }));
        assert!(!b.take_stall());
    }

    #[test]
    fn view_only_sessions_leave_the_cursor_to_the_mac() {
        assert!(session_encodings(true).contains(&wire::encoding::CURSOR));
        assert!(!session_encodings(false).contains(&wire::encoding::CURSOR));
        assert!(
            !session_encodings(false).contains(&(crate::rfb::VncEncoding::CursorPseudo as i32))
        );
        // Rekeys must always be accepted.
        assert!(session_encodings(false).contains(&wire::encoding::REKEY));
    }

    #[tokio::test]
    async fn prelude_skips_a_heartbeat_and_takes_the_rekey() {
        let (client, mut server) = tokio::io::duplex(4096);
        let wrap = [9u8; 16];
        let keys = ContentKeys {
            generation: 1,
            key: [3; 16],
            iv: [4; 16],
        };
        let wrapped = record::wrap_rekey(&wrap, &keys);
        let task = tokio::spawn(async move {
            let mut got = vec![0u8; wire::viewer_info().len() + 12 + 4 + 8];
            server.read_exact(&mut got).await.unwrap();
            server
                .write_all(&[0x14, 0, 0, 4, 0, 1, 0, 12])
                .await
                .unwrap();
            let mut fbu = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
            fbu.extend_from_slice(&wire::encoding::REKEY.to_be_bytes());
            fbu.extend_from_slice(&wrapped);
            server.write_all(&fbu).await.unwrap();
            (got, server)
        });
        let (_stream, handle) = start_session(client, &wrap).await.unwrap();
        assert_eq!(handle.generation(), 1);
        let (sent, _server) = task.await.unwrap();
        let vi = wire::viewer_info();
        assert_eq!(&sent[..vi.len()], &vi[..]);
        let rest = &sent[vi.len()..];
        assert_eq!(&rest[..12], &wire::set_encryption_start());
        assert_eq!(&rest[12..16], &wire::set_mode(true));
        assert_eq!(&rest[16..], &wire::set_encryption_finish());
    }

    #[tokio::test]
    async fn prelude_refuses_a_picture_before_the_key() {
        let (client, mut server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut fbu = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 10, 0, 10];
            fbu.extend_from_slice(&0i32.to_be_bytes());
            server.write_all(&fbu).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        });
        assert!(matches!(
            start_session(client, &[0; 16]).await,
            Err(VncError::Protocol(_))
        ));
    }
}
