//! macOS Screen Sharing end to end against a fake Mac.
//!
//! The fake server follows DeskVNC's (`crates/vnc-core/tests/apple_screen_sharing.rs`,
//! commit 2a7db56, MIT OR Apache-2.0, Copyright (c) 2026 Godwin Sam Josh), which
//! was written from the protocol description alone: its SRP side uses the server's
//! own equations (`B = kv + g^b`, `S = (A v^u)^b`) in plain `BigUint` arithmetic,
//! and its record layer is a second implementation of the AES-CBC framing. A
//! client that agrees with it has had every formula checked from the other side.
//! What a real Mac does that this cannot show is settled by the live run against
//! a Mac mini on macOS 15.6.

use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use num_bigint_dig::BigUint;
use rand::Rng;
use rsa::pkcs8::EncodePublicKey;
use rsa::{Pkcs1v15Encrypt, PrivateKey};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

use super::srp::{GROUP_4096_G, GROUP_4096_HEX, identity_record, key_request};
use super::wire;
use crate::remote::Rect;
use crate::rfb::{
    AppleAccount, PixelFormat, VncClient, VncConnector, VncEncoding, VncError, VncEvent, X11Event,
};

const USER: &str = "tester";
const PASSWORD: &str = "correct horse battery";
const OPTIONS: &[u8] =
    b"mda=SHA-512,replay_detection,conf+int=ChaCha20-Poly1305,kdf=SALTED-SHA512-PBKDF2";
const ITERATIONS: u64 = 1000;
const WIDTH: u16 = 64;
const HEIGHT: u16 = 48;

/// One host key for every test: generating a 2048-bit key is the slow part.
fn host_key() -> &'static PrivateKey {
    static KEY: OnceLock<PrivateKey> = OnceLock::new();
    KEY.get_or_init(|| PrivateKey::new(&mut rand::rng(), 2048).unwrap())
}

fn host_key_fingerprint() -> String {
    let spki = host_key().to_public_key().to_public_key_der().unwrap();
    super::fingerprint_of(spki.as_bytes())
}

// ---------------------------------------------------------------------------
// The fake server's own SRP, written from the server's side
// ---------------------------------------------------------------------------

fn h512(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().to_vec()
}

fn pad512(v: &BigUint) -> Vec<u8> {
    let b = v.to_bytes_be();
    let mut out = vec![0u8; 512 - b.len()];
    out.extend_from_slice(&b);
    out
}

struct ServerSrp {
    n: BigUint,
    g: BigUint,
    salt: Vec<u8>,
    v: BigUint,
    b: BigUint,
    b_pub: BigUint,
}

impl ServerSrp {
    fn new(password: &str) -> Self {
        let n = BigUint::parse_bytes(GROUP_4096_HEX.as_bytes(), 16).unwrap();
        let g = BigUint::from(GROUP_4096_G);
        let mut salt = vec![0u8; 32];
        rand::rng().fill_bytes(&mut salt);
        let mut derived = [0u8; 128];
        pbkdf2::pbkdf2_hmac::<Sha512>(password.as_bytes(), &salt, ITERATIONS as u32, &mut derived);
        let inner = h512(&[b":", &derived]);
        let x = BigUint::from_bytes_be(&h512(&[&salt, &inner]));
        let v = g.modpow(&x, &n);
        let k = BigUint::from_bytes_be(&h512(&[&pad512(&n), &pad512(&g)]));
        let mut b_bytes = [0u8; 64];
        rand::rng().fill_bytes(&mut b_bytes);
        let b = BigUint::from_bytes_be(&b_bytes);
        let b_pub = (k * &v + g.modpow(&b, &n)) % &n;
        Self {
            n,
            g,
            salt,
            v,
            b,
            b_pub,
        }
    }

    fn challenge(&self) -> Vec<u8> {
        let mut p = vec![0u8];
        let n = self.n.to_bytes_be();
        p.extend_from_slice(&(n.len() as u16).to_be_bytes());
        p.extend_from_slice(&n);
        p.extend_from_slice(&1u16.to_be_bytes());
        p.push(GROUP_4096_G as u8);
        p.push(self.salt.len() as u8);
        p.extend_from_slice(&self.salt);
        p.extend_from_slice(&512u16.to_be_bytes());
        p.extend_from_slice(&pad512(&self.b_pub));
        p.extend_from_slice(&ITERATIONS.to_be_bytes());
        p.extend_from_slice(&(OPTIONS.len() as u16).to_be_bytes());
        p.extend_from_slice(OPTIONS);
        p
    }

    /// Check the client's M1 and return `(M2, K)`, or `None` if it is wrong.
    fn verify(&self, a_pub: &[u8], m1: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let a = BigUint::from_bytes_be(a_pub);
        let u = BigUint::from_bytes_be(&h512(&[&pad512(&a), &pad512(&self.b_pub)]));
        let s = (a * self.v.modpow(&u, &self.n)).modpow(&self.b, &self.n);
        let key = h512(&[&pad512(&s)]);
        let hn = h512(&[&self.n.to_bytes_be()]);
        let hg = h512(&[&pad512(&self.g)]);
        let xor: Vec<u8> = hn.iter().zip(&hg).map(|(x, y)| x ^ y).collect();
        let expected = h512(&[
            &xor,
            &h512(&[b""]),
            &self.salt,
            a_pub,
            &pad512(&self.b_pub),
            &key,
        ]);
        if expected != m1 {
            return None;
        }
        let m2 = h512(&[a_pub, m1, &key]);
        Some((m2, key))
    }
}

/// A type 33 server SRP message: `u32 total, u16 0, u16 2, u16 len`, then
/// `u32 len, payload`.
fn server_frame_33(payload: &[u8]) -> Vec<u8> {
    let mut buffer = (payload.len() as u32).to_be_bytes().to_vec();
    buffer.extend_from_slice(payload);
    let mut f = ((6 + buffer.len()) as u32).to_be_bytes().to_vec();
    f.extend_from_slice(&[0, 0, 0, 2]);
    f.extend_from_slice(&(buffer.len() as u16).to_be_bytes());
    f.extend_from_slice(&buffer);
    f
}

fn server_proof_payload(m2: &[u8]) -> Vec<u8> {
    let mut p = vec![m2.len() as u8];
    p.extend_from_slice(m2);
    p.push(16);
    p.extend_from_slice(&[0x5a; 16]);
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p
}

// ---------------------------------------------------------------------------
// The fake server's own record layer
// ---------------------------------------------------------------------------

struct Dir {
    key: [u8; 16],
    chain: [u8; 16],
    seq: u32,
}

impl Dir {
    fn new(key: [u8; 16], iv: [u8; 16], seq: u32) -> Self {
        Self {
            key,
            chain: iv,
            seq,
        }
    }

    fn seal(&mut self, body: &[u8]) -> Vec<u8> {
        let mut plain = (body.len() as u16).to_be_bytes().to_vec();
        plain.extend_from_slice(body);
        while !(plain.len() + 20).is_multiple_of(16) {
            plain.push(0xA5);
        }
        let mut h = Sha1::new();
        h.update(self.seq.to_be_bytes());
        h.update(&plain);
        plain.extend_from_slice(&h.finalize());
        self.seq += 1;
        let aes = Aes128::new((&self.key).into());
        for block in plain.as_chunks_mut::<16>().0 {
            for (b, c) in block.iter_mut().zip(self.chain) {
                *b ^= c;
            }
            aes.encrypt_block(block.into());
            self.chain = *block;
        }
        let mut out = (plain.len() as u16).to_be_bytes().to_vec();
        out.extend_from_slice(&plain);
        out
    }

    fn open(&mut self, cipher: &[u8]) -> Option<Vec<u8>> {
        let aes = Aes128::new((&self.key).into());
        let mut plain = cipher.to_vec();
        let mut chain = self.chain;
        for block in plain.as_chunks_mut::<16>().0 {
            let saved = *block;
            aes.decrypt_block(block.into());
            for (b, c) in block.iter_mut().zip(chain) {
                *b ^= c;
            }
            chain = saved;
        }
        let split = plain.len() - 20;
        let mut h = Sha1::new();
        h.update(self.seq.to_be_bytes());
        h.update(&plain[..split]);
        if h.finalize()[..] != plain[split..] {
            return None;
        }
        let len = u16::from_be_bytes([plain[0], plain[1]]) as usize;
        self.chain = chain;
        self.seq += 1;
        Some(plain[2..2 + len].to_vec())
    }
}

fn rekey_payload(wrap: &[u8; 16], generation: u32, key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let aes = Aes128::new(wrap.into());
    let mut out = generation.to_be_bytes().to_vec();
    for v in [key, iv] {
        let mut b = aes::Block::from(*v);
        aes.encrypt_block(&mut b);
        out.extend_from_slice(&b);
    }
    out
}

type RectBytes = (u16, u16, u16, u16, i32, Vec<u8>);

fn fbu(rects: &[RectBytes]) -> Vec<u8> {
    let mut m = vec![0, 0];
    m.extend_from_slice(&(rects.len() as u16).to_be_bytes());
    for (x, y, w, h, enc, body) in rects {
        for v in [x, y, w, h] {
            m.extend_from_slice(&v.to_be_bytes());
        }
        m.extend_from_slice(&enc.to_be_bytes());
        m.extend_from_slice(body);
    }
    m
}

fn zlib_flushed(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.flush().unwrap();
    e.get_ref().clone()
}

fn clipboard_message(text: &str) -> Vec<u8> {
    let kind = b"public.utf8-plain-text";
    let mut inner = 1u32.to_be_bytes().to_vec();
    inner.extend_from_slice(&(kind.len() as u32).to_be_bytes());
    inner.extend_from_slice(kind);
    inner.extend_from_slice(&0u32.to_be_bytes());
    inner.extend_from_slice(&0u32.to_be_bytes());
    inner.extend_from_slice(&(text.len() as u32).to_be_bytes());
    inner.extend_from_slice(text.as_bytes());
    let z = zlib_flushed(&inner);
    let mut m = vec![0x1f, 0, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(&(inner.len() as u32).to_be_bytes());
    m.extend_from_slice(&(z.len() as u32).to_be_bytes());
    m.extend_from_slice(&z);
    m
}

fn cursor_rect() -> RectBytes {
    // 2x2, hotspot (1, 1): BGRA then the alpha plane.
    let mut raw = Vec::new();
    for _ in 0..4 {
        raw.extend_from_slice(&[0, 0, 255, 0]);
    }
    raw.extend_from_slice(&[255, 255, 0, 0]);
    let mut body = 1000u32.to_be_bytes().to_vec();
    let z = {
        use std::io::Write;
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&raw).unwrap();
        e.finish().unwrap()
    };
    body.extend_from_slice(&(z.len() as u32).to_be_bytes());
    body.extend_from_slice(&z);
    (1, 1, 2, 2, wire::encoding::CURSOR, body)
}

// ---------------------------------------------------------------------------
// A client stream that remembers where its writes started and ended
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct WriteLog(Arc<Mutex<Vec<Vec<u8>>>>);

struct Recorded {
    inner: DuplexStream,
    log: WriteLog,
}

impl AsyncRead for Recorded {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Recorded {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            self.log.0.lock().unwrap().push(buf[..*n].to_vec());
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// The fake Mac
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Seen {
    client_banner: Vec<u8>,
    identity: Option<Vec<u8>>,
    client_init: Option<u8>,
    /// Decrypted client records, in order.
    records: Vec<Vec<u8>>,
    auth_failed: bool,
    finished: bool,
    /// Expect a SetDisplayConfiguration at the end, and answer it.
    resize: bool,
    /// The size a SetDisplayConfiguration asked for, in pixels and points.
    display_request: Option<((u32, u32), (u32, u32))>,
    /// The size the session put the display back to as it closed.
    restored: Option<(u32, u32)>,
}

async fn read_n(s: &mut DuplexStream, n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).await.unwrap();
    b
}

async fn read_record(s: &mut DuplexStream) -> Option<Vec<u8>> {
    let mut len = [0u8; 2];
    s.read_exact(&mut len).await.ok()?;
    let mut c = vec![0u8; u16::from_be_bytes(len) as usize];
    s.read_exact(&mut c).await.ok()?;
    Some(c)
}

/// Read client records until `want` says one is the one waited for.
async fn read_until(
    s: &mut DuplexStream,
    rx: &mut Dir,
    seen: &Arc<Mutex<Seen>>,
    want: impl Fn(&[u8]) -> bool,
) -> Vec<u8> {
    loop {
        let c = read_record(s).await.expect("the client hung up");
        let body = rx.open(&c).expect("client record verifies");
        seen.lock().unwrap().records.push(body.clone());
        if want(&body) {
            return body;
        }
    }
}

fn is_request(body: &[u8], incremental: u8) -> bool {
    body.len() == 10 && body[0] == 3 && body[1] == incremental
}

/// Serve one type 33 session as a Mac does, up to and including a rekey inside
/// the record layer, a zlib rectangle under the new key, and a clipboard.
async fn serve(mut s: DuplexStream, password: &'static str, seen: Arc<Mutex<Seen>>) {
    s.write_all(b"RFB 003.889\n").await.unwrap();
    seen.lock().unwrap().client_banner = read_n(&mut s, 12).await;
    // What a Mac mini on macOS 15.6 offers.
    s.write_all(&[4, 30, 33, 36, 35]).await.unwrap();
    let first = read_n(&mut s, 1 + 14).await;
    assert_eq!(first[0], 33, "type 33 chosen");
    assert_eq!(&first[1..], &key_request()[..]);

    let key = host_key();
    let spki = key.to_public_key().to_public_key_der().unwrap();
    let der = spki.as_bytes();
    let mut reply = ((der.len() + 7) as u32).to_be_bytes().to_vec();
    reply.extend_from_slice(&[0, 1, 0, 0]);
    reply.extend_from_slice(&(der.len() as u16).to_be_bytes());
    reply.extend_from_slice(der);
    reply.push(0);
    s.write_all(&reply).await.unwrap();

    // Packet 1, or the client hanging up because it does not trust the key.
    let mut p1 = vec![0u8; 654];
    if s.read_exact(&mut p1).await.is_err() {
        seen.lock().unwrap().finished = true;
        return;
    }
    assert_eq!(&p1[..4], &650u32.to_be_bytes());
    let identity = key.decrypt(Pkcs1v15Encrypt, &p1[14..14 + 256]).unwrap();
    seen.lock().unwrap().identity = Some(identity);

    let srp = ServerSrp::new(password);
    s.write_all(&server_frame_33(&srp.challenge()))
        .await
        .unwrap();

    let head = read_n(&mut s, 4).await;
    let total = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
    let body = read_n(&mut s, total).await;
    let inner_len = u16::from_be_bytes([body[12], body[13]]) as usize;
    let inner = body[14..14 + inner_len].to_vec();
    let a_pub = inner[2..514].to_vec();
    let m1 = inner[515..579].to_vec();

    let Some((m2, session_key)) = srp.verify(&a_pub, &m1) else {
        // Refused the way a real Mac does it under type 33.
        seen.lock().unwrap().auth_failed = true;
        let mut r = vec![0, 0, 0, 6, 0, 0, 0, 2, 0, 0];
        r.extend_from_slice(&1u32.to_be_bytes());
        s.write_all(&r).await.unwrap();
        return;
    };
    s.write_all(&server_frame_33(&server_proof_payload(&m2)))
        .await
        .unwrap();
    s.write_all(&0u32.to_be_bytes()).await.unwrap();

    seen.lock().unwrap().client_init = Some(read_n(&mut s, 1).await[0]);
    let mut si = WIDTH.to_be_bytes().to_vec();
    si.extend_from_slice(&HEIGHT.to_be_bytes());
    si.extend_from_slice(&<PixelFormat as Into<Vec<u8>>>::into(PixelFormat::bgra()));
    let name = b"Fake Mac";
    si.extend_from_slice(&(name.len() as u32).to_be_bytes());
    si.extend_from_slice(name);
    s.write_all(&si).await.unwrap();

    // The cleartext prelude, ViewerInfo read at its fixed native size.
    let prelude = read_n(&mut s, 66 + 12 + 4 + 8).await;
    assert_eq!(&prelude[..66], &wire::viewer_info()[..]);
    assert_eq!(&prelude[66..78], &wire::set_encryption_start());
    assert_eq!(&prelude[78..82], &wire::set_mode(true));
    assert_eq!(&prelude[82..], &wire::set_encryption_finish());

    let wrap: [u8; 16] = Sha256::digest(&session_key)[..16].try_into().unwrap();
    let (key1, iv1) = ([0x11u8; 16], [0x22u8; 16]);
    s.write_all(&fbu(&[(
        0,
        0,
        0,
        0,
        wire::encoding::REKEY,
        rekey_payload(&wrap, 1, &key1, &iv1),
    )]))
    .await
    .unwrap();
    let mut tx = Dir::new(key1, iv1, 0);
    let mut rx = Dir::new(key1, iv1, 0);

    // The opening, each message its own record, ending with AutoPasteboard.
    read_until(&mut s, &mut rx, &seen, |b| b[0] == 0x15).await;

    // Like a real Mac: announce the desktop, and answer only a full request
    // that comes after the announcement.
    s.write_all(&tx.seal(&fbu(&[(0, 0, WIDTH, HEIGHT, -223, Vec::new())])))
        .await
        .unwrap();
    read_until(&mut s, &mut rx, &seen, |b| is_request(b, 0)).await;
    read_until(&mut s, &mut rx, &seen, |b| b[0] == 0x09).await;

    // The whole screen, red, and the cursor.
    let red = [0u8, 0, 255, 0].repeat(WIDTH as usize * HEIGHT as usize);
    s.write_all(&tx.seal(&fbu(&[(0, 0, WIDTH, HEIGHT, 0, red), cursor_rect()])))
        .await
        .unwrap();

    // A rekey inside the record layer. Everything after it, both ways, is
    // under the new key, with the counters carrying on.
    let (key2, iv2) = ([0x33u8; 16], [0x44u8; 16]);
    s.write_all(&tx.seal(&fbu(&[(
        0,
        0,
        0,
        0,
        wire::encoding::REKEY,
        rekey_payload(&key1, 2, &key2, &iv2),
    )])))
    .await
    .unwrap();
    tx = Dir::new(key2, iv2, tx.seq);
    rx = Dir::new(key2, iv2, rx.seq);

    // A zlib rectangle, green, at (8, 8), then the clipboard.
    let green = [0u8, 255, 0, 0].repeat(4);
    let mut z = zlib_flushed(&green);
    let mut zbody = (z.len() as u32).to_be_bytes().to_vec();
    zbody.append(&mut z);
    s.write_all(&tx.seal(&fbu(&[(8, 8, 2, 2, 6, zbody)])))
        .await
        .unwrap();
    s.write_all(&tx.seal(&clipboard_message("from the Mac")))
        .await
        .unwrap();

    // The client's answer to all that comes under the new key: an
    // incremental request, a pointer move and its own clipboard.
    read_until(&mut s, &mut rx, &seen, |b| is_request(b, 1)).await;
    read_until(&mut s, &mut rx, &seen, |b| b[0] == 5).await;
    read_until(&mut s, &mut rx, &seen, |b| b[0] == 0x1f).await;

    let resize = seen.lock().unwrap().resize;
    if resize {
        // A virtual display of the size asked for replaces the main one, as on
        // macOS 15.6, and the Mac says so with a desktop size.
        let m = read_until(&mut s, &mut rx, &seen, |b| b[0] == 0x1d).await;
        let word = |o: usize| u32::from_be_bytes(m[o..o + 4].try_into().unwrap());
        let (pixels, points) = ((word(168), word(172)), (word(176), word(180)));
        seen.lock().unwrap().display_request = Some((pixels, points));
        let size = fbu(&[(0, 0, pixels.0 as u16, pixels.1 as u16, -223, Vec::new())]);
        s.write_all(&tx.seal(&size)).await.unwrap();
        read_until(&mut s, &mut rx, &seen, |b| is_request(b, 0)).await;

        // Closing puts the display back to the size the session found.
        let m = read_until(&mut s, &mut rx, &seen, |b| b[0] == 0x1d).await;
        let word = |o: usize| u32::from_be_bytes(m[o..o + 4].try_into().unwrap());
        seen.lock().unwrap().restored = Some((word(168), word(172)));
        let size = fbu(&[(0, 0, word(168) as u16, word(172) as u16, -223, Vec::new())]);
        s.write_all(&tx.seal(&size)).await.unwrap();
    }
    seen.lock().unwrap().finished = true;
}

/// Connect a client to a fake Mac over an in-memory pipe.
async fn connect(
    password: Option<&'static str>,
    pin: Option<String>,
    log: WriteLog,
) -> (
    Result<VncClient, VncError>,
    Arc<Mutex<Seen>>,
    tokio::task::JoinHandle<()>,
) {
    connect_with(password, pin, log, Seen::default()).await
}

async fn connect_with(
    password: Option<&'static str>,
    pin: Option<String>,
    log: WriteLog,
    seen: Seen,
) -> (
    Result<VncClient, VncError>,
    Arc<Mutex<Seen>>,
    tokio::task::JoinHandle<()>,
) {
    connect_home(password, pin, log, seen, None).await
}

async fn connect_home(
    password: Option<&'static str>,
    pin: Option<String>,
    log: WriteLog,
    seen: Seen,
    home_size: Option<(u16, u16)>,
) -> (
    Result<VncClient, VncError>,
    Arc<Mutex<Seen>>,
    tokio::task::JoinHandle<()>,
) {
    // Generating the key is CPU work; keep it off the runtime's threads.
    tokio::task::spawn_blocking(host_key).await.unwrap();
    let (client, server) = tokio::io::duplex(1 << 20);
    let seen = Arc::new(Mutex::new(seen));
    let server_seen = seen.clone();
    let mac = tokio::spawn(serve(server, password.unwrap_or(PASSWORD), server_seen));
    let stream = Recorded { inner: client, log };
    let result = async {
        VncConnector::new(stream)
            .set_auth_method(async move { password.map(String::from).ok_or(VncError::NoPassword) })
            .set_apple_account(AppleAccount {
                username: USER.into(),
                host_key_pin: pin,
                home_size,
            })
            .add_encoding(VncEncoding::Raw)
            .add_encoding(VncEncoding::CursorPseudo)
            .add_encoding(VncEncoding::ExtendedClipboardPseudo)
            .set_pixel_format(PixelFormat::bgra())
            .build()?
            .try_start()
            .await?
            .finish()
    }
    .await;
    (result, seen, mac)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_host_key_stops_before_the_account_is_named() {
    let log = WriteLog::default();
    let (result, seen, mac) = connect(Some(PASSWORD), None, log.clone()).await;
    match result {
        Err(VncError::HostKeyUnknown { fingerprint, bits }) => {
            assert_eq!(fingerprint, host_key_fingerprint());
            assert_eq!(bits, 2048);
        }
        Err(other) => panic!("expected an unknown host key, got {other:?}"),
        Ok(_) => panic!("expected an unknown host key, got a session"),
    }
    let _ = mac.await;
    assert!(
        seen.lock().unwrap().identity.is_none(),
        "nothing about the account was sent"
    );

    // A Mac reads the type byte and the key request from one read, and hangs
    // up when the byte comes alone.
    let writes = log.0.lock().unwrap().clone();
    let mut joined = vec![33u8];
    joined.extend_from_slice(&key_request());
    assert!(
        writes.contains(&joined),
        "type byte and key request in one write: {writes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_host_key_is_refused() {
    let (result, seen, mac) =
        connect(Some(PASSWORD), Some("AA:BB:CC".into()), WriteLog::default()).await;
    assert!(
        matches!(result, Err(VncError::HostKeyChanged { .. })),
        "{:?}",
        result.err()
    );
    let _ = mac.await;
    assert!(seen.lock().unwrap().identity.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_key_without_a_password_asks_for_one() {
    let (result, _seen, _mac) =
        connect(None, Some(host_key_fingerprint()), WriteLog::default()).await;
    assert!(
        matches!(result, Err(VncError::NoPassword)),
        "{:?}",
        result.err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_is_an_auth_failure() {
    // The fake Mac's account has PASSWORD; the client offers another.
    let (client, server) = tokio::io::duplex(1 << 20);
    tokio::task::spawn_blocking(host_key).await.unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mac = tokio::spawn(serve(server, PASSWORD, seen.clone()));
    let result = async {
        VncConnector::new(client)
            .set_auth_method(async { Ok("wrong".to_string()) })
            .set_apple_account(AppleAccount {
                username: USER.into(),
                host_key_pin: Some(host_key_fingerprint()),
                home_size: None,
            })
            .add_encoding(VncEncoding::Raw)
            .build()?
            .try_start()
            .await?
            .finish()
    }
    .await;
    assert!(
        matches!(result, Err(VncError::AuthFailed(_))),
        "{:?}",
        result.err()
    );
    let _ = mac.await;
    assert!(seen.lock().unwrap().auth_failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_type_33_session_end_to_end() {
    let (result, seen, mac) = connect(
        Some(PASSWORD),
        Some(host_key_fingerprint()),
        WriteLog::default(),
    )
    .await;
    let client = result.expect("the login and the session start succeed");
    assert!(client.is_apple().await);

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.client_banner, b"RFB 003.008\n", "a Mac wants 3.8 back");
        assert_eq!(
            seen.identity.as_deref(),
            Some(&identity_record(USER).unwrap()[..])
        );
        assert_eq!(seen.client_init, Some(wire::CLIENT_INIT_SHARED));
    }

    // Collect events until the clipboard arrives, which comes last.
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(20), client.recv_event())
            .await
            .expect("the session stalled")
            .expect("the session ended");
        let done = matches!(event, VncEvent::Text(_));
        events.push(event);
        if done {
            break;
        }
    }

    let images: Vec<(Rect, Vec<u8>)> = events
        .iter()
        .filter_map(|e| match e {
            VncEvent::RawImage(r, d) => Some((*r, d.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 2, "{events:?}");
    assert_eq!((images[0].0.width, images[0].0.height), (WIDTH, HEIGHT));
    assert!(images[0].1.chunks(4).all(|p| p[..3] == [0, 0, 255]), "red");
    // Decoded from zlib, under the second key.
    assert_eq!((images[1].0.x, images[1].0.y), (8, 8));
    assert_eq!(images[1].1, [0u8, 255, 0, 0].repeat(4), "green");

    let cursor = events.iter().find_map(|e| match e {
        VncEvent::SetCursor(r, d) => Some((*r, d.clone())),
        _ => None,
    });
    let (hot, bgra) = cursor.expect("the Apple cursor became a cursor event");
    assert_eq!((hot.x, hot.y, hot.width, hot.height), (1, 1, 2, 2));
    assert_eq!(&bgra[..4], &[0, 0, 255, 255]);
    assert_eq!(bgra[11], 0, "alpha from the plane");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, VncEvent::Text(t) if t == "from the Mac"))
    );

    // Now the client talks back, under the second key.
    client.input(X11Event::Refresh).await.unwrap();
    client
        .input(X11Event::PointerEvent(crate::remote::Pointer {
            x: 5,
            y: 6,
            buttons: 0,
        }))
        .await
        .unwrap();
    client
        .input(X11Event::CopyText("héllo".into()))
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(20), mac)
        .await
        .expect("the fake Mac finished")
        .unwrap();
    let seen = seen.lock().unwrap();
    assert!(seen.finished);

    // What the client sent, decrypted by the fake Mac's own record layer.
    let records = &seen.records;
    let first = &records[0];
    assert_eq!(first[0], 2, "SetEncodings opens the session");
    let encodings: Vec<i32> = first[4..]
        .chunks(4)
        .map(|c| i32::from_be_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(
        encodings[0],
        VncEncoding::Zlib as i32,
        "zlib first, as the native viewer"
    );
    assert!(encodings.contains(&wire::encoding::REKEY));
    assert!(is_request(&records[1], 0), "then the full request");
    assert_eq!(records[2][0], 0x09, "then AutoFrameBufferUpdate");
    assert_eq!(records[3][0], 0x15, "then AutoPasteboard");
    assert!(
        records.iter().any(|r| r[0] == 5 && r[2..6] == [0, 5, 0, 6]),
        "the pointer, unscaled with no layout"
    );
    let clip = records.iter().find(|r| r[0] == 0x1f).unwrap();
    let inflated = wire::inflate_flushed(
        &clip[16..],
        u32::from_be_bytes(clip[8..12].try_into().unwrap()) as usize,
    )
    .unwrap();
    assert_eq!(wire::clipboard_text(&inflated).as_deref(), Some("héllo"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_of_our_own_becomes_a_virtual_display() {
    let (result, seen, mac) = connect_with(
        Some(PASSWORD),
        Some(host_key_fingerprint()),
        WriteLog::default(),
        Seen {
            resize: true,
            ..Seen::default()
        },
    )
    .await;
    let client = result.expect("connected");

    // The session is told at once that it may ask for a size.
    let first = client.recv_event().await.unwrap();
    assert!(matches!(first, VncEvent::SetResolution(_)), "{first:?}");
    match client.recv_event().await.unwrap() {
        VncEvent::DesktopLayout(layout) => {
            assert_eq!(layout.reason, 0);
            assert_eq!((layout.screen.width, layout.screen.height), (WIDTH, HEIGHT));
            assert_eq!(layout.screens.len(), 1);
        }
        other => panic!("expected a layout, got {other:?}"),
    }

    // Through the same session as the main test, so the fake Mac reaches the point
    // where it takes a display request.
    loop {
        let e = tokio::time::timeout(std::time::Duration::from_secs(20), client.recv_event())
            .await
            .expect("stalled")
            .unwrap();
        if matches!(e, VncEvent::Text(_)) {
            break;
        }
    }
    client.input(X11Event::Refresh).await.unwrap();
    client
        .input(X11Event::PointerEvent(crate::remote::Pointer {
            x: 1,
            y: 1,
            buttons: 0,
        }))
        .await
        .unwrap();
    client.input(X11Event::CopyText("x".into())).await.unwrap();
    client
        .input(X11Event::SetDesktopSize {
            width: 900,
            height: 500,
            screens: Vec::new(),
        })
        .await
        .unwrap();

    // The Mac's answer becomes the reply to our request.
    let reply = loop {
        let e = tokio::time::timeout(std::time::Duration::from_secs(20), client.recv_event())
            .await
            .expect("no reply to the resize")
            .unwrap();
        if let VncEvent::DesktopLayout(layout) = e {
            break layout;
        }
    };
    // 900x500 is asked for as 896x496, what a Mac makes of it.
    assert!(reply.is_reply_to_us());
    assert_eq!(reply.status, crate::remote::ResizeStatus::Success);
    assert_eq!((reply.screen.width, reply.screen.height), (896, 496));
    assert_eq!(client.resolution().await, (896, 496));

    // Closing puts the Mac back the way the session found it, and waits to hear so.
    let started = std::time::Instant::now();
    client.close().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the Mac's answer was seen"
    );

    tokio::time::timeout(std::time::Duration::from_secs(20), mac)
        .await
        .expect("the fake Mac finished")
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.display_request, Some(((896, 496), (896, 496))));
    assert_eq!(seen.restored, Some((WIDTH as u32, HEIGHT as u32)));
    assert!(
        seen.finished,
        "the Mac's new size was followed by a full request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_never_resized_the_mac_leaves_its_display_alone() {
    // With a home size saved for the Mac, a session that only looked (fit scaling, or
    // view-only) used to put the display back on the way out, under another viewer
    // that was using it at the size it had.
    let (result, _seen, mac) = connect_home(
        Some(PASSWORD),
        Some(host_key_fingerprint()),
        WriteLog::default(),
        Seen::default(),
        Some((1920, 1080)),
    )
    .await;
    let client = result.expect("connected");
    let started = std::time::Instant::now();
    client.close().await;
    // A restore would have waited up to 2 s for the Mac to confirm it.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "close tried to put the display back"
    );
    mac.abort();
}
