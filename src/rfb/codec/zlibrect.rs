//! The Zlib encoding (6): raw pixels deflated through one zlib stream that
//! lives as long as the connection.
//!
//! ```text
//! | 4      | U32      | length of the compressed data |
//! | length | U8 array | zlib data                     |
//! ```
//!
//! Inflated, the data is exactly what a Raw rectangle of the same size would
//! carry. macOS Screen Sharing sends this by preference.

use crate::remote::Rect;
use crate::rfb::{PixelFormat, VncError, VncEvent};
use std::future::Future;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{checked_len, zeroed_vec};

pub struct Decoder {
    stream: flate2::Decompress,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            stream: flate2::Decompress::new(true),
        }
    }

    pub async fn decode<S, F, Fut>(
        &mut self,
        format: &PixelFormat,
        rect: &Rect,
        input: &mut S,
        output_func: &F,
    ) -> Result<(), VncError>
    where
        S: AsyncRead + Unpin,
        F: Fn(VncEvent) -> Fut,
        Fut: Future<Output = Result<(), VncError>>,
    {
        let compressed_len = checked_len(input.read_u32().await? as usize, "zlib rectangle")?;
        let mut compressed = zeroed_vec(compressed_len);
        input.read_exact(&mut compressed).await?;

        let bpp = format.bits_per_pixel as usize / 8;
        let want = checked_len(
            bpp * rect.width as usize * rect.height as usize,
            "zlib rectangle pixels",
        )?;
        let pixels = self.inflate(&compressed, want)?;
        output_func(VncEvent::RawImage(*rect, pixels)).await?;
        Ok(())
    }

    /// Inflate exactly `want` bytes. The stream carries on into the next
    /// rectangle, so it is flushed at the end of this one rather than finished.
    fn inflate(&mut self, mut data: &[u8], want: usize) -> Result<Vec<u8>, VncError> {
        let mut out = Vec::with_capacity(want);
        while out.len() < want {
            let in_before = self.stream.total_in();
            let out_before = out.len();
            self.stream
                .decompress_vec(data, &mut out, flate2::FlushDecompress::Sync)
                .map_err(|e| VncError::General(format!("zlib rectangle did not inflate: {e}")))?;
            let used = (self.stream.total_in() - in_before) as usize;
            data = &data[used..];
            if out.len() == out_before && used == 0 {
                break;
            }
        }
        if out.len() != want {
            return Err(VncError::General(format!(
                "zlib rectangle inflated to {} bytes, expected {want}",
                out.len()
            )));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rfb::codec::testing::{Sink, format, rect};
    use std::io::Write;

    /// What a server sends: one zlib stream across rectangles, sync-flushed at
    /// the end of each.
    struct Server(flate2::write::ZlibEncoder<Vec<u8>>);

    impl Server {
        fn new() -> Self {
            Self(flate2::write::ZlibEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            ))
        }

        fn rect(&mut self, pixels: &[u8]) -> Vec<u8> {
            self.0.write_all(pixels).unwrap();
            self.0.flush().unwrap();
            let data = std::mem::take(self.0.get_mut());
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(&data);
            out
        }
    }

    #[tokio::test]
    async fn rectangles_share_one_stream() {
        let mut server = Server::new();
        let first: Vec<u8> = (0..2 * 2 * 4).collect();
        let second: Vec<u8> = (100..100 + 2 * 2 * 4).collect();
        let mut wire = server.rect(&first);
        wire.extend(server.rect(&second));

        let mut decoder = Decoder::new();
        let mut input = &wire[..];
        for expected in [&first, &second] {
            let sink = Sink::default();
            decoder
                .decode(&format(), &rect(2, 2), &mut input, &sink.collector())
                .await
                .expect("a zlib rectangle should decode");
            let (_, data) = sink.image();
            assert_eq!(&data, expected);
        }
        assert!(input.is_empty(), "both rectangles consumed exactly");
    }

    #[tokio::test]
    async fn too_few_pixels_is_an_error_not_a_short_image() {
        let mut server = Server::new();
        let wire = server.rect(&[1, 2, 3, 4]);
        let sink = Sink::default();
        let result = Decoder::new()
            .decode(&format(), &rect(2, 2), &mut &wire[..], &sink.collector())
            .await;
        assert!(result.is_err());
    }
}
