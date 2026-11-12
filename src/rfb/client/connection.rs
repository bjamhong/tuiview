//! The connected client: one task decoding the server's stream, one writing ours.
//!
//! Rewritten from upstream, which bridged the socket into the decoder through a
//! 4096-deep channel of `Vec<u8>` chunks so the same code could run on wasm.
//! Every byte was copied twice on the way in, which on multi-megabyte frames is
//! the difference between comfortable and not. Here the reader decodes straight
//! from a buffered read half.

use std::future::Future;
use std::sync::Arc;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinHandle;
use tracing::*;

use super::clipboard;
use super::messages::{ClientMsg, ServerMsg};
use crate::remote::{Rect, ResizeStatus, ScreenInfo, ScreenLayout};
use crate::rfb::apple::{self, AppleState, RekeyHandle, wire as apple_wire};
use crate::rfb::{PixelFormat, VncEncoding, VncError, VncEvent, X11Event, codec};

const CHANNEL_SIZE: usize = 4096;

/// Read buffer for the decode side, large enough that a rectangle's worth of
/// pixels rarely needs more than a couple of syscalls.
const READ_BUFFER: usize = 256 * 1024;

/// A desktop name longer than this is not a desktop name.
const MAX_NAME: usize = 4096;

struct ImageRect {
    rect: Rect,
    encoding: VncEncoding,
}

impl ImageRect {
    async fn read<S>(reader: &mut S) -> Result<Self, VncError>
    where
        S: AsyncRead + Unpin,
    {
        let mut buf = [0_u8; 12];
        reader.read_exact(&mut buf).await?;
        let encoding_id = u32::from_be_bytes(buf[8..12].try_into().unwrap());
        // An encoding we never asked for cannot be skipped: without knowing its
        // length there is no way back to a rectangle boundary. Upstream turned
        // unknown ids into `Raw` and then read a rectangle's worth of pixels out
        // of a stream holding something else entirely.
        let encoding = VncEncoding::try_from(encoding_id).map_err(|unknown| {
            VncError::General(format!(
                "server used encoding {} which was never requested",
                unknown.0
            ))
        })?;
        Ok(Self {
            rect: Rect {
                x: u16::from_be_bytes(buf[0..2].try_into().unwrap()),
                y: u16::from_be_bytes(buf[2..4].try_into().unwrap()),
                width: u16::from_be_bytes(buf[4..6].try_into().unwrap()),
                height: u16::from_be_bytes(buf[6..8].try_into().unwrap()),
            },
            encoding,
        })
    }
}

/// The framebuffer size implied by an event, or the current one if it says nothing.
///
/// A refused resize request is the case that matters: the spec leaves the
/// dimensions of such a reply undefined, so adopting them would poison every
/// later refresh request.
fn adopt_size(current: (u16, u16), event: &VncEvent) -> (u16, u16) {
    match event {
        VncEvent::SetResolution(screen) => (screen.width, screen.height),
        VncEvent::DesktopLayout(layout)
            if !layout.is_reply_to_us() || layout.status == ResizeStatus::Success =>
        {
            (layout.screen.width, layout.screen.height)
        }
        _ => current,
    }
}

struct VncInner {
    name: String,
    /// Current framebuffer size.
    ///
    /// Upstream took this from `ServerInit` and never touched it again, so every
    /// refresh after a resize asked for the wrong rectangle. It is kept in step
    /// here as resolution events pass through to the caller.
    screen: (u16, u16),
    input_ch: Sender<ClientMsg>,
    output_ch: Receiver<VncEvent>,
    tasks: Vec<JoinHandle<()>>,
    closed: bool,
    /// Set for a macOS Screen Sharing session, whose requests and messages
    /// follow Apple's rules rather than RFC 6143's.
    apple: Option<Arc<std::sync::Mutex<AppleState>>>,
    /// Events the writer side has to report itself: the answer to a resize that
    /// needs no message, in an Apple session.
    events: Option<Sender<VncEvent>>,
}

/// An Apple session's key from the login, and the display size to leave the Mac at.
pub(super) type AppleSetup = ([u8; 16], Option<(u16, u16)>);

/// What the read loop needs for an Apple session: the handle that applies a
/// rekey arriving inside the record layer, the state shared with the writer,
/// a way to send the messages the Mac's announcements call for, and its
/// cursor cache.
pub(super) struct AppleReader {
    rekey: RekeyHandle,
    state: Arc<std::sync::Mutex<AppleState>>,
    tx: Sender<ClientMsg>,
    cursors: apple_wire::CursorCache,
    clipboard: bool,
}

fn lock_state(state: &std::sync::Mutex<AppleState>) -> std::sync::MutexGuard<'_, AppleState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl VncInner {
    async fn new<S>(
        mut stream: S,
        shared: bool,
        mut pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        quality: Option<u8>,
        compression: Option<u8>,
        apple_key: Option<AppleSetup>,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        if let Some((key, home)) = apple_key {
            return Self::new_apple(stream, shared, pixel_format, &encodings, key, home).await;
        }
        let (output_tx, output_rx) = channel(CHANNEL_SIZE);
        let (input_tx, input_rx) = channel(CHANNEL_SIZE);

        trace!("client init msg");
        send_client_init(&mut stream, shared).await?;

        trace!("server init msg");
        let adopted_server_format = pixel_format.is_none();
        let (name, (width, height)) =
            read_server_init(&mut stream, &mut pixel_format, &|e| async {
                output_tx.send(e).await?;
                Ok(())
            })
            .await?;

        trace!("client encodings: {:?}", encodings);
        send_client_encoding(&mut stream, encodings, quality, compression).await?;

        // Nothing extended goes out here. A server that understands the extension
        // answers the `SetEncodings` above with a `caps` message, and ours is the reply
        // to that -- see [`X11Event::ClipboardCaps`]. Sending it unasked costs a server
        // that does not understand the extension the whole session: the length of an
        // extended `ClientCutText` is negative, and macOS's Screen Sharing reads that as
        // a protocol error and hangs up.

        // Start with a non-incremental request. Besides fetching the first frame,
        // this is the only way to learn the screen layout: a server supporting
        // ExtendedDesktopSize must answer a non-incremental request with a layout
        // rectangle, and its absence is how we discover it does not.
        input_tx
            .send(ClientMsg::FramebufferUpdateRequest(
                Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
                0,
            ))
            .await?;

        let pf = pixel_format.expect("read_server_init always leaves a pixel format");
        if adopted_server_format {
            debug!("using the server's pixel format: {pf:?}");
        }

        let (read_half, write_half) = tokio::io::split(stream);

        let reader = tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(READ_BUFFER, read_half);
            let output_func = |e| {
                let tx = output_tx.clone();
                async move {
                    tx.send(e).await?;
                    Ok(())
                }
            };
            if let Err(err) = read_loop_with(&mut reader, &pf, &output_func, None).await {
                match &err {
                    // The peer going away is how a session normally ends.
                    VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
                        trace!("server closed the connection");
                    }
                    _ => error!("error while decoding: {err:?}"),
                }
                let _ = output_func(VncEvent::Error(err.to_string())).await;
            }
            trace!("decode task stops");
        });

        let writer = tokio::spawn(async move {
            write_loop(write_half, input_rx).await;
            trace!("write task stops");
        });

        info!("VNC client {name} starts");
        Ok(Self {
            name,
            screen: (width, height),
            input_ch: input_tx,
            output_ch: output_rx,
            tasks: vec![reader, writer],
            closed: false,
            apple: None,
            events: None,
        })
    }

    /// The same for macOS Screen Sharing after an SRP login: Apple's
    /// ClientInit, ServerInit, the cleartext prelude and first rekey, then
    /// everything else inside the record layer.
    async fn new_apple<S>(
        mut stream: S,
        shared: bool,
        wanted_format: Option<PixelFormat>,
        encodings: &[VncEncoding],
        wrap_key: [u8; 16],
        home_size: Option<(u16, u16)>,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (output_tx, output_rx) = channel(CHANNEL_SIZE);
        let (input_tx, input_rx) = channel(CHANNEL_SIZE);

        // The native viewer's ClientInit carries two Apple bits beside the
        // shared flag.
        let init = if shared {
            apple_wire::CLIENT_INIT_SHARED
        } else {
            apple_wire::CLIENT_INIT_EXCLUSIVE
        };
        stream.write_all(&[init]).await?;
        let (raw_name, (width, height), native) = read_server_init_raw(&mut stream).await?;
        let (extension, name) = apple_wire::split_server_name(&raw_name);
        match &extension {
            Some(ext) => info!(
                flags = format_args!("{:#x}", ext.flags),
                max_virtual_displays = ext.max_virtual_displays(),
                accepts_display_configuration = ext.accepts(0x1d),
                accepts_display_select = ext.accepts(0x0d),
                accepts = format_args!("{:02x?}", ext.accepts),
                "what the Mac offers"
            ),
            None => info!("the Mac sent no ServerInit extension"),
        }
        output_tx
            .send(VncEvent::SetResolution((width, height).into()))
            .await?;
        // A Mac resizes by making a virtual display of the size asked for
        // (SetDisplayConfiguration); macOS 15.6 replaces its main display with it for
        // as long as a viewer is connected. Saying so the way ExtendedDesktopSize
        // would is what lets the session ask for its own size.
        output_tx
            .send(VncEvent::DesktopLayout(apple_layout((width, height), 0)))
            .await?;

        let (mut records, rekey) = apple::start_session(stream, &wrap_key).await?;

        // The Mac's own format is used when it is the one asked for, which a
        // Mac's 32-bit true colour is; the native viewer sends no
        // SetPixelFormat. Anything else is asked for after SetEncodings.
        let pf = wanted_format.unwrap_or(native);
        let local_cursor = encodings.contains(&VncEncoding::CursorPseudo);
        let clipboard = encodings.contains(&VncEncoding::ExtendedClipboardPseudo);
        let full = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // Each message is its own write, because inside the record layer each
        // write is one record and a record carries one message.
        ClientMsg::SetEncodingsRaw(apple::session_encodings(local_cursor))
            .write(&mut records)
            .await?;
        if <PixelFormat as Into<Vec<u8>>>::into(pf) != <PixelFormat as Into<Vec<u8>>>::into(native)
        {
            debug!("asking the Mac for {pf:?} instead of its own {native:?}");
            ClientMsg::SetPixelFormat(pf).write(&mut records).await?;
        } else {
            debug!("using the Mac's own pixel format: {native:?}");
        }
        ClientMsg::FramebufferUpdateRequest(full, 0)
            .write(&mut records)
            .await?;
        ClientMsg::Raw(apple_wire::auto_framebuffer_update(full).to_vec())
            .write(&mut records)
            .await?;
        if clipboard {
            ClientMsg::Raw(apple_wire::auto_pasteboard(true).to_vec())
                .write(&mut records)
                .await?;
        }
        records.flush().await?;

        let mut apple_state = AppleState::new((width, height));
        apple_state.home = home_size
            .map(apple::display_size)
            .unwrap_or((width, height));
        // Only a session that resized the Mac puts it back: another viewer may be using
        // the display at the size it has, and a session that only looked at it (fit
        // scaling, say) has no business changing it under them.
        let state = Arc::new(std::sync::Mutex::new(apple_state));
        let mut apple_reader = AppleReader {
            rekey,
            state: state.clone(),
            tx: input_tx.clone(),
            cursors: apple_wire::CursorCache::default(),
            clipboard,
        };

        let events = output_tx.clone();
        let (read_half, write_half) = tokio::io::split(records);
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(READ_BUFFER, read_half);
            let output_func = |e| {
                let tx = output_tx.clone();
                async move {
                    tx.send(e).await?;
                    Ok(())
                }
            };
            if let Err(err) =
                read_loop_with(&mut reader, &pf, &output_func, Some(&mut apple_reader)).await
            {
                match &err {
                    VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
                        trace!("the Mac closed the connection");
                    }
                    _ => error!("error while decoding: {err:?}"),
                }
                let _ = output_func(VncEvent::Error(err.to_string())).await;
            }
            trace!("decode task stops");
        });
        let writer = tokio::spawn(async move {
            write_loop(write_half, input_rx).await;
            trace!("write task stops");
        });

        info!("macOS Screen Sharing session with {name} starts");
        Ok(Self {
            name,
            screen: (width, height),
            input_ch: input_tx,
            output_ch: output_rx,
            tasks: vec![reader, writer],
            closed: false,
            apple: Some(state),
            events: Some(events),
        })
    }

    /// Rewrite or drop a message for an Apple session. `None` drops it.
    fn apple_message(
        &self,
        state: &std::sync::Mutex<AppleState>,
        event: X11Event,
    ) -> Option<ClientMsg> {
        match event {
            X11Event::Refresh => {
                let mut state = lock_state(state);
                // Asked again and again for a picture that never comes: its screen
                // capture for this session is gone, and only a new session brings it
                // back. Ending this one lets the session reconnect.
                if state.take_stall() {
                    tracing::warn!(
                        "the Mac has sent no picture for {:?} after a full request",
                        apple::CAPTURE_STALL
                    );
                    if let Some(events) = &self.events {
                        let _ = events
                            .try_send(VncEvent::Error("the Mac stopped sending its screen".into()));
                    }
                }
                // An incremental request behind a full one cancels it.
                state
                    .incremental_allowed()
                    .then(|| ClientMsg::FramebufferUpdateRequest(self.full_rect(), 1))
            }
            X11Event::FullRefresh => {
                lock_state(state).full_sent();
                Some(ClientMsg::FramebufferUpdateRequest(self.full_rect(), 0))
            }
            X11Event::KeyEvent(key) => Some(ClientMsg::KeyEvent(key.keysym, key.down)),
            X11Event::PointerEvent(mouse) => {
                let (x, y) = lock_state(state).map_pointer(mouse.x, mouse.y);
                Some(ClientMsg::PointerEvent(x, y, mouse.buttons))
            }
            // The Mac takes text in its own pasteboard format, which reaches
            // every text flavour; a ClientCutText reaches only the classic one.
            X11Event::CopyText(text) | X11Event::ClipboardProvide(text) => {
                Some(ClientMsg::Raw(apple_wire::clipboard_send_text(&text)))
            }
            // None of these are part of an Apple session: the clipboard has
            // its own messages, a Mac does not resize to a client, and neither
            // fences nor continuous updates were offered.
            // A size of our own becomes a virtual display of that size. The Mac
            // answers with a DesktopSize, which the reader turns into the reply.
            X11Event::SetDesktopSize { width, height, .. } => {
                // Ask for what the Mac will make, so its answer is the size asked for.
                let size = apple::display_size((width, height));
                let mut state = lock_state(state);
                if size == state.framebuffer {
                    // Nothing would change, and the Mac would say nothing. Answer here.
                    drop(state);
                    if let Some(events) = &self.events {
                        let _ = events.try_send(VncEvent::DesktopLayout(apple_layout(size, 1)));
                    }
                    return None;
                }
                state.requested = Some(size);
                state.resized = true;
                Some(ClientMsg::Raw(apple_wire::set_display_configuration(
                    size.0,
                    size.1,
                    1,
                    apple::MAX_DISPLAY,
                    false,
                )))
            }
            // The clipboard has its own messages, and neither fences nor
            // continuous updates were offered.
            X11Event::ClipboardCaps
            | X11Event::ClipboardRequest
            | X11Event::ClipboardNotify
            | X11Event::EnableContinuousUpdates { .. }
            | X11Event::Fence { .. } => None,
        }
    }

    async fn input(&mut self, event: X11Event) -> Result<(), VncError> {
        if self.closed {
            return Err(VncError::ClientNotRunning);
        }
        if let Some(state) = self.apple.clone() {
            if let Some(msg) = self.apple_message(&state, event) {
                self.input_ch.send(msg).await?;
            }
            return Ok(());
        }
        let msg = match event {
            X11Event::Refresh => ClientMsg::FramebufferUpdateRequest(self.full_rect(), 1),
            X11Event::FullRefresh => ClientMsg::FramebufferUpdateRequest(self.full_rect(), 0),
            X11Event::KeyEvent(key) => ClientMsg::KeyEvent(key.keysym, key.down),
            X11Event::PointerEvent(mouse) => {
                ClientMsg::PointerEvent(mouse.x, mouse.y, mouse.buttons)
            }
            X11Event::CopyText(text) => ClientMsg::ClientCutText(text),
            X11Event::ClipboardCaps => ClientMsg::ExtendedCutText(clipboard::caps()),
            X11Event::ClipboardRequest => ClientMsg::ExtendedCutText(clipboard::request()),
            X11Event::ClipboardNotify => ClientMsg::ExtendedCutText(clipboard::notify()),
            X11Event::ClipboardProvide(text) => {
                ClientMsg::ExtendedCutText(clipboard::provide(&text))
            }
            X11Event::SetDesktopSize {
                width,
                height,
                screens,
            } => ClientMsg::SetDesktopSize {
                width,
                height,
                screens,
            },
            X11Event::EnableContinuousUpdates { enable, rect } => {
                ClientMsg::EnableContinuousUpdates { enable, rect }
            }
            X11Event::Fence { flags, payload } => ClientMsg::Fence { flags, payload },
        };
        self.input_ch.send(msg).await?;
        Ok(())
    }

    fn full_rect(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.screen.0,
            height: self.screen.1,
        }
    }

    /// Keep the cached size in step with what the caller is being told.
    fn observe(&mut self, event: &VncEvent) {
        self.screen = adopt_size(self.screen, event);
    }

    async fn recv_event(&mut self) -> Result<VncEvent, VncError> {
        if self.closed {
            return Err(VncError::ClientNotRunning);
        }
        match self.output_ch.recv().await {
            Some(e) => {
                self.observe(&e);
                Ok(e)
            }
            None => {
                self.closed = true;
                Err(VncError::ClientNotRunning)
            }
        }
    }

    /// Ask a Mac to go back to its home size, if this session changed it, and wait
    /// briefly for it to do so.
    async fn restore_mac_display(&mut self) {
        let Some(state) = self.apple.clone() else {
            return;
        };
        if self.closed {
            return;
        }
        let (home, now, resized) = {
            let s = lock_state(&state);
            (s.home, s.framebuffer, s.resized)
        };
        if !resized || home == now || home.0 == 0 || home.1 == 0 {
            return;
        }
        info!("putting the Mac's display back to {}x{}", home.0, home.1);
        let msg = ClientMsg::Raw(apple_wire::set_display_configuration(
            home.0,
            home.1,
            1,
            apple::MAX_DISPLAY,
            false,
        ));
        if self.input_ch.send(msg).await.is_err() {
            return;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if lock_state(&state).framebuffer == home {
                info!("the Mac's display is back to {}x{}", home.0, home.1);
                return;
            }
            // The reader updates the size; drain events so it is never blocked on a
            // full channel while we wait.
            while self.output_ch.try_recv().is_ok() {}
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        warn!(
            "the Mac did not confirm going back to {}x{}",
            home.0, home.1
        );
    }

    fn close(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.closed = true;
    }
}

impl Drop for VncInner {
    fn drop(&mut self) {
        info!("VNC client {} stops", self.name);
        self.close();
    }
}

pub struct VncClient {
    inner: Arc<Mutex<VncInner>>,
}

impl VncClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn new<S>(
        stream: S,
        shared: bool,
        pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        quality: Option<u8>,
        compression: Option<u8>,
        apple_key: Option<AppleSetup>,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Ok(Self {
            inner: Arc::new(Mutex::new(
                VncInner::new(
                    stream,
                    shared,
                    pixel_format,
                    encodings,
                    quality,
                    compression,
                    apple_key,
                )
                .await?,
            )),
        })
    }

    /// Whether this is a macOS Screen Sharing session.
    pub async fn is_apple(&self) -> bool {
        self.inner.lock().await.apple.is_some()
    }

    /// Send an event to the server.
    pub async fn input(&self, event: X11Event) -> Result<(), VncError> {
        self.inner.lock().await.input(event).await
    }

    /// Wait for the next event from the server.
    pub async fn recv_event(&self) -> Result<VncEvent, VncError> {
        self.inner.lock().await.recv_event().await
    }

    /// The framebuffer size as last reported by the server.
    pub async fn resolution(&self) -> (u16, u16) {
        self.inner.lock().await.screen
    }

    pub async fn name(&self) -> String {
        self.inner.lock().await.name.clone()
    }

    /// Stop the engine and release its tasks.
    ///
    /// A Mac this session gave a virtual display is first put back to its home size:
    /// macOS 15.6 keeps the last virtual display's size after the last viewer leaves.
    pub async fn close(&self) {
        let mut inner = self.inner.lock().await;
        inner.restore_mac_display().await;
        inner.close();
    }
}

impl Clone for VncClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

async fn send_client_init<S>(stream: &mut S, shared: bool) -> Result<(), VncError>
where
    S: AsyncWrite + Unpin,
{
    trace!("Send shared flag: {}", shared);
    stream.write_u8(shared as u8).await?;
    Ok(())
}

async fn read_server_init<S, F, Fut>(
    stream: &mut S,
    pf: &mut Option<PixelFormat>,
    output_func: &F,
) -> Result<(String, (u16, u16)), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    // +--------------+--------------+------------------------------+
    // | No. of bytes | Type [Value] | Description                  |
    // +--------------+--------------+------------------------------+
    // | 2            | U16          | framebuffer-width in pixels  |
    // | 2            | U16          | framebuffer-height in pixels |
    // | 16           | PIXEL_FORMAT | server-pixel-format          |
    // | 4            | U32          | name-length                  |
    // | name-length  | U8 array     | name-string                  |
    // +--------------+--------------+------------------------------+
    let (name, (screen_width, screen_height), pixel_format) =
        read_server_init_fields(stream).await?;
    let mut send_our_pf = false;

    output_func(VncEvent::SetResolution(
        (screen_width, screen_height).into(),
    ))
    .await?;

    if pf.is_none() {
        output_func(VncEvent::SetPixelFormat(pixel_format)).await?;
        let _ = pf.insert(pixel_format);
    } else {
        send_our_pf = true;
    }

    if send_our_pf {
        trace!("Send customized pixel format {:#?}", pf);
        ClientMsg::SetPixelFormat(*pf.as_ref().unwrap())
            .write(stream)
            .await?;
    }
    Ok((name, (screen_width, screen_height)))
}

/// The fields of `ServerInit`: desktop name, size and the server's own pixel
/// format.
async fn read_server_init_fields<S>(
    stream: &mut S,
) -> Result<(String, (u16, u16), PixelFormat), VncError>
where
    S: AsyncRead + Unpin,
{
    let (name, size, pf) = read_server_init_raw(stream).await?;
    Ok((String::from_utf8_lossy(&name).into_owned(), size, pf))
}

/// As [`read_server_init_fields`], with the name as the bytes that came, which a
/// Mac starts with binary flags.
async fn read_server_init_raw<S>(
    stream: &mut S,
) -> Result<(Vec<u8>, (u16, u16), PixelFormat), VncError>
where
    S: AsyncRead + Unpin,
{
    let screen_width = stream.read_u16().await?;
    let screen_height = stream.read_u16().await?;
    let pixel_format = PixelFormat::read(stream).await?;
    // A 32-bit length is not permission to allocate: keep a plausible prefix and
    // read past the rest so the stream stays aligned.
    let name_len = stream.read_u32().await? as usize;
    let keep = name_len.min(MAX_NAME);
    let mut name_buf = vec![0_u8; keep];
    stream.read_exact(&mut name_buf).await?;
    discard(stream, name_len - keep).await?;
    Ok((name_buf, (screen_width, screen_height), pixel_format))
}

/// Read and throw away `count` bytes, to stay aligned with the stream.
async fn discard<S>(stream: &mut S, mut count: usize) -> Result<(), VncError>
where
    S: AsyncRead + Unpin,
{
    let mut sink = [0u8; 4096];
    while count > 0 {
        let n = count.min(sink.len());
        stream.read_exact(&mut sink[..n]).await?;
        count -= n;
    }
    Ok(())
}

async fn send_client_encoding<S>(
    stream: &mut S,
    encodings: Vec<VncEncoding>,
    quality: Option<u8>,
    compression: Option<u8>,
) -> Result<(), VncError>
where
    S: AsyncWrite + Unpin,
{
    // The hints are encoding numbers with no rectangle behind them, so they belong in
    // the same list -- and it has to be one message, because a second `SetEncodings`
    // replaces the first rather than adding to it.
    let mut ids: Vec<i32> = encodings.into_iter().map(|e| e as i32).collect();
    if let Some(level) = quality {
        ids.push(crate::rfb::hint::quality(level));
    }
    if let Some(level) = compression {
        ids.push(crate::rfb::hint::compression(level));
    }
    ClientMsg::SetEncodingsRaw(ids).write(stream).await?;
    Ok(())
}

/// Read the payload of an `ExtendedDesktopSize` rectangle.
///
/// ```text
/// | 1                      | U8       | number-of-screens |
/// | 3                      |          | padding           |
/// | number-of-screens * 16 | SCREEN[] | screens           |
/// ```
///
/// The rectangle's x and y carry the reason and status codes rather than a
/// position, and its width and height are the new framebuffer size.
async fn read_extended_desktop_size<S>(
    reader: &mut S,
    rect: &Rect,
) -> Result<ScreenLayout, VncError>
where
    S: AsyncRead + Unpin,
{
    let count = reader.read_u8().await?;
    let mut padding = [0u8; 3];
    reader.read_exact(&mut padding).await?;

    let mut screens = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let mut buf = [0u8; ScreenInfo::WIRE_LEN];
        reader.read_exact(&mut buf).await?;
        screens.push(ScreenInfo::decode(&buf));
    }

    Ok(ScreenLayout {
        screen: (rect.width, rect.height).into(),
        screens,
        reason: rect.x,
        status: ResizeStatus::from_wire(rect.y),
    })
}

#[cfg(test)]
async fn read_loop<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    output_func: &F,
) -> Result<(), VncError>
where
    S: AsyncBufRead + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    read_loop_with(stream, pf, output_func, None).await
}

/// The bounding box of two rectangles.
fn union(a: Option<Rect>, b: &Rect) -> Option<Rect> {
    if b.width == 0 || b.height == 0 {
        return a;
    }
    Some(match a {
        None => *b,
        Some(a) => {
            let x0 = a.x.min(b.x);
            let y0 = a.y.min(b.y);
            let x1 = (a.x as u32 + a.width as u32).max(b.x as u32 + b.width as u32);
            let y1 = (a.y as u32 + a.height as u32).max(b.y as u32 + b.height as u32);
            Rect {
                x: x0,
                y: y0,
                width: (x1 - x0 as u32).min(u16::MAX as u32) as u16,
                height: (y1 - y0 as u32).min(u16::MAX as u32) as u16,
            }
        }
    })
}

/// A one-screen layout for an Apple session. `reason` 1 answers our own request.
fn apple_layout(size: (u16, u16), reason: u16) -> ScreenLayout {
    ScreenLayout {
        screen: size.into(),
        screens: vec![ScreenInfo {
            id: 1,
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
            flags: 0,
        }],
        reason,
        status: ResizeStatus::Success,
    }
}

/// Ask a Mac for the whole picture again and re-arm its pushed updates, which
/// it needs after announcing its desktop and after every layout message.
async fn apple_rearm(apple: &mut AppleReader, size: (u16, u16)) -> Result<(), VncError> {
    let full = Rect {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    };
    lock_state(&apple.state).full_sent();
    apple
        .tx
        .send(ClientMsg::FramebufferUpdateRequest(full, 0))
        .await?;
    apple
        .tx
        .send(ClientMsg::Raw(
            apple_wire::auto_framebuffer_update(full).to_vec(),
        ))
        .await?;
    Ok(())
}

/// Handle one of Apple's own server messages, if the next one is. Returns
/// false when it is an ordinary RFB message for [`ServerMsg::read`].
async fn apple_server_message<S, F, Fut>(
    stream: &mut S,
    apple: &mut AppleReader,
    output_func: &F,
) -> Result<bool, VncError>
where
    S: AsyncBufRead + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    let ty = match stream.fill_buf().await?.first() {
        Some(ty) => *ty,
        None => return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()),
    };
    match ty {
        // FramebufferUpdate, SetColourMapEntries, Bell, ServerCutText.
        0..=3 => Ok(false),
        apple_wire::server_msg::MISC_STATUS => {
            stream.consume(1);
            let cmd = apple_wire::read_misc_status(stream).await?;
            match cmd {
                apple_wire::misc::HEARTBEAT => {}
                apple_wire::misc::CLIPBOARD_CHANGED if apple.clipboard => {
                    apple
                        .tx
                        .send(ClientMsg::Raw(apple_wire::clipboard_fetch().to_vec()))
                        .await?;
                }
                other => debug!(cmd = other, "MiscStatus from the Mac"),
            }
            Ok(true)
        }
        apple_wire::server_msg::CLIPBOARD_SEND => {
            stream.consume(1);
            if let Some(text) = apple_wire::read_clipboard(stream).await? {
                output_func(VncEvent::Text(text)).await?;
            }
            Ok(true)
        }
        other => {
            // Inside the record layer a record never holds two messages, and
            // the buffered reader never holds more than one record, so the
            // rest of this message is exactly what is buffered.
            let n = stream.fill_buf().await?.len();
            stream.consume(n);
            debug!(
                msg_type = other,
                skipped = n,
                "skipped an unknown Apple message"
            );
            Ok(true)
        }
    }
}

async fn read_loop_with<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    output_func: &F,
    mut apple: Option<&mut AppleReader>,
) -> Result<(), VncError>
where
    S: AsyncBufRead + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    let mut raw_decoder = codec::RawDecoder::new();
    let mut zrle_decoder = codec::ZrleDecoder::new();
    let mut zlib_decoder = codec::ZlibDecoder::new();
    let mut tight_decoder = codec::TightDecoder::new();
    let mut cursor = codec::CursorDecoder::new();
    let mut framebuffer: Option<(u16, u16)> = None;

    loop {
        if let Some(apple) = apple.as_deref_mut()
            && apple_server_message(stream, apple, output_func).await?
        {
            continue;
        }
        let server_msg = ServerMsg::read(stream).await?;
        trace!("Server message got: {:?}", server_msg);
        match server_msg {
            ServerMsg::FramebufferUpdate(rect_num) => {
                // The bounding box of this update's pixels, which tells an Apple
                // session whether this was the answer to a full request.
                let mut damage: Option<Rect> = None;
                for _ in 0..rect_num {
                    let rect = ImageRect::read(stream).await?;

                    if apple.is_none()
                        && matches!(
                            rect.encoding,
                            VncEncoding::AppleMediaAnnounce
                                | VncEncoding::AppleRekey
                                | VncEncoding::AppleCursor
                                | VncEncoding::AppleDisplayLayout
                                | VncEncoding::AppleVendorKeysyms
                                | VncEncoding::AppleKeyboardInputSource
                                | VncEncoding::AppleDeviceInfo
                        )
                    {
                        return Err(VncError::General(format!(
                            "server sent {:?} outside a macOS Screen Sharing session",
                            rect.encoding
                        )));
                    }

                    match rect.encoding {
                        VncEncoding::Raw => {
                            raw_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                            damage = union(damage, &rect.rect);
                        }
                        VncEncoding::CopyRect => {
                            let source_x = stream.read_u16().await?;
                            let source_y = stream.read_u16().await?;
                            let mut src_rect = rect.rect;
                            src_rect.x = source_x;
                            src_rect.y = source_y;
                            output_func(VncEvent::Copy(rect.rect, src_rect)).await?;
                            damage = union(damage, &rect.rect);
                        }
                        VncEncoding::Tight => {
                            tight_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                            damage = union(damage, &rect.rect);
                        }
                        VncEncoding::Zrle => {
                            zrle_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                            damage = union(damage, &rect.rect);
                        }
                        VncEncoding::Zlib => {
                            zlib_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                            damage = union(damage, &rect.rect);
                        }
                        VncEncoding::CursorPseudo => {
                            cursor.decode(pf, &rect.rect, stream, output_func).await?;
                        }
                        VncEncoding::DesktopSizePseudo => {
                            let size = (rect.rect.width, rect.rect.height);
                            if apple.is_some() {
                                info!(?size, "Mac desktop size");
                            }
                            output_func(VncEvent::SetResolution(size.into())).await?;
                            if let Some(apple) = apple.as_deref_mut() {
                                let (first, changed, answered) = {
                                    let mut state = lock_state(&apple.state);
                                    let changed = state.framebuffer != size;
                                    state.framebuffer = size;
                                    let first =
                                        !std::mem::replace(&mut state.rearmed_after_announce, true);
                                    // A size change while a display was asked for is
                                    // the answer, whatever size the Mac settled on.
                                    let answered = changed && state.requested.take().is_some();
                                    (first, changed, answered)
                                };
                                if answered {
                                    output_func(VncEvent::DesktopLayout(apple_layout(size, 1)))
                                        .await?;
                                }
                                // A Mac answers the SetEncodings that opens the
                                // session with this announcement before its screen
                                // capture is ready, and drops the full request sent
                                // with the opening. Asking again now gets the whole
                                // picture every time (DeskVNC).
                                if first || changed {
                                    apple_rearm(apple, size).await?;
                                }
                            }
                            framebuffer = Some(size);
                        }
                        VncEncoding::ExtendedDesktopSizePseudo => {
                            let layout = read_extended_desktop_size(stream, &rect.rect).await?;
                            debug!(
                                "desktop layout: {}x{} reason={} status={:?}",
                                layout.screen.width,
                                layout.screen.height,
                                layout.reason,
                                layout.status
                            );
                            output_func(VncEvent::DesktopLayout(layout)).await?;
                        }
                        VncEncoding::QemuLedStatePseudo => {
                            // One byte: scroll lock, num lock, caps lock.
                            let state = stream.read_u8().await?;
                            output_func(VncEvent::LedState {
                                scroll: state & 1 != 0,
                                num: state & 2 != 0,
                                caps: state & 4 != 0,
                            })
                            .await?;
                        }
                        // All three are negotiated through SetEncodings and answered
                        // with messages, never with rectangles. A server sending one
                        // here is out of contract, and guessing at a length would lose
                        // the stream.
                        VncEncoding::FencePseudo
                        | VncEncoding::ContinuousUpdatesPseudo
                        | VncEncoding::ExtendedClipboardPseudo => {
                            return Err(VncError::General(format!(
                                "server sent {:?} as a rectangle",
                                rect.encoding
                            )));
                        }
                        VncEncoding::LastRectPseudo => break,
                        VncEncoding::AppleRekey => {
                            let payload =
                                apple::read_exact_vec(stream, apple::record::REKEY_LEN).await?;
                            if let Some(apple) = apple.as_deref_mut() {
                                // Before anything else is read: the next record is
                                // sealed with the new key.
                                apple.rekey.rekey(&payload)?;
                            }
                        }
                        VncEncoding::AppleCursor => {
                            if let Some(apple) = apple.as_deref_mut()
                                && let Some(shape) = apple.cursors.read(stream, rect.rect).await?
                            {
                                output_func(VncEvent::SetCursor(
                                    Rect {
                                        x: shape.hotspot_x,
                                        y: shape.hotspot_y,
                                        width: shape.width,
                                        height: shape.height,
                                    },
                                    shape.bgra,
                                ))
                                .await?;
                            }
                        }
                        VncEncoding::AppleDisplayLayout => {
                            let body =
                                apple_wire::read_u16_prefixed(stream, "display layout").await?;
                            let layout = apple_wire::parse_display_layout(&body)?;
                            if let Some(apple) = apple.as_deref_mut() {
                                let mut size = lock_state(&apple.state).framebuffer;
                                for d in &layout.displays {
                                    info!(
                                        id = d.id,
                                        global = ?(d.global.x, d.global.y, d.global.width, d.global.height),
                                        scaled = ?(d.scaled.x, d.scaled.y, d.scaled.width, d.scaled.height),
                                        flags = format_args!("{:#x}", d.flags),
                                        "Mac display"
                                    );
                                }
                                if let Some((backing, logical)) = layout.sizes() {
                                    info!(
                                        ?backing,
                                        ?logical,
                                        displays = layout.displays.len(),
                                        "Mac display layout"
                                    );
                                    {
                                        let mut state = lock_state(&apple.state);
                                        state.framebuffer = backing;
                                        state.logical = Some(logical);
                                    }
                                    if framebuffer != Some(backing) {
                                        output_func(VncEvent::SetResolution(backing.into()))
                                            .await?;
                                        framebuffer = Some(backing);
                                    }
                                    size = backing;
                                }
                                apple_rearm(apple, size).await?;
                            }
                        }
                        VncEncoding::AppleKeyboardInputSource => {
                            let body =
                                apple_wire::read_u16_prefixed(stream, "keyboard input source")
                                    .await?;
                            let source = apple_wire::parse_input_source(&body)?;
                            info!(layout = %source.id, secure = source.secure, "Mac keyboard input source");
                        }
                        VncEncoding::AppleDeviceInfo => {
                            let model = apple_wire::read_device_info(stream).await?;
                            info!(%model, "Mac device info");
                        }
                        VncEncoding::AppleVendorKeysyms | VncEncoding::AppleMediaAnnounce => {
                            apple_wire::read_u16_prefixed(stream, "Apple metadata").await?;
                        }
                    }
                }
                if let Some(apple) = apple.as_deref_mut() {
                    lock_state(&apple.state).update_finished(damage);
                }
                // Tell the caller the update is complete, so it can ask for the
                // next one instead of guessing on a timer.
                output_func(VncEvent::FramebufferUpdateEnd).await?;
            }
            ServerMsg::Bell => {
                output_func(VncEvent::Bell).await?;
            }
            ServerMsg::ServerCutText(text) => {
                output_func(VncEvent::Text(text)).await?;
            }
            ServerMsg::ExtendedClipboard(msg) => match msg {
                clipboard::Message::Caps(caps) => {
                    debug!("server extended clipboard: {caps:?}");
                    output_func(VncEvent::ClipboardCaps(caps)).await?;
                }
                clipboard::Message::Notify { text } => {
                    output_func(VncEvent::ClipboardNotify { text }).await?;
                }
                clipboard::Message::Request => {
                    output_func(VncEvent::ClipboardRequest).await?;
                }
                clipboard::Message::Provide(text) => {
                    output_func(VncEvent::Text(text)).await?;
                }
                // A peek asks us to re-announce what we hold. We never advertised the
                // action, so a server sending one has gone past its own contract, and
                // the notify it wants would say nothing new.
                clipboard::Message::Peek | clipboard::Message::Ignored => {}
            },
            ServerMsg::EndOfContinuousUpdates => {
                output_func(VncEvent::EndOfContinuousUpdates).await?;
            }
            ServerMsg::ServerFence { flags, payload } => {
                output_func(VncEvent::Fence { flags, payload }).await?;
            }
        }
    }
}

async fn write_loop<W>(mut writer: W, mut input_ch: Receiver<ClientMsg>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(msg) = input_ch.recv().await {
        if let Err(err) = msg.write(&mut writer).await {
            error!("failed to send a message to the server: {err:?}");
            break;
        }
        // Inside Apple's record layer a sealed record may still be partly in
        // the stream's own buffer when the write returns; it goes on the next
        // write or a flush, and there may not be a next write for a while.
        if let Err(err) = writer.flush().await {
            error!("failed to send a message to the server: {err:?}");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Run `read_loop` over a canned server stream and collect what came out.
    ///
    /// The stream always ends short, so the loop finishes with an EOF error; the
    /// events emitted before that are what is under test.
    async fn events_from(mut bytes: &[u8]) -> Vec<VncEvent> {
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let err = read_loop(&mut bytes, &pf, &sink).await.unwrap_err();
        assert!(
            matches!(&err, VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected the stream to run out, got {err:?}"
        );
        collected.borrow().clone()
    }

    /// A `FramebufferUpdate` header for `n` rectangles.
    fn update_header(n: u16) -> Vec<u8> {
        let mut v = vec![0, 0];
        v.extend_from_slice(&n.to_be_bytes());
        v
    }

    fn rect_header(x: u16, y: u16, w: u16, h: u16, encoding: i32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&x.to_be_bytes());
        v.extend_from_slice(&y.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&encoding.to_be_bytes());
        v
    }

    #[tokio::test]
    async fn a_raw_rectangle_is_followed_by_an_update_end() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 2, 1, 0));
        stream.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]); // 2 pixels, BGRA

        let events = events_from(&stream).await;
        assert_eq!(events.len(), 2, "{events:?}");
        match &events[0] {
            VncEvent::RawImage(rect, data) => {
                assert_eq!(rect.width, 2);
                assert_eq!(rect.height, 1);
                assert_eq!(data, &[1, 2, 3, 4, 5, 6, 7, 8]);
            }
            other => panic!("expected a raw image, got {other:?}"),
        }
        assert!(matches!(events[1], VncEvent::FramebufferUpdateEnd));
    }

    #[tokio::test]
    async fn last_rect_ends_the_update_exactly_once() {
        // Servers that do not know how many rectangles they will send announce an
        // absurd count and terminate with LastRect instead.
        let mut stream = update_header(0xffff);
        stream.extend(rect_header(0, 0, 1, 1, 0));
        stream.extend_from_slice(&[9, 9, 9, 9]);
        stream.extend(rect_header(0, 0, 0, 0, -224)); // LastRectPseudo

        let events = events_from(&stream).await;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, VncEvent::FramebufferUpdateEnd))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(VncEvent::FramebufferUpdateEnd)
        ));
    }

    #[tokio::test]
    async fn extended_desktop_size_decodes_reason_status_and_screens() {
        // A reply to our own request: reason 1, status 0, new size 1600x833.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 0, 1600, 833, -308));
        stream.push(1); // one screen
        stream.extend_from_slice(&[0, 0, 0]); // padding
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x2a]); // id 42
        stream.extend_from_slice(&[0x00, 0x00]); // x
        stream.extend_from_slice(&[0x00, 0x00]); // y
        stream.extend_from_slice(&[0x06, 0x40]); // width 1600
        stream.extend_from_slice(&[0x03, 0x41]); // height 833
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x07]); // flags

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopLayout(layout) => {
                assert_eq!(layout.reason, 1);
                assert!(layout.is_reply_to_us());
                assert_eq!(layout.status, ResizeStatus::Success);
                assert_eq!(layout.screen.width, 1600);
                assert_eq!(layout.screen.height, 833);
                assert_eq!(layout.screens.len(), 1);
                assert_eq!(layout.screens[0].id, 42);
                assert_eq!(layout.screens[0].flags, 7);
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
        assert!(matches!(events[1], VncEvent::FramebufferUpdateEnd));
    }

    #[tokio::test]
    async fn a_refused_resize_carries_the_reason() {
        // Status 1, administratively prohibited. x11vnc answers this.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 1, 0, 0, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopLayout(layout) => {
                assert!(layout.is_reply_to_us());
                assert_eq!(layout.status, ResizeStatus::Prohibited);
                assert!(layout.screens.is_empty());
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_forwarded_resize_is_not_a_failure() {
        // QEMU passes the request to the guest and cannot say yet.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 4, 1024, 768, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopLayout(layout) => {
                assert_eq!(layout.status, ResizeStatus::Forwarded);
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_server_side_resize_reports_reason_zero() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 1280, 720, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopLayout(layout) => {
                assert!(!layout.is_reply_to_us());
                assert_eq!(layout.screen.width, 1280);
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn led_state_decodes_each_lock_key() {
        for (byte, scroll, num, caps) in [
            (0b000u8, false, false, false),
            (0b001, true, false, false),
            (0b010, false, true, false),
            (0b100, false, false, true),
            (0b111, true, true, true),
            // The remaining bits are reserved and must be ignored rather than
            // mistaken for another lock key.
            (0b1111_1100, false, false, true),
        ] {
            let mut stream = update_header(1);
            stream.extend(rect_header(0, 0, 0, 0, -261));
            stream.push(byte);

            let events = events_from(&stream).await;
            match &events[0] {
                VncEvent::LedState {
                    scroll: s,
                    num: n,
                    caps: c,
                } => {
                    assert_eq!((*s, *n, *c), (scroll, num, caps), "byte {byte:#010b}");
                }
                other => panic!("expected LED state, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn end_of_continuous_updates_is_reported() {
        // A server sends this the first time it sees the encoding requested, which is
        // how support is discovered.
        let events = events_from(&[150]).await;
        assert!(matches!(events[0], VncEvent::EndOfContinuousUpdates));
    }

    #[tokio::test]
    async fn a_server_fence_arrives_with_its_flags_and_payload() {
        let mut stream = vec![248, 0, 0, 0];
        stream.extend_from_slice(&(0x8000_0003u32).to_be_bytes()); // request | before | after
        stream.push(4);
        stream.extend_from_slice(b"ping");

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Fence { flags, payload } => {
                assert_eq!(*flags, 0x8000_0003);
                assert_eq!(payload, b"ping");
            }
            other => panic!("expected a fence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_overlong_fence_payload_is_read_in_full_but_kept_short() {
        // The stream has to stay aligned even when a server ignores the 64-byte cap,
        // so all of it is read and only what we keep is clipped.
        let mut stream = vec![248, 0, 0, 0];
        stream.extend_from_slice(&0u32.to_be_bytes());
        stream.push(200);
        stream.extend_from_slice(&[0xcd; 200]);
        // A message after it proves the reader did not lose its place.
        stream.push(2); // Bell

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Fence { payload, .. } => assert_eq!(payload.len(), 64),
            other => panic!("expected a fence, got {other:?}"),
        }
        assert!(
            matches!(events[1], VncEvent::Bell),
            "the stream lost alignment: {:?}",
            events
        );
    }

    #[tokio::test]
    async fn a_negotiation_only_encoding_sent_as_a_rectangle_is_refused() {
        // Fence and ContinuousUpdates are answered with messages. As a rectangle they
        // have no length, so guessing would lose the stream.
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 0, 0, -313));

        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let mut slice = stream.as_slice();
        let err = read_loop(&mut slice, &pf, &sink).await.unwrap_err();
        assert!(err.to_string().contains("as a rectangle"), "{err}");
    }

    #[tokio::test]
    async fn the_older_desktop_size_encoding_still_works() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 640, 480, -223));

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::SetResolution(screen) => {
                assert_eq!((screen.width, screen.height), (640, 480));
            }
            other => panic!("expected a resolution, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unrequested_encoding_is_an_error_not_a_guess() {
        // Guessing would mean reading a rectangle's worth of pixels out of a
        // stream that holds something else, and never resynchronising.
        let mut stream: &[u8] = &{
            let mut v = update_header(1);
            v.extend(rect_header(0, 0, 4, 4, 5)); // Hextile, never requested
            v.extend_from_slice(&[0; 64]);
            v
        };
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let err = read_loop(&mut stream, &pf, &sink).await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("never requested"), "{message}");
        assert!(message.contains('5'), "{message}");
    }

    #[tokio::test]
    async fn a_copy_rect_reports_both_rectangles() {
        let mut stream = update_header(1);
        stream.extend(rect_header(10, 20, 30, 40, 1));
        stream.extend_from_slice(&[0, 1, 0, 2]); // source at 1,2

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Copy(dst, src) => {
                assert_eq!((dst.x, dst.y, dst.width, dst.height), (10, 20, 30, 40));
                assert_eq!((src.x, src.y), (1, 2));
                assert_eq!((src.width, src.height), (30, 40));
            }
            other => panic!("expected a copy, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_colour_map_is_reported_rather_than_panicking() {
        // Upstream had `unimplemented!()` here, so a server could panic us.
        let mut stream: &[u8] = &[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let err = read_loop(&mut stream, &pf, &sink).await.unwrap_err();
        assert!(err.to_string().contains("colour map"), "{err}");
    }

    #[tokio::test]
    async fn extended_clipboard_messages_become_events_not_four_billion_bytes() {
        // The length is signed, and negative means the extended clipboard form. Read
        // as unsigned it becomes four billion, and the client spends the rest of the
        // session trying to skip that many bytes.
        let mut caps = (clipboard::flag::CAPS
            | clipboard::flag::TEXT
            | clipboard::flag::PROVIDE
            | clipboard::flag::REQUEST)
            .to_be_bytes()
            .to_vec();
        caps.extend_from_slice(&1024u32.to_be_bytes());

        let mut bytes = Vec::new();
        for body in [caps, clipboard::notify()] {
            bytes.extend_from_slice(&[3, 0, 0, 0]); // ServerCutText
            bytes.extend_from_slice(&(-(body.len() as i32)).to_be_bytes());
            bytes.extend_from_slice(&body);
        }

        let mut stream: &[u8] = &bytes;
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        // Both messages are consumed by their lengths, so the loop runs on until the
        // stream simply ends.
        let _ = read_loop(&mut stream, &pf, &sink).await;

        let events = collected.borrow();
        assert!(
            matches!(events.first(), Some(VncEvent::ClipboardCaps(caps))
                if caps.takes_text() && caps.unsolicited_text() == 1024),
            "{events:?}"
        );
        assert!(
            matches!(
                events.get(1),
                Some(VncEvent::ClipboardNotify { text: true })
            ),
            "{events:?}"
        );
    }

    /// A stream that reads a canned `ServerInit` and remembers what was written back.
    ///
    /// Cloneable and `'static` because `VncInner::new` takes the stream by value and
    /// hands it to spawned tasks; the recording half stays reachable from the test.
    #[derive(Clone, Default)]
    struct Duplex {
        inbound: Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>,
        outbound: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl AsyncRead for Duplex {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let mut inbound = self.inbound.lock().unwrap();
            while buf.remaining() > 0 {
                match inbound.pop_front() {
                    Some(byte) => buf.put_slice(&[byte]),
                    // Running dry is end of stream, so the decode task stops rather
                    // than parking forever on a script that said all it had to say.
                    None => break,
                }
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Duplex {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.outbound.lock().unwrap().extend_from_slice(data);
            std::task::Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A `ServerInit` for an 800x600 desktop called "test".
    fn server_init() -> Vec<u8> {
        let mut bytes = 800u16.to_be_bytes().to_vec();
        bytes.extend_from_slice(&600u16.to_be_bytes());
        bytes.extend_from_slice(&[32, 24, 0, 1]); // bpp, depth, big endian, true colour
        bytes.extend_from_slice(&[0, 255, 0, 255, 0, 255]); // the three maxima
        bytes.extend_from_slice(&[16, 8, 0, 0, 0, 0]); // the three shifts, then padding
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(b"test");
        bytes
    }

    #[tokio::test]
    async fn setting_up_sends_nothing_the_server_has_not_agreed_to() {
        // The extended clipboard is offered by naming its pseudo-encoding and agreed to
        // by the server answering with `caps`. Sending our own caps as part of setup
        // jumped that second step, and it is not a harmless extra: the length of an
        // extended `ClientCutText` is negative, and macOS's Screen Sharing reads one it
        // never agreed to as a protocol error and closes the connection -- so the
        // session died moments after the password was accepted.
        let stream = Duplex::default();
        stream
            .inbound
            .lock()
            .unwrap()
            .extend(server_init().into_iter());

        let inner = VncInner::new(
            stream.clone(),
            true,
            Some(PixelFormat::bgra()),
            vec![VncEncoding::Raw, VncEncoding::ExtendedClipboardPseudo],
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let written = stream.outbound.lock().unwrap().clone();
        assert_eq!(written[0], 1, "ClientInit's shared flag comes first");
        assert_eq!(written[1], 0, "then SetPixelFormat");
        assert_eq!(written[21], 2, "then SetEncodings, and nothing else");
        assert!(
            !written[21..].contains(&6),
            "a ClientCutText went out before the server offered a clipboard: {written:?}"
        );

        drop(inner);
    }

    #[tokio::test]
    async fn an_implausible_clipboard_length_is_refused_rather_than_skipped() {
        // Just under two gigabytes: skipping it would read for minutes.
        let mut stream: &[u8] = &[3, 0, 0, 0, 0x7f, 0xff, 0xff, 0xff];
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let err = read_loop(&mut stream, &pf, &sink).await.unwrap_err();
        assert!(
            err.to_string().contains("clipboard payload"),
            "expected a refusal, got {err}"
        );
    }

    #[tokio::test]
    async fn a_clipboard_message_within_the_cap_arrives_intact() {
        let text = b"hello clipboard";
        let mut stream = vec![3, 0, 0, 0];
        stream.extend_from_slice(&(text.len() as u32).to_be_bytes());
        stream.extend_from_slice(text);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Text(got) => assert_eq!(got, "hello clipboard"),
            other => panic!("expected clipboard text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_clipboard_payload_over_the_cap_is_truncated_not_allocated() {
        // Two megabytes is plausible enough to accept but past what is kept, so the
        // content is clipped and the rest read past. The stream ends early here, so
        // the read fails on the missing bytes rather than reserving them.
        let mut stream = vec![3, 0, 0, 0];
        stream.extend_from_slice(&(2_000_000u32).to_be_bytes());
        stream.extend_from_slice(b"the beginning of a very long selection");

        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let pf = PixelFormat::bgra();
        let mut slice = stream.as_slice();
        let err = read_loop(&mut slice, &pf, &sink).await.unwrap_err();
        assert!(
            matches!(&err, VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "got {err:?}"
        );
    }

    fn layout(w: u16, h: u16, reason: u16, status: ResizeStatus) -> VncEvent {
        VncEvent::DesktopLayout(ScreenLayout {
            screen: (w, h).into(),
            screens: vec![],
            reason,
            status,
        })
    }

    #[test]
    fn a_failed_resize_reply_does_not_move_the_cached_size() {
        let start = (1024u16, 768u16);
        assert_eq!(
            adopt_size(start, &layout(0, 0, 1, ResizeStatus::Prohibited)),
            start,
            "a refusal leaves the dimensions undefined and must be ignored"
        );
        assert_eq!(
            adopt_size(start, &layout(0, 0, 1, ResizeStatus::Forwarded)),
            start,
            "a forwarded request has not happened yet"
        );
        assert_eq!(
            adopt_size(start, &layout(1600, 833, 1, ResizeStatus::Success)),
            (1600, 833),
            "a success must be adopted"
        );
        assert_eq!(
            adopt_size(start, &layout(800, 600, 0, ResizeStatus::Success)),
            (800, 600),
            "a server-side change must be adopted"
        );
        assert_eq!(
            adopt_size(start, &layout(640, 480, 2, ResizeStatus::Success)),
            (640, 480),
            "another client's change must be adopted"
        );
    }

    #[test]
    fn the_cached_size_follows_a_plain_resolution_event() {
        assert_eq!(
            adopt_size((100, 100), &VncEvent::SetResolution((1920, 1080).into())),
            (1920, 1080)
        );
        assert_eq!(
            adopt_size((100, 100), &VncEvent::FramebufferUpdateEnd),
            (100, 100)
        );
    }
}
