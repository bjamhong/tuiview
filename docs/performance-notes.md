# Latency and frame rate: what limits them

A running list of where time goes in a macOS Screen Sharing session and what could be
done about it. Each idea says whether the limit is
Apple's protocol or tuiview's own code, and how to check it before working on it.

`Ctrl+A` then `c` shows tuiview's statistics while connected: frames per second, bytes
per frame, the round trip, and the server's delivery time. Use it before and after any
change.

## Measured (2026-11-12, a MacBook to a Mac mini on macOS 15.6, same home network)

- **The network is not the bottleneck.** `tailscale ping` reaches the Mac mini directly over the
  home network (`via <LAN address>:41641`) in about 5 ms, and plain ping on the LAN says
  the same.
- **A frame costs 46-61 ms**, from tuiview's request to the end of the Mac's update, as the
  status line showed. With 5 ms of network, most of it is the Mac encoding and sending the
  update, and tuiview decoding it.
- **Measured against an animation (2026-11-12, a Mac mini on macOS 15.6 over Wi-Fi, an
  824x1040 virtual display, a browser page animating at 60 fps).** Updates per second:
  - Zlib, the default: 30-36 full-window, 26-37 for a small moving square. The Mac
    re-sends about 0.35 MP per update either way, so its encoding sets the pace.
  - Asking for the next update as soon as one starts arriving: no consistent change.
  - No requests at all after the first picture, on the session's own display: nothing.
    A Mac does not push in standard mode, whoever owns the display.
  - ZRLE 27-29; Raw 7.5-9 (bandwidth: about 10 MB/s); Tight is not offered (the Mac
    falls back to Raw); Zlib with a compression-level pseudo-encoding: unchanged.
  - Apple's 16-bit ("thousands", 1002) 24-35 and 4-bit grey (1001) 36-38: no gain.
  - Apple's MVS (1011), its lossy adaptive codec: 52-57. The only public description of
    the format is GPL-3.0 code (Open Screen Sharing), so tuiview does not decode it.
  - Zoomed to 200% (a 408x520 display, enlarged by the terminal): 47-54.
  - tuiview used 7-9% CPU and Rex 20-30% at 30 fps, so neither is the limit.
  - Zlib carries about 0.74 MB/s of this animation; the network is not the limit.

- **Phone data (2026-11-12, Rex's iPhone app over Tailscale).** With the pane on the
  phone, the Rex server sent the phone about 5.8 MB/s while tuiview drew as fast as the
  Mac answered; pausing tuiview dropped it to about 2.5 KB/s, so it is all picture. Rex
  sends roughly a third of the raw RGB tuiview hands it. Capping the phone at 10 fps
  brought it to about 3 MB/s, and skipping pixels that did not change to about
  2.2 MB/s, with about 18 tiles (15% of a 1120x1976 screen) changing in every frame:
  an animated web page. Zooming the phone to 200% with the terminal doing the enlarging
  (a 552x984 Mac display for a 1127x1980-pixel pane) brought the same page to about
  0.36 MB/s.

- **tuiview-agent (2026-11-12, same Mac mini).** ScreenCaptureKit plus the hardware H.264
  encoder, over SSH: 55-57 frames a second for the full-window browser animation at
  about 0.5 Mbit/s, where Screen Sharing's Zlib gave 30-36 at about 6 Mbit/s. The lock
  screen's full-screen moving wallpaper: 31 frames a second through tuiview (the
  video's own rate) against 2.8 from Screen Sharing. tuiview used about 6% CPU, Rex's
  app 44% and its server 19%; the agent was not among the Mac mini's five busiest
  processes.

- **tuiview-agent's path on its own (2026-11-12, `--bench 8 --scene stripes`, no
  terminal).** The whole 824x1040 screen changing every frame: 52 frames a second at
  about 2 Mbit/s. Encoding takes about 8 ms a frame on the Mac and decoding 2-3 ms here.
  From capture on the Mac to a decoded picture here: 21 ms median, 54 ms at the 95th
  percentile, once corrected for the Mac's clock running 23.6 ms behind (measured over
  the stream itself, to within 3 ms). Taking a screenshot during a run stalled the video
  once for about half a second; the frames queued behind it then arrived together.
- **An idle screen sends next to nothing.** With nothing moving, the agent sent 2 frames
  in 54 seconds, and macOS reported only the menu bar's clock as changed. A stretch
  just after an unlock, before these figures existed, showed about 32 small changes a
  second whose source was not identified.

## Apple's protocol

1. **Pulled, not pushed (protocol).** A Mac keeps one update request at a time, and
   pushes nothing after AutoFrameBufferUpdate, on its real displays (DeskVNC) or on a
   virtual display the session made (measured above). Every frame costs a round trip plus
   encoding, and asking early does not overlap them.
2. **Lossless zlib only (protocol, on our path).** Of what tuiview can decode, Zlib is
   the fastest a Mac sends. Apple's MVS is about 1.7 times faster (measured above), but
   decoding it needs a description of the format that is not GPL.
3. **High Performance mode (protocol).** Apple's fast path: HEVC or H.264 video over
   SRTP/UDP at 30 or 60 fps, with virtual displays, for Apple silicon Macs on macOS 14 or
   later. This is the biggest possible win and the biggest job: media negotiation,
   SRTP, a VideoToolbox decoder, and UDP ports 5900-5902 open between the Macs. Open
   Screen Sharing implements it (GPL; read it for the protocol, don't copy it). It
   learns that a Mac offers it from an extended ServerInit, which a Mac on macOS 15.6
   does not send to tuiview's ClientInit.

## tuiview and the terminal

4. **How frames reach the terminal (implementation).** desktui measured a full 1600x832
   update at 14 ms through base64 and zlib, against 1.6 ms through shared memory (`t=s`).
   Rex supports shared memory (`--print-caps` says so), so tuiview's side of the hand-off
   is already the fast one. **Check:** the frame time in Rex against Ghostty on the same
   session.
5. **Rex's own image path (terminal).** Image data goes from the Rex server to the Rex
   app. At 30 fps of 824x1040 the server used about 20% CPU and the app about 30%, so it
   is not what holds the rate down yet. **Check:** same session, same pane size, Rex
   against Ghostty, once the Mac can send faster.
6. **Display size (both).** A pane-sized virtual display is fewer pixels than the Mac's
   own 1920x1080, so less to encode and send. A Retina (HiDPI) display would be four times the
   pixels: sharper, slower.
7. **Decode and compose on one thread (implementation).** zlib inflation, colour packing
   and tile composition run on the reader and render paths. **Check:** a profile during a
   busy screen; parallelise tile packing if it dominates.
8. **Waiting for a full picture after a resize (implementation).** Incremental requests
   are held back until the Mac's answer to a full request arrives (at most 4 s), so the
   screen pauses briefly after each resize. A Mac that answers the full request promptly
   makes this invisible; one that doesn't makes it visible.
9. **The pointer is already local.** tuiview draws the cursor itself, so pointer
   movement does not wait for frames.
