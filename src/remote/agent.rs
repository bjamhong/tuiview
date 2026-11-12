//! The fast path to a Mac: tuiview-agent's H.264 stream, decoded here.
//!
//! The agent (`agent/TuiviewAgent.swift`) runs on the Mac in its login session,
//! captures the screen when it changes and compresses it with the hardware encoder.
//! tuiview reaches it through SSH: `ssh HOST` starts the agent with `open` and joins its
//! private Unix socket with `nc -U`, so nothing listens on the network and SSH does the
//! authentication and encryption. The frames are decoded with VideoToolbox, into BGRA
//! the session draws like any other update.
//!
//! The Screen Sharing connection stays up beside it for input, the clipboard, the
//! pointer's shape and the display's size; see `VncBackend`.

use std::ffi::c_void;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};

/// What the reader thread hands the backend.
#[derive(Debug)]
pub enum AgentEvent {
    /// The agent is capturing a display of this many pixels.
    Format(u32, u32),
    /// One decoded picture, packed BGRA.
    Frame(Frame),
    /// The Mac's screen locked (true) or unlocked (false). A locked screen cannot be
    /// captured, so Screen Sharing has to show it.
    Locked(bool),
    /// An answer to `AgentStream::ping`: how far the Mac's clock is ahead of this
    /// one, as measured over a round trip of `rtt_us`. The shortest trip is the best
    /// measure.
    Clock { offset_us: i64, rtt_us: u64 },
    /// The stream ended, and why.
    Gone(String),
}

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// What it took: its size compressed, decoding it here, and what the agent said.
    pub cost: FrameCost,
}

#[derive(Debug, Clone, Default)]
pub struct FrameCost {
    pub bytes: usize,
    pub keyframe: bool,
    pub decode: std::time::Duration,
    /// When the Mac captured it, in microseconds since the Unix epoch, by its clock.
    pub captured_us: u64,
    pub info: Option<FrameInfo>,
}

/// Run on the Mac by `ssh`: start the agent in the login session, wait for its socket
/// in this user's private temporary directory, and join it. The socket is named for
/// this shell, so two viewers starting at once each get their own agent. Fixed text:
/// nothing from the command line or the network is put into it.
const REMOTE: &str = r#"T=$(getconf DARWIN_USER_TEMP_DIR); S="${T}tuiview-agent-$$.sock"
L="$HOME/Library/Logs/tuiview"; mkdir -p "$L"
rm -f "$S"
open -n -g "$HOME/Applications/tuiview-agent.app" --stdout "$L/agent.log" --stderr "$L/agent.log" --args --serve "$S" || exit 1
i=0; while [ ! -S "$S" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
exec nc -U "$S""#;

/// The agent's stream, kept for as long as the session: dropping it ends `ssh`, and
/// with it the agent.
pub struct AgentStream {
    child: Arc<Mutex<Child>>,
    /// The way to the agent, for a change of pace.
    stdin: Mutex<std::process::ChildStdin>,
    bitrate: u32,
}

/// CONFIG flag: no video, only pictures.
const PICTURES_ONLY: u8 = 2;

/// A CONFIG message: frames per second, bits per second and flags. The pointer is
/// always ours to draw.
fn config_message(fps: u32, bitrate: u32, flags: u8) -> Vec<u8> {
    let mut config = vec![1u8];
    config.extend_from_slice(&(fps.clamp(1, 120) as u16).to_be_bytes());
    config.extend_from_slice(&bitrate.to_be_bytes());
    config.push(flags);
    message(&config)
}

/// Frame a message: a u32 length, then the kind and body.
fn message(kind_and_body: &[u8]) -> Vec<u8> {
    let mut message = (kind_and_body.len() as u32).to_be_bytes().to_vec();
    message.extend_from_slice(kind_and_body);
    message
}

/// Start `ssh HOST` running the agent, its stream on the child's stdin and stdout.
fn spawn_agent(host: &str) -> Result<Child> {
    if host.starts_with('-') {
        bail!("an SSH destination cannot start with '-': {host}");
    }
    Ok(Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-T",
            "--",
            host,
            REMOTE,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?)
}

/// A lossless picture of the whole display on `host`, as a PNG, with the pointer in it
/// if `pointer`. Blocks until it arrives.
pub fn snapshot(host: &str, pointer: bool) -> Result<Vec<u8>> {
    let mut child = spawn_agent(host)?;
    let result = (|| {
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        stdin.write_all(&config_message(1, 1_000_000, PICTURES_ONLY))?;
        stdin.write_all(&message(&[2, u8::from(pointer)]))?;
        stdin.flush()?;
        let mut header = [0u8; 5];
        loop {
            stdout
                .read_exact(&mut header)
                .map_err(|_| anyhow::anyhow!("the agent closed before sending a picture"))?;
            let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
            if !(1..=256 << 20).contains(&length) {
                bail!("a message of {length} bytes from the agent");
            }
            let mut body = vec![0u8; length - 1];
            stdout.read_exact(&mut body)?;
            if header[4] == 5 {
                if body.is_empty() {
                    bail!(
                        "the agent could not take a picture; see ~/Library/Logs/tuiview/agent.log on the Mac"
                    );
                }
                return Ok(body);
            }
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// A test scene the agent can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Scene {
    /// Coloured stripes: the whole screen changes every frame.
    Stripes,
    /// A small square moving about: a small part does.
    Square,
}

/// Show `scene` on `host` for `seconds`, over everything else, then take it down.
pub fn show_scene(host: &str, scene: Scene, seconds: u32) -> Result<()> {
    if host.starts_with('-') {
        bail!("an SSH destination cannot start with '-': {host}");
    }
    let name = match scene {
        Scene::Stripes => "stripes",
        Scene::Square => "square",
    };
    // Only fixed words and a number go into the command.
    let remote = format!(
        "open -n -g \"$HOME/Applications/tuiview-agent.app\" --args --scene {name} --seconds {}",
        seconds.clamp(1, 600)
    );
    let status = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-T",
            "--",
            host,
            &remote,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        bail!("could not start the {name} scene on {host}");
    }
    Ok(())
}

impl AgentStream {
    /// Start the agent on `host` (an SSH destination) and decode its stream on a thread
    /// of its own, handing events to `tx`.
    pub fn start(
        host: &str,
        fps: u32,
        bitrate: u32,
        tx: tokio::sync::mpsc::Sender<AgentEvent>,
    ) -> Result<Self> {
        let mut child = spawn_agent(host)?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        stdin.write_all(&config_message(fps, bitrate, 0))?;
        stdin.flush()?;

        let child = Arc::new(Mutex::new(child));
        std::thread::Builder::new()
            .name("agent".into())
            .spawn(move || {
                let why = match read_stream(&mut stdout, &tx) {
                    Ok(()) => "the agent ended the stream".to_string(),
                    Err(err) => format!("{err:#}"),
                };
                let _ = tx.blocking_send(AgentEvent::Gone(why));
            })?;
        Ok(Self {
            child,
            stdin: Mutex::new(stdin),
            bitrate,
        })
    }

    /// Ask the agent what time it is, to learn how far apart the two clocks are; the
    /// answer comes back as `AgentEvent::Clock`.
    pub fn ping(&self) {
        let mut ping = vec![3u8];
        ping.extend_from_slice(&now_us().to_be_bytes());
        if let Ok(mut stdin) = self.stdin.lock() {
            let _ = stdin
                .write_all(&message(&ping))
                .and_then(|()| stdin.flush());
        }
    }

    /// Ask the agent for at most `fps` frames a second from now on, with the bitrate cut
    /// in proportion: the same quality a frame, fewer frames.
    pub fn set_frame_rate(&self, fps: u32) {
        let bitrate = (u64::from(self.bitrate) * u64::from(fps.max(1)) / 60).max(1_000_000) as u32;
        if let Ok(mut stdin) = self.stdin.lock() {
            let sent = stdin
                .write_all(&config_message(fps, bitrate, 0))
                .and_then(|()| stdin.flush());
            if let Err(err) = sent {
                tracing::warn!("could not tell tuiview-agent the frame rate: {err}");
            }
        }
    }
}

impl Drop for AgentStream {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What the agent said about the frame that follows (an INFO message).
#[derive(Debug, Clone, PartialEq)]
pub struct FrameInfo {
    /// From the screen's update to the encoder, on the Mac.
    pub waited_us: u32,
    pub encode_us: u32,
    /// macOS's scale factor for the display.
    pub scale: f64,
    /// What macOS said changed, as x, y, width, height.
    pub rects: Vec<[u16; 4]>,
}

impl FrameInfo {
    fn parse(body: &[u8]) -> Option<Self> {
        let u16_at = |at: usize| -> Option<u16> {
            Some(u16::from_be_bytes(body.get(at..at + 2)?.try_into().ok()?))
        };
        let u32_at = |at: usize| -> Option<u32> {
            Some(u32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?))
        };
        let count = usize::from(u16_at(18)?);
        let rects = (0..count)
            .map(|i| {
                let at = 20 + i * 8;
                Some([
                    u16_at(at)?,
                    u16_at(at + 2)?,
                    u16_at(at + 4)?,
                    u16_at(at + 6)?,
                ])
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            waited_us: u32_at(8)?,
            encode_us: u32_at(12)?,
            scale: f64::from(u16_at(16)?) / 100.0,
            rects,
        })
    }
}

/// Read framed messages until the stream ends, decoding the video.
fn read_stream(stdout: &mut impl Read, tx: &tokio::sync::mpsc::Sender<AgentEvent>) -> Result<()> {
    let mut decoder = H264Decoder::new();
    let mut header = [0u8; 5];
    let mut body = Vec::new();
    let mut info: Option<FrameInfo> = None;
    loop {
        if stdout.read_exact(&mut header).is_err() {
            return Ok(());
        }
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if !(1..=64 << 20).contains(&length) {
            bail!("a message of {length} bytes from the agent");
        }
        body.resize(length - 1, 0);
        stdout.read_exact(&mut body)?;
        let event = match header[4] {
            1 if body.len() >= 8 => {
                let w = u32::from_be_bytes(body[..4].try_into().unwrap());
                let h = u32::from_be_bytes(body[4..8].try_into().unwrap());
                Some(AgentEvent::Format(w, h))
            }
            2 if body.len() >= 9 => {
                let started = std::time::Instant::now();
                let frame = decoder.decode(&body[9..])?;
                let cost = FrameCost {
                    bytes: body.len() - 9,
                    keyframe: body[0] & 1 == 1,
                    decode: started.elapsed(),
                    captured_us: u64::from_be_bytes(body[1..9].try_into().unwrap()),
                    info: info.take(),
                };
                if crate::stats::enabled() {
                    record_frame(&cost, frame.is_some());
                }
                frame.map(|mut frame| {
                    frame.cost = cost;
                    AgentEvent::Frame(frame)
                })
            }
            3 if !body.is_empty() => Some(AgentEvent::Locked(body[0] == 1)),
            4 => {
                info = FrameInfo::parse(&body);
                None
            }
            6 if body.len() >= 16 => {
                let sent = u64::from_be_bytes(body[..8].try_into().unwrap());
                let theirs = u64::from_be_bytes(body[8..16].try_into().unwrap());
                Some(clock(sent, theirs, now_us()))
            }
            _ => None,
        };
        if let Some(event) = event
            && tx.blocking_send(event).is_err()
        {
            return Ok(());
        }
    }
}

/// What a PONG says: the agent read its clock at `theirs`, taken to be halfway between
/// our `sent` and `back`.
fn clock(sent: u64, theirs: u64, back: u64) -> AgentEvent {
    let midway = (sent + back) / 2;
    AgentEvent::Clock {
        offset_us: theirs as i64 - midway as i64,
        rtt_us: back.saturating_sub(sent),
    }
}

/// Microseconds since the Unix epoch, by this machine's clock.
pub fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(crate::stats::micros)
        .unwrap_or(0)
}

/// An `agent_frame` stats record.
fn record_frame(cost: &FrameCost, decoded: bool) {
    let mut fields = serde_json::json!({
        "bytes": cost.bytes,
        "key": cost.keyframe,
        "decode_us": crate::stats::micros(cost.decode),
        "decoded": decoded,
        // From capture on the Mac to decoded here. Two clocks, so only as good as
        // their agreement.
        "age_us": now_us().saturating_sub(cost.captured_us),
    });
    if let Some(info) = &cost.info {
        fields["waited_us"] = info.waited_us.into();
        fields["encode_us"] = info.encode_us.into();
        fields["scale"] = info.scale.into();
        fields["rects"] = serde_json::to_value(&info.rects).unwrap_or_default();
    }
    crate::stats::record("agent_frame", fields);
}

// --- VideoToolbox -------------------------------------------------------------------

type OSStatus = i32;
type CFTypeRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

type OutputCallback = extern "C" fn(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    flags: u32,
    image: *mut c_void,
    pts: CMTime,
    duration: CMTime,
);

#[repr(C)]
struct OutputCallbackRecord {
    callback: OutputCallback,
    refcon: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorNull: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(alloc: CFTypeRef, kind: isize, value: *const c_void) -> CFTypeRef;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        alloc: CFTypeRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_length: i32,
        out: *mut CFTypeRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        alloc: CFTypeRef,
        memory: *mut c_void,
        length: usize,
        block_allocator: CFTypeRef,
        custom_source: *const c_void,
        offset: usize,
        data_length: usize,
        flags: u32,
        out: *mut CFTypeRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        alloc: CFTypeRef,
        data: CFTypeRef,
        format: CFTypeRef,
        samples: isize,
        timings: isize,
        timing: *const c_void,
        sizes_count: isize,
        sizes: *const usize,
        out: *mut CFTypeRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTDecompressionSessionCreate(
        alloc: CFTypeRef,
        format: CFTypeRef,
        decoder_spec: CFTypeRef,
        image_attributes: CFTypeRef,
        callback: *const OutputCallbackRecord,
        out: *mut CFTypeRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: CFTypeRef,
        sample: CFTypeRef,
        flags: u32,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: CFTypeRef);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
    fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: *mut c_void) -> *const u8;
    fn CVPixelBufferGetBytesPerRow(buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetWidth(buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(buffer: *mut c_void) -> usize;
}

const BGRA: i32 = 0x4247_5241; // 'BGRA'
const NUMBER_SINT32: isize = 3;
const LOCK_READ_ONLY: u64 = 1;

/// Copies a decoded picture out of its pixel buffer, into the slot `refcon` points at.
extern "C" fn on_decoded(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: OSStatus,
    _flags: u32,
    image: *mut c_void,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image.is_null() {
        return;
    }
    // SAFETY: `refcon` is the decoder's boxed slot, alive for the session's life and
    // only touched here, during a synchronous decode on the decoder's own thread; `image`
    // is a CVPixelBuffer valid for the call.
    unsafe {
        let slot = &mut *(refcon as *mut Option<Frame>);
        if CVPixelBufferLockBaseAddress(image, LOCK_READ_ONLY) != 0 {
            return;
        }
        let width = CVPixelBufferGetWidth(image);
        let height = CVPixelBufferGetHeight(image);
        let stride = CVPixelBufferGetBytesPerRow(image);
        let base = CVPixelBufferGetBaseAddress(image);
        if !base.is_null() && stride >= width * 4 {
            let mut bgra = Vec::with_capacity(width * height * 4);
            for row in 0..height {
                bgra.extend_from_slice(std::slice::from_raw_parts(
                    base.add(row * stride),
                    width * 4,
                ));
            }
            *slot = Some(Frame {
                width: width as u32,
                height: height as u32,
                bgra,
                cost: FrameCost::default(),
            });
        }
        CVPixelBufferUnlockBaseAddress(image, LOCK_READ_ONLY);
    }
}

/// H.264 in Annex B, decoded to BGRA by the hardware decoder.
struct H264Decoder {
    sps: Vec<u8>,
    pps: Vec<u8>,
    format: CFTypeRef,
    session: CFTypeRef,
    slot: Box<Option<Frame>>,
}

// SAFETY: the CoreMedia and VideoToolbox objects are used from one thread at a time.
unsafe impl Send for H264Decoder {}

impl H264Decoder {
    fn new() -> Self {
        Self {
            sps: Vec::new(),
            pps: Vec::new(),
            format: std::ptr::null(),
            session: std::ptr::null(),
            slot: Box::new(None),
        }
    }

    /// Decode one access unit, returning its picture if it made one.
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<Frame>> {
        let mut avcc = Vec::with_capacity(annex_b.len() + 16);
        let (mut sps, mut pps) = (None, None);
        for nal in nal_units(annex_b) {
            match nal.first().map(|b| b & 0x1f) {
                Some(7) => sps = Some(nal),
                Some(8) => pps = Some(nal),
                Some(9) | None => {}
                Some(_) => {
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && (sps != self.sps.as_slice() || pps != self.pps.as_slice() || self.session.is_null())
        {
            self.sps = sps.to_vec();
            self.pps = pps.to_vec();
            self.open()?;
        }
        if self.session.is_null() || avcc.is_empty() {
            return Ok(None);
        }
        // SAFETY: `avcc` outlives the block and sample buffers, which are released before
        // it is; the decode is synchronous (no flags), so it is done with them on return.
        unsafe {
            let mut block: CFTypeRef = std::ptr::null();
            let status = CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                avcc.as_mut_ptr() as *mut c_void,
                avcc.len(),
                kCFAllocatorNull,
                std::ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block,
            );
            if status != 0 {
                bail!("CMBlockBufferCreateWithMemoryBlock failed: {status}");
            }
            let size = avcc.len();
            let mut sample: CFTypeRef = std::ptr::null();
            let status = CMSampleBufferCreateReady(
                std::ptr::null(),
                block,
                self.format,
                1,
                0,
                std::ptr::null(),
                1,
                &size,
                &mut sample,
            );
            if status != 0 {
                CFRelease(block);
                bail!("CMSampleBufferCreateReady failed: {status}");
            }
            let mut info = 0u32;
            let status = VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                0,
                std::ptr::null_mut(),
                &mut info,
            );
            CFRelease(sample);
            CFRelease(block);
            if status != 0 {
                tracing::warn!("a frame did not decode: {status}");
                return Ok(None);
            }
        }
        Ok(self.slot.take())
    }

    /// (Re)create the session for the parameter sets in hand.
    fn open(&mut self) -> Result<()> {
        self.close();
        // SAFETY: plain CoreMedia and VideoToolbox calls; every object created here is
        // released in `close`, and the callback's refcon is the boxed slot, which does
        // not move while the session lives.
        unsafe {
            let pointers = [self.sps.as_ptr(), self.pps.as_ptr()];
            let sizes = [self.sps.len(), self.pps.len()];
            let mut format: CFTypeRef = std::ptr::null();
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                std::ptr::null(),
                2,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut format,
            );
            if status != 0 {
                bail!("the agent's parameter sets did not parse: {status}");
            }
            self.format = format;

            let bgra = BGRA;
            let number = CFNumberCreate(
                std::ptr::null(),
                NUMBER_SINT32,
                &bgra as *const i32 as *const c_void,
            );
            let keys = [kCVPixelBufferPixelFormatTypeKey];
            let values = [number];
            let attributes = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            CFRelease(number);
            let record = OutputCallbackRecord {
                callback: on_decoded,
                refcon: &mut *self.slot as *mut Option<Frame> as *mut c_void,
            };
            let mut session: CFTypeRef = std::ptr::null();
            let status = VTDecompressionSessionCreate(
                std::ptr::null(),
                format,
                std::ptr::null(),
                attributes,
                &record,
                &mut session,
            );
            CFRelease(attributes);
            if status != 0 {
                bail!("VTDecompressionSessionCreate failed: {status}");
            }
            self.session = session;
        }
        Ok(())
    }

    fn close(&mut self) {
        // SAFETY: each is either null or an object this decoder created and owns.
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
                self.session = std::ptr::null();
            }
            if !self.format.is_null() {
                CFRelease(self.format);
                self.format = std::ptr::null();
            }
        }
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        self.close();
    }
}

/// The NAL units of an Annex B stream, without their start codes.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // Back over the start code, and the zero of a four-byte one.
            let mut e = s - 3;
            if e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |(s, e)| &data[s..e.max(s)])
        .filter(|nal| !nal.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_splits_on_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let nals: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(
            nals,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]
        );
    }

    #[test]
    fn a_pong_puts_the_macs_reading_halfway_through_the_round_trip() {
        match clock(1_000_000, 1_004_000 - 23_500, 1_008_000) {
            AgentEvent::Clock { offset_us, rtt_us } => {
                assert_eq!(offset_us, -23_500);
                assert_eq!(rtt_us, 8_000);
            }
            other => panic!("expected a clock, got {other:?}"),
        }
    }

    #[test]
    fn an_info_message_gives_times_scale_and_changed_rectangles() {
        let mut body = Vec::new();
        body.extend_from_slice(&1_700_000_000_000_000u64.to_be_bytes());
        body.extend_from_slice(&1_500u32.to_be_bytes());
        body.extend_from_slice(&2_250u32.to_be_bytes());
        body.extend_from_slice(&200u16.to_be_bytes());
        body.extend_from_slice(&2u16.to_be_bytes());
        for v in [10u16, 20, 30, 40, 0, 0, 824, 1040] {
            body.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(
            FrameInfo::parse(&body),
            Some(FrameInfo {
                waited_us: 1_500,
                encode_us: 2_250,
                scale: 2.0,
                rects: vec![[10, 20, 30, 40], [0, 0, 824, 1040]],
            })
        );
        // A message cut short is not misread.
        assert_eq!(FrameInfo::parse(&body[..body.len() - 1]), None);
    }
}
