// tuiview-agent: runs on the Mac being viewed, in its login session.
//
// It captures the main display with ScreenCaptureKit, only when something on it
// changes, compresses each frame with the hardware H.264 encoder, and sends it to one
// viewer over a Unix socket in a private directory. It opens no network port: a viewer
// reaches the socket through SSH. It stops when the viewer goes.
//
//   tuiview-agent --request-permissions    ask for Screen Recording and Accessibility
//   tuiview-agent --status                 report them
//   tuiview-agent --serve SOCKET           serve one viewer on SOCKET
//   tuiview-agent --scene NAME --seconds N show a test scene for N seconds: stripes
//                                          (the whole screen changes every frame) or
//                                          square (a small part does)
//
// Started with `open` on its app bundle, so that macOS knows it as itself: a copy run
// from an SSH session would be checked as SSH.
//
// Messages are framed as a big-endian u32 length (of what follows), a u8 kind and the
// body. Agent to viewer:
//   1 FORMAT  u32 width, u32 height       a new stream; the next video is a keyframe
//   2 VIDEO   u8 flags (1 keyframe), u64 capture time in microseconds, Annex B H.264
//   3 STATE   u8: 0 capturing, 1 the screen is locked and cannot be captured
//   4 INFO    about the VIDEO that follows: u64 capture time in microseconds (as in
//             VIDEO), u32 microseconds from the screen's update to the encoder, u32
//             microseconds encoding, u16 macOS's scale factor x100, u16 count, then count
//             rectangles of u16 x, y, width, height: what macOS says changed
//   5 PICTURE a PNG of the whole display, answering SNAPSHOT; empty if it failed
//   6 PONG    u64 the PING's time, u64 this Mac's time, both microseconds since the
//             Unix epoch: with the round trip, how far apart the two clocks are
// Viewer to agent:
//   1 CONFIG  u16 frames per second, u32 bits per second, u8 flags (1: draw the
//             pointer into the picture; a viewer drawing its own leaves it clear;
//             2: no video, for a viewer that only wants pictures)
//   2 SNAPSHOT u8 flags (1: include the pointer)
//   3 PING    u64 the viewer's time in microseconds since the Unix epoch
//
// Video starts with the first CONFIG, or after a second without one.

import AppKit
import ApplicationServices
import CoreGraphics
import CoreMedia
import ImageIO
import Foundation
import ScreenCaptureKit
import VideoToolbox

let version = "0.3.0"

// MARK: - Permissions

func screenRecordingGranted() -> Bool { CGPreflightScreenCaptureAccess() }
func accessibilityGranted() -> Bool { AXIsProcessTrusted() }

func statusLine() -> String {
    "screen recording: \(screenRecordingGranted() ? "granted" : "not granted"), "
        + "accessibility: \(accessibilityGranted() ? "granted" : "not granted")"
}

func log(_ text: String) {
    FileHandle.standardError.write("tuiview-agent: \(text)\n".data(using: .utf8)!)
}

// MARK: - The socket

/// One viewer on a Unix socket. Writes from any thread go out in order.
final class Viewer {
    let fd: Int32
    private let queue = DispatchQueue(label: "dev.tuiview.agent.write")
    private(set) var closed = false

    init(fd: Int32) { self.fd = fd }

    func send(kind: UInt8, _ body: Data) {
        queue.async {
            if self.closed { return }
            var frame = Data(capacity: 5 + body.count)
            frame.append(contentsOf: withUnsafeBytes(of: UInt32(1 + body.count).bigEndian) { Array($0) })
            frame.append(kind)
            frame.append(body)
            let ok = frame.withUnsafeBytes { raw -> Bool in
                var off = 0
                while off < raw.count {
                    let n = write(self.fd, raw.baseAddress! + off, raw.count - off)
                    if n <= 0 { return false }
                    off += n
                }
                return true
            }
            if !ok {
                self.closed = true
                log("the viewer went away")
                exit(0)
            }
        }
    }

    /// Read exactly `count` bytes, or nil at the end.
    func read(_ count: Int) -> Data? {
        var data = Data(count: count)
        var off = 0
        while off < count {
            let n = data.withUnsafeMutableBytes { Darwin.read(fd, $0.baseAddress! + off, count - off) }
            if n <= 0 { return nil }
            off += n
        }
        return data
    }
}

/// Listen on `path` in a directory only this user can enter, and take one viewer: the
/// first to connect as this same user, within 30 seconds.
func acceptViewer(path: String) -> Viewer {
    let dir = (path as NSString).deletingLastPathComponent
    try? FileManager.default.createDirectory(
        atPath: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
    chmod(dir, 0o700)
    unlink(path)

    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    precondition(fd >= 0, "socket failed")
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8)
    precondition(bytes.count < MemoryLayout.size(ofValue: addr.sun_path), "socket path too long")
    withUnsafeMutableBytes(of: &addr.sun_path) { raw in
        raw.copyBytes(from: bytes)
        raw[bytes.count] = 0
    }
    let size = socklen_t(MemoryLayout<sockaddr_un>.size)
    let bound = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, size) }
    }
    precondition(bound == 0, "bind failed: \(errno)")
    chmod(path, 0o600)
    precondition(listen(fd, 1) == 0, "listen failed")

    // Give up if nobody comes.
    DispatchQueue.global().asyncAfter(deadline: .now() + 30) {
        if !accepted { log("no viewer within 30 s"); unlink(path); exit(1) }
    }
    while true {
        let client = accept(fd, nil, nil)
        if client < 0 { continue }
        var uid: uid_t = 0
        var gid: gid_t = 0
        if getpeereid(client, &uid, &gid) != 0 || uid != getuid() {
            log("refused a connection from uid \(uid)")
            close(client)
            continue
        }
        var on: Int32 = 1
        setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        accepted = true
        close(fd)
        unlink(path)
        return Viewer(fd: client)
    }
}

var accepted = false

// MARK: - Encoding

final class Encoder {
    let width: Int32
    let height: Int32
    private var session: VTCompressionSession?
    private let viewer: Viewer
    private var forceKeyframe = true

    init?(width: Int32, height: Int32, fps: Int, bitrate: Int, viewer: Viewer) {
        self.width = width
        self.height = height
        self.viewer = viewer
        let spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
        ]
        var made: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: width, height: height, codecType: kCMVideoCodecType_H264,
            encoderSpecification: spec as CFDictionary, imageBufferAttributes: nil,
            compressedDataAllocator: nil, outputCallback: nil, refcon: nil,
            compressionSessionOut: &made)
        guard status == noErr, let session = made else {
            log("encoder: VTCompressionSessionCreate failed \(status)")
            return nil
        }
        self.session = session
        let set = { (key: CFString, value: Any) in
            let s = VTSessionSetProperty(session, key: key, value: value as CFTypeRef)
            if s != noErr { log("encoder: \(key) not set (\(s))") }
        }
        set(kVTCompressionPropertyKey_RealTime, true)
        set(kVTCompressionPropertyKey_AllowFrameReordering, false)
        set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel)
        set(kVTCompressionPropertyKey_AverageBitRate, bitrate)
        set(kVTCompressionPropertyKey_ExpectedFrameRate, fps)
        set(kVTCompressionPropertyKey_MaxKeyFrameInterval, fps * 60)
        VTCompressionSessionPrepareToEncodeFrames(session)
    }

    deinit {
        if let session { VTCompressionSessionInvalidate(session) }
    }

    func encode(_ pixels: CVPixelBuffer, at time: CMTime, captured: UInt64, change: Change) {
        guard let session else { return }
        var props: CFDictionary?
        if forceKeyframe {
            props = [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
            forceKeyframe = false
        }
        let submitted = mach_absolute_time()
        VTCompressionSessionEncodeFrame(
            session, imageBuffer: pixels, presentationTimeStamp: time, duration: .invalid,
            frameProperties: props, infoFlagsOut: nil
        ) { [weak self] status, _, sample in
            guard status == noErr, let sample, let self else { return }
            let waited = change.shown > 0 && submitted > change.shown ? submitted - change.shown : 0
            self.viewer.send(kind: 4, change.info(
                captured: captured, waited: machMicros(waited),
                encoding: machMicros(mach_absolute_time() - submitted)))
            self.emit(sample, captured: captured)
        }
    }

    /// Send one encoded frame as Annex B, with the parameter sets ahead of a keyframe.
    private func emit(_ sample: CMSampleBuffer, captured: UInt64) {
        var keyframe = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
            as? [[CFString: Any]], let first = attachments.first,
            let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool, notSync
        {
            keyframe = false
        }
        let startCode: [UInt8] = [0, 0, 0, 1]
        var out = Data()
        out.append(keyframe ? 1 : 0)
        out.append(contentsOf: withUnsafeBytes(of: captured.bigEndian) { Array($0) })
        if keyframe, let format = CMSampleBufferGetFormatDescription(sample) {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format, parameterSetIndex: 0, parameterSetPointerOut: nil,
                parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format, parameterSetIndex: i, parameterSetPointerOut: &pointer,
                    parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                if let pointer {
                    out.append(contentsOf: startCode)
                    out.append(pointer, count: size)
                }
            }
        }
        guard let block = CMSampleBufferGetDataBuffer(sample) else { return }
        var length = 0
        var pointer: UnsafeMutablePointer<Int8>?
        guard CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &length,
            dataPointerOut: &pointer) == noErr, let pointer
        else { return }
        // AVCC: each NAL unit after a four-byte big-endian length.
        let raw = UnsafeRawPointer(pointer)
        var off = 0
        while off + 4 <= length {
            let nal = Int(UInt32(bigEndian: raw.loadUnaligned(fromByteOffset: off, as: UInt32.self)))
            off += 4
            if nal <= 0 || off + nal > length { break }
            out.append(contentsOf: startCode)
            out.append(raw.assumingMemoryBound(to: UInt8.self) + off, count: nal)
            off += nal
        }
        viewer.send(kind: 2, out)
    }
}

// MARK: - Capture

func microsNow() -> UInt64 { UInt64(Date().timeIntervalSince1970 * 1_000_000) }

let timebase: mach_timebase_info_data_t = {
    var info = mach_timebase_info_data_t()
    mach_timebase_info(&info)
    return info
}()

/// Mach ticks to microseconds, clamped to fit a u32.
func machMicros(_ ticks: UInt64) -> UInt32 {
    let micros = ticks * UInt64(timebase.numer) / UInt64(timebase.denom) / 1000
    return UInt32(min(micros, UInt64(UInt32.max)))
}

/// What macOS said about one captured frame: when the screen showed it, and which
/// parts changed since the last.
struct Change {
    /// Mach time of the screen update, or 0 when not given.
    var shown: UInt64 = 0
    var scale: Double = 1
    var rects: [CGRect] = []

    init(_ info: [SCStreamFrameInfo: Any]) {
        shown = (info[.displayTime] as? UInt64) ?? 0
        scale = (info[.scaleFactor] as? Double) ?? 1
        if let raw = info[.dirtyRects] as? [Any] {
            rects = raw.compactMap { ($0 as? NSDictionary).flatMap { CGRect(dictionaryRepresentation: $0) } }
        }
    }

    /// The INFO message body.
    func info(captured: UInt64, waited: UInt32, encoding: UInt32) -> Data {
        func u16(_ v: Double) -> [UInt8] {
            withUnsafeBytes(of: UInt16(max(0, min(v, 65535))).bigEndian) { Array($0) }
        }
        var body = Data()
        body.append(contentsOf: withUnsafeBytes(of: captured.bigEndian) { Array($0) })
        body.append(contentsOf: withUnsafeBytes(of: waited.bigEndian) { Array($0) })
        body.append(contentsOf: withUnsafeBytes(of: encoding.bigEndian) { Array($0) })
        body.append(contentsOf: u16((scale * 100).rounded()))
        let kept = rects.prefix(1000)
        body.append(contentsOf: u16(Double(kept.count)))
        for r in kept {
            // Outward to whole pixels, so a fractional edge is never lost.
            let x = r.minX.rounded(.down), y = r.minY.rounded(.down)
            body.append(contentsOf: u16(x) + u16(y)
                + u16(r.maxX.rounded(.up) - x) + u16(r.maxY.rounded(.up) - y))
        }
        return body
    }
}

/// The main display's size in pixels.
func mainDisplayPixels() -> (Int, Int) {
    let id = CGMainDisplayID()
    if let mode = CGDisplayCopyDisplayMode(id) { return (mode.pixelWidth, mode.pixelHeight) }
    return (CGDisplayPixelsWide(id), CGDisplayPixelsHigh(id))
}

func screenLocked() -> Bool {
    guard let info = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
    return (info["CGSSessionScreenIsLocked"] as? Bool) ?? false
}

final class Capture: NSObject, SCStreamOutput, SCStreamDelegate {
    let viewer: Viewer
    var fps = 30
    var bitrate = 8_000_000
    var cursor = true
    /// Whether the viewer wants video, or only pictures.
    var video = true
    private var stream: SCStream?
    private var encoder: Encoder?
    private var size = (0, 0)
    private var locked = false
    private var watcher: DispatchSourceTimer?
    private let frames = DispatchQueue(label: "dev.tuiview.agent.frames")

    init(viewer: Viewer) { self.viewer = viewer }

    /// Capture the main display at its current size, replacing any capture already
    /// running: a viewer resizing the display through Screen Sharing ends here.
    func restart() async {
        await stop()
        guard video else { return }
        let (w, h) = mainDisplayPixels()
        size = (w, h)
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                false, onScreenWindowsOnly: true)
            guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() })
                ?? content.displays.first
            else { log("no display to capture"); return }
            let config = SCStreamConfiguration()
            config.width = w
            config.height = h
            config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
            config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            config.showsCursor = cursor
            config.queueDepth = 4
            config.colorSpaceName = CGColorSpace.sRGB
            let filter = SCContentFilter(display: display, excludingWindows: [])
            let stream = SCStream(filter: filter, configuration: config, delegate: self)
            try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: frames)
            encoder = Encoder(width: Int32(w), height: Int32(h), fps: fps, bitrate: bitrate, viewer: viewer)
            var body = Data()
            body.append(contentsOf: withUnsafeBytes(of: UInt32(w).bigEndian) { Array($0) })
            body.append(contentsOf: withUnsafeBytes(of: UInt32(h).bigEndian) { Array($0) })
            viewer.send(kind: 1, body)
            try await stream.startCapture()
            self.stream = stream
            log("capturing \(w)x\(h) at up to \(fps) fps, \(bitrate / 1000) kbit/s")
        } catch {
            log("capture failed: \(error)")
        }
    }

    func stop() async {
        if let stream { try? await stream.stopCapture() }
        stream = nil
        encoder = nil
    }

    /// Send a lossless picture of the whole display, as a PNG.
    func snapshot(pointer: Bool) async {
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                false, onScreenWindowsOnly: true)
            guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() })
                ?? content.displays.first
            else { throw NSError(domain: "tuiview-agent", code: 1) }
            let (w, h) = mainDisplayPixels()
            let config = SCStreamConfiguration()
            config.width = w
            config.height = h
            config.showsCursor = pointer
            let filter = SCContentFilter(display: display, excludingWindows: [])
            let image = try await SCScreenshotManager.captureImage(
                contentFilter: filter, configuration: config)
            let png = NSMutableData()
            guard let out = CGImageDestinationCreateWithData(png, "public.png" as CFString, 1, nil)
            else { throw NSError(domain: "tuiview-agent", code: 2) }
            CGImageDestinationAddImage(out, image, nil)
            guard CGImageDestinationFinalize(out) else { throw NSError(domain: "tuiview-agent", code: 3) }
            viewer.send(kind: 5, png as Data)
            log("sent a \(w)x\(h) picture, \(png.length) bytes")
        } catch {
            log("picture failed: \(error)")
            viewer.send(kind: 5, Data())
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, sample.isValid,
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]], let info = attachments.first,
            let raw = info[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete,
            let pixels = CMSampleBufferGetImageBuffer(sample)
        else { return }
        encoder?.encode(
            pixels, at: CMSampleBufferGetPresentationTimeStamp(sample), captured: microsNow(),
            change: Change(info))
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        log("capture stopped: \(error)")
    }

    /// Every half second: has the display changed size, or the screen locked?
    ///
    /// A dispatch timer, not a `Timer`: the main thread is parked in `dispatchMain`,
    /// which serves the main queue but runs no run loop, so a `Timer` never fires.
    func watch() {
        let timer = DispatchSource.makeTimerSource(queue: .main)
        watcher = timer
        timer.schedule(deadline: .now() + 0.5, repeating: 0.5)
        timer.setEventHandler {
            let nowLocked = screenLocked()
            if nowLocked != self.locked {
                self.locked = nowLocked
                self.viewer.send(kind: 3, Data([nowLocked ? 1 : 0]))
                log(nowLocked ? "the screen locked" : "the screen unlocked")
            }
            let now = mainDisplayPixels()
            if now != self.size {
                log("the display is now \(now.0)x\(now.1)")
                self.size = now
                if self.video { Task { await self.restart() } }
            }
        }
        timer.resume()
    }
}

// MARK: - Test scenes

/// Draws a test scene as fast as the display refreshes.
final class SceneView: NSView {
    let name: String
    let started = Date()
    init(name: String, frame: NSRect) {
        self.name = name
        super.init(frame: frame)
    }
    required init?(coder: NSCoder) { nil }

    override func draw(_ dirty: NSRect) {
        let t = Date().timeIntervalSince(started)
        NSColor(calibratedRed: 0.125, green: 0.13, blue: 0.14, alpha: 1).setFill()
        bounds.fill()
        if name == "square" {
            let side: CGFloat = 120
            let x = (bounds.width - side) * (0.5 + 0.5 * sin(t * 2))
            let y = (bounds.height - side) * (0.5 + 0.5 * cos(t * 1.3))
            NSColor(hue: (t * 0.25).truncatingRemainder(dividingBy: 1), saturation: 0.8, brightness: 0.85, alpha: 1).setFill()
            NSRect(x: x, y: y, width: side, height: side).fill()
        } else {
            var y: CGFloat = 0
            while y < bounds.height {
                let hue = ((Double(y) + t * 240) / 360).truncatingRemainder(dividingBy: 1)
                let light = 0.55 + 0.2 * sin(Double(y) / 30 + t * 6)
                NSColor(hue: hue, saturation: 0.7, brightness: light, alpha: 1).setFill()
                NSRect(x: 0, y: y, width: bounds.width, height: 8).fill()
                y += 8
            }
        }
    }
}

/// Cover the main display with a scene for `seconds`, then quit.
func showScene(_ name: String, seconds: Double) -> Never {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let frame = NSScreen.main?.frame ?? NSRect(x: 0, y: 0, width: 800, height: 600)
    let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
    window.level = .floating
    window.isOpaque = true
    let view = SceneView(name: name, frame: frame)
    window.contentView = view
    window.orderFrontRegardless()
    Timer.scheduledTimer(withTimeInterval: 1.0 / 120, repeats: true) { _ in view.needsDisplay = true }
    Timer.scheduledTimer(withTimeInterval: seconds, repeats: false) { _ in exit(0) }
    app.run()
    exit(0)
}

// MARK: - Main

let args = CommandLine.arguments
if args.contains("--status") {
    print("tuiview-agent \(version): \(statusLine())")
    exit(0)
}
if args.contains("--request-permissions") {
    print("tuiview-agent \(version): \(statusLine())")
    if !screenRecordingGranted() { CGRequestScreenCaptureAccess() }
    if !accessibilityGranted() {
        let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary)
    }
    exit(0)
}
if let at = args.firstIndex(of: "--scene"), at + 1 < args.count {
    let seconds = args.firstIndex(of: "--seconds").flatMap { $0 + 1 < args.count ? Double(args[$0 + 1]) : nil } ?? 20
    showScene(args[at + 1], seconds: max(1, min(seconds, 600)))
}
guard let at = args.firstIndex(of: "--serve"), at + 1 < args.count else {
    print("usage: tuiview-agent --serve SOCKET | --scene stripes|square [--seconds N] | --status | --request-permissions")
    exit(2)
}
guard screenRecordingGranted() else {
    log("Screen Recording is not granted; run with --request-permissions")
    exit(1)
}

/// Set by the first CONFIG; until then the video waits.
var configured = false
let viewer = acceptViewer(path: args[at + 1])
let capture = Capture(viewer: viewer)
// The viewer may say how fast and how much; until it does, the defaults.
Thread.detachNewThread {
    while let header = viewer.read(5) {
        let length = Int(header.prefix(4).withUnsafeBytes { UInt32(bigEndian: $0.loadUnaligned(as: UInt32.self)) })
        guard length >= 1, length < 1 << 20, let body = viewer.read(length - 1) else { break }
        if header[4] == 1, body.count >= 6 {
            let fps = Int(UInt16(body[0]) << 8 | UInt16(body[1]))
            let bits = body[2..<6].reduce(0) { $0 << 8 | Int($1) }
            let flags = body.count >= 7 ? body[6] : 1
            DispatchQueue.main.async {
                configured = true
                capture.cursor = flags & 1 != 0
                capture.video = flags & 2 == 0
                capture.fps = max(1, min(fps, 120))
                capture.bitrate = max(100_000, min(bits, 100_000_000))
                Task { await capture.restart() }
            }
        } else if header[4] == 2 {
            let pointer = (body.first ?? 0) & 1 != 0
            Task { await capture.snapshot(pointer: pointer) }
        } else if header[4] == 3, body.count >= 8 {
            var pong = Data(body.prefix(8))
            pong.append(contentsOf: withUnsafeBytes(of: microsNow().bigEndian) { Array($0) })
            viewer.send(kind: 6, pong)
        }
    }
    log("the viewer went away")
    exit(0)
}
DispatchQueue.main.async { capture.watch() }
// A viewer that says nothing gets the defaults.
DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
    if !configured { Task { await capture.restart() } }
}
dispatchMain()
