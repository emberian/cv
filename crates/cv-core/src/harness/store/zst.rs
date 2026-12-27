//! Zstandard single-frame stream decoding for external compressed sources (Codex rollouts, Zed
//! and OpenClaw blobs) AND Zstandard Seekable Format multi-frame archives (`packs/`).
//!
//! External single-frame `.zst` inputs continue to decode exactly one frame (`decoder`), while
//! sealed multi-record packs write ~2 MiB independent uncompressed frames followed by a trailing
//! `0x184D2A5E` skippable seek table with 32-bit truncated XXH64 frame checksums (`SeekableWriter`,
//! `FrameIndex`, `SeekableReader`).
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Zstandard standard frame magic (`RFC 8878 §3.1.1`).
pub const ZSTD_FRAME_MAGIC: u32 = 0xFD2F_B528;
/// Skippable frame magic reserved by the Zstandard Seekable Format specification.
pub const SEEKABLE_SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
/// Footer magic ending the 9-byte Zstandard Seekable Format seek table footer.
pub const SEEKABLE_FOOTER_MAGIC: u32 = 0x8F92_EAB1;
/// Default uncompressed frame target (~2 MiB) for seekable multi-record packs.
pub const DEFAULT_SEEKABLE_FRAME_SIZE: usize = 2 * 1024 * 1024;
/// Defensive upper bound (64 MiB) on any single frame's declared uncompressed size in an
/// untrusted seek table so a forged header cannot trigger multi-GiB allocations.
pub const MAX_SEEKABLE_FRAME_SIZE: u32 = 64 * 1024 * 1024;

const SEEK_DESCRIPTOR_CHECKSUM_FLAG: u8 = 0x80;
// Zstandard Seekable Format `Seek_Table_Descriptor`:
// bit 7 (`0x80`) = Checksum_Flag, bits 6..2 (`0x7C`) = Reserved_Bits (must be 0),
// bits 1..0 (`0x03`) = Unused_Bits (must be ignored by decoders, never rejected).
const SEEK_DESCRIPTOR_RESERVED_MASK: u8 = 0x7C;
const SEEK_FOOTER_LEN: u64 = 9;
const SKIPPABLE_HEADER_LEN: u64 = 8;

/// A reader over the first zstd frame of `input`. A malformed header fails here, as ruzstd's
/// constructor did, so callers keep telling "not zstd" apart from a failure mid-stream.
#[cfg(all(feature = "zstd", not(target_family = "wasm")))]
pub(crate) fn decoder<R: Read>(input: R) -> io::Result<impl Read> {
    use std::io::BufRead;
    let mut decoded =
        io::BufReader::with_capacity(super::IO_CHUNK, zstd::stream::read::Decoder::new(input)?.single_frame());
    decoded.fill_buf()?;
    Ok(decoded)
}

#[cfg(all(feature = "zstd", target_family = "wasm"))]
pub(crate) fn decoder<R: Read>(input: R) -> io::Result<impl Read> {
    ruzstd::decoding::StreamingDecoder::new(input).map_err(io::Error::other)
}

/// A reader over every zstd frame of `input`: a file compressed in parts holds one for each. Bytes
/// after the last that are no frame are an error.
#[cfg(all(feature = "zstd", not(target_family = "wasm")))]
pub(crate) fn whole_decoder<R: Read>(input: R) -> io::Result<impl Read> {
    use std::io::BufRead;
    let mut decoded = io::BufReader::with_capacity(super::IO_CHUNK, zstd::stream::read::Decoder::new(input)?);
    decoded.fill_buf()?;
    Ok(decoded)
}

#[cfg(all(feature = "zstd", target_family = "wasm"))]
pub(crate) fn whole_decoder<R: Read>(input: R) -> io::Result<impl Read> {
    Frames::new(input)
}

#[cfg(not(feature = "zstd"))]
pub(crate) fn whole_decoder<R: Read>(input: R) -> io::Result<impl Read> {
    decoder(input)
}

/// [`whole_decoder`] where ruzstd decodes, one frame at a time.
#[cfg(all(feature = "zstd", any(test, target_family = "wasm")))]
struct Frames<R: Read>(Option<ruzstd::decoding::StreamingDecoder<io::BufReader<R>, ruzstd::decoding::FrameDecoder>>);

#[cfg(all(feature = "zstd", any(test, target_family = "wasm")))]
impl<R: Read> Frames<R> {
    fn new(input: R) -> io::Result<Self> {
        let first = ruzstd::decoding::StreamingDecoder::new(io::BufReader::new(input)).map_err(io::Error::other)?;
        Ok(Self(Some(first)))
    }
}

#[cfg(all(feature = "zstd", any(test, target_family = "wasm")))]
impl<R: Read> Read for Frames<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use std::io::BufRead;
        while let Some(frame) = &mut self.0 {
            let n = frame.read(out)?;
            if n > 0 || out.is_empty() {
                return Ok(n);
            }
            let mut input = self.0.take().expect("a frame was just read").into_inner();
            if !input.fill_buf()?.is_empty() {
                self.0 = Some(ruzstd::decoding::StreamingDecoder::new(input).map_err(io::Error::other)?);
            }
        }
        Ok(0)
    }
}

/// A disabled decoder is an explicit failed demand, never compressed bytes presented as JSONL.
#[cfg(not(feature = "zstd"))]
pub(crate) fn decoder<R: Read>(_: R) -> io::Result<std::io::Empty> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "compressed sources require the `zstd` feature",
    ))
}

/// The decoded size the first frame header of `path` declares (RFC 8878 §3.1.1.1), if any.
/// An unverified size hint only; callers must capture/check the source before trusting its data.
pub(crate) fn content_size(path: &std::path::Path) -> Option<u64> {
    let mut head = [0u8; 18];
    let mut file = std::fs::File::open(path).ok()?;
    let mut len = 0;
    while len < head.len() {
        match file.read(&mut head[len..]).ok()? {
            0 => break,
            n => len += n,
        }
    }
    frame_content_size(&head[..len])
}

pub(crate) fn frame_content_size(head: &[u8]) -> Option<u64> {
    if head.get(..4)? != ZSTD_FRAME_MAGIC.to_le_bytes() {
        return None;
    }
    let descriptor = *head.get(4)?;
    let single_segment = descriptor & 0x20 != 0;
    let at = 5 + usize::from(!single_segment) + [0, 1, 2, 4][usize::from(descriptor & 3)];
    let size = match descriptor >> 6 {
        0 if single_segment => 1,
        0 => return None,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut value = [0u8; 8];
    value[..size].copy_from_slice(head.get(at..at + size)?);
    Some(u64::from_le_bytes(value) + if size == 2 { 256 } else { 0 })
}

/// A single-frame compressed source (a `<name>.jsonl.zst` compressed in place) read by decoded
/// offset with no decoded copy. A pass over its lines decodes it forward ([`Self::decoder`]); a
/// read by position (a span resolved after its record was read, a record read again by range)
/// decodes forward to it and keeps the last [`BEHIND`] bytes for a reader that steps back within
/// them. A read before those decodes the frame again from its start; past [`RESTARTS`] of those
/// the source decodes once into a private copy ([`super::bytes::ByteSource::arena`]) and every
/// later read is served from it, so an out-of-order reader costs at most what the copy cost.
/// Decoding a single frame needs its whole history: zstd offers no seek into one.
pub(crate) struct Inflated {
    compressed: std::sync::Arc<std::fs::File>,
    dev: crate::io_admission::DeviceId,
    compressed_len: u64,
    total_len: std::sync::OnceLock<u64>,
    verified_len: AtomicU64,
    at: std::sync::Mutex<Position>,
    copy: std::sync::OnceLock<Box<super::bytes::ByteSource>>,
    #[cfg(test)]
    decoder_opens: std::sync::atomic::AtomicUsize,
}

/// Decoded bytes a read by position keeps behind its decoder: 8 MiB (64 KiB in tests), with
/// as much again before they are trimmed.
pub(crate) const BEHIND: usize = if cfg!(test) { 64 << 10 } else { 8 << 20 };

/// Reads by position that may decode an [`Inflated`] source again from its start before it is
/// decoded once into a private copy.
pub(crate) const RESTARTS: u32 = 8;

/// Where a read by position has decoded to: the decoder, the offset just past what it gave, and
/// the last bytes it gave (`behind` ends at `end`).
#[derive(Default)]
struct Position {
    decoder: Option<Box<dyn Read + Send>>,
    end: u64,
    behind: Vec<u8>,
    restarts: u32,
    eof: bool,
}

/// A captured source's compressed bytes, read by position from its own descriptor.
struct Compressed {
    file: std::sync::Arc<std::fs::File>,
    dev: crate::io_admission::DeviceId,
    at: u64,
    end: u64,
}

impl Read for Compressed {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = (self.end - self.at).min(out.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let n = super::bytes::read_at_dev(&self.file, self.dev, &mut out[..n], self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}

impl std::fmt::Debug for Inflated {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Inflated")
            .field("compressed_len", &self.compressed_len)
            .field("len", &self.total_len.get())
            .finish_non_exhaustive()
    }
}

impl Inflated {
    /// The first `compressed_len` bytes of `file` (a captured source's descriptor, `path` naming
    /// it in errors) as the frames they hold. Frame headers are walked without decompressing so
    /// trailing garbage fails here and frames that declare their content size set `total_len`
    /// upfront; frames without a declared size leave `total_len` lazy until EOF or an explicit
    /// length demand, reusing the decoder already opened here for the first forward pass.
    pub(crate) fn open(file: &std::fs::File, compressed_len: u64, path: &std::path::Path) -> anyhow::Result<Self> {
        let compressed = std::sync::Arc::new(file.try_clone()?);
        let dev = super::bytes::file_dev(&compressed)?;
        let source = Self {
            compressed,
            dev,
            compressed_len,
            total_len: std::sync::OnceLock::new(),
            verified_len: AtomicU64::new(0),
            at: std::sync::Mutex::default(),
            copy: std::sync::OnceLock::new(),
            #[cfg(test)]
            decoder_opens: std::sync::atomic::AtomicUsize::new(0),
        };
        let decoder = source
            .decoder()
            .map_err(|e| anyhow::anyhow!("zstd header of {}: {e}", path.display()))?;
        if let Some(len) = source
            .scan_frames()
            .map_err(|e| anyhow::anyhow!("decoding {}: {e}", path.display()))?
        {
            let _ = source.total_len.set(len);
        }
        if let Ok(mut at) = source.at.lock() {
            at.decoder = Some(decoder);
        }
        Ok(source)
    }

    /// Walk frame and block headers without decompressing: fails on non-zstd trailing bytes after
    /// a complete frame or reserved block types, and returns `Some(total)` when every standard
    /// frame declares its decoded length and reaches `compressed_len`.
    fn scan_frames(&self) -> io::Result<Option<u64>> {
        let mut at = 0u64;
        let mut total: Option<u64> = Some(0);
        let mut read = self.compressed();
        while at < self.compressed_len {
            read.at = at;
            let mut head = [0u8; 18];
            let mut n = 0;
            while n < head.len() {
                match read.read(&mut head[n..])? {
                    0 => break,
                    got => n += got,
                }
            }
            if n < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes after zstd frame",
                ));
            }
            let magic = u32::from_le_bytes(head[..4].try_into().unwrap());
            if (0x184D_2A50..=0x184D_2A5F).contains(&magic) {
                if n < 8 {
                    return Ok(None);
                }
                let size = u64::from(u32::from_le_bytes(head[4..8].try_into().unwrap()));
                let Some(next) = at.checked_add(8).and_then(|v| v.checked_add(size)) else {
                    return Ok(None);
                };
                if next > self.compressed_len {
                    return Ok(None);
                }
                at = next;
                continue;
            }
            if magic != ZSTD_FRAME_MAGIC {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes after zstd frame",
                ));
            }
            let frame_size = frame_content_size(&head[..n]);
            total = total.zip(frame_size).and_then(|(acc, add)| acc.checked_add(add));
            let Some(next) = self.frame_end_at(at, &head[..n])? else {
                return Ok(None);
            };
            if next > self.compressed_len {
                return Ok(None);
            }
            at = next;
        }
        Ok(total)
    }

    /// Where the frame that begins with `head` at `start` ends, by its block headers (RFC 8878 §3.1.1.2).
    fn frame_end_at(&self, start: u64, head: &[u8]) -> io::Result<Option<u64>> {
        let Some(&descriptor) = head.get(4) else {
            return Ok(None);
        };
        let single_segment = descriptor & 0x20 != 0;
        let dictionary = [0, 1, 2, 4][usize::from(descriptor & 3)];
        let size = [u64::from(single_segment), 2, 4, 8][usize::from(descriptor >> 6)];
        let header_len = 5 + u64::from(!single_segment) + dictionary + size;
        let mut read = self.compressed();
        let Some(pos) = start.checked_add(header_len) else {
            return Ok(None);
        };
        read.at = pos;
        loop {
            let mut block = [0u8; 4];
            if read.at >= read.end || read.read_exact(&mut block[..3]).is_err() {
                return Ok(None);
            }
            let block = u32::from_le_bytes(block);
            let block_type = (block >> 1) & 3;
            if block_type == 3 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "reserved zstd block type"));
            }
            let payload = if block_type == 1 { 1 } else { u64::from(block >> 3) };
            let Some(next) = read.at.checked_add(payload) else {
                return Ok(None);
            };
            read.at = next;
            if block & 1 != 0 {
                let checksum = if descriptor & 4 != 0 { 4 } else { 0 };
                return Ok(read.at.checked_add(checksum));
            }
        }
    }

    /// Where the frame that begins with `head` ends, by its block headers (RFC 8878 §3.1.1.2).
    #[cfg(test)]
    fn first_frame_end(&self, head: &[u8]) -> io::Result<u64> {
        Ok(self.frame_end_at(0, head)?.unwrap_or(u64::MAX))
    }

    fn compressed(&self) -> Compressed {
        Compressed {
            file: self.compressed.clone(),
            dev: self.dev,
            at: 0,
            end: self.compressed_len,
        }
    }

    /// The decoded bytes from the start, for one forward pass.
    pub(crate) fn decoder(&self) -> io::Result<Box<dyn Read + Send>> {
        #[cfg(test)]
        self.decoder_opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(whole_decoder(self.compressed())?))
    }

    #[cfg(test)]
    pub(crate) fn decoder_opens(&self) -> usize {
        self.decoder_opens.load(Ordering::Relaxed)
    }

    /// Exact decoded length when known (from the frame header or an earlier pass to EOF), else the
    /// highest decoded offset already produced by this source's decoder.
    pub(crate) fn known_or_verified_len(&self) -> u64 {
        self.total_len
            .get()
            .copied()
            .unwrap_or_else(|| self.verified_len.load(Ordering::Acquire))
    }

    /// Exact decoded length, finishing the current forward decode to EOF once when the frame
    /// header did not declare it.
    pub(crate) fn total_len(&self) -> io::Result<u64> {
        if let Some(&len) = self.total_len.get() {
            return Ok(len);
        }
        if let Some(copy) = self.copy.get().and_then(|copy| copy.as_positioned()) {
            let len = copy.len();
            let _ = self.total_len.set(len);
            self.verified_len.fetch_max(len, Ordering::Release);
            return Ok(len);
        }
        let mut position = self
            .at
            .lock()
            .map_err(|_| io::Error::other("inflated source poisoned"))?;
        if let Some(&len) = self.total_len.get() {
            return Ok(len);
        }
        if position.eof {
            let len = position.end;
            let _ = self.total_len.set(len);
            return Ok(len);
        }
        if position.decoder.is_none() {
            *position = Position {
                decoder: Some(self.decoder()?),
                restarts: position.restarts,
                ..Position::default()
            };
        }
        let decoder = position.decoder.as_mut().expect("a decoder was just made");
        let rest = match io::copy(decoder, &mut io::sink()) {
            Ok(n) => n,
            Err(error) => {
                *position = Position {
                    restarts: position.restarts,
                    ..Position::default()
                };
                return Err(error);
            }
        };
        let end = position.end + rest;
        if rest > 0 {
            // `io::sink()` discarded the bytes after the old `behind`, so reset the reader state
            // rather than charging a later first positional read as a restart.
            *position = Position {
                restarts: position.restarts,
                ..Position::default()
            };
        } else {
            position.eof = true;
            position.decoder = None;
        }
        let _ = self.total_len.set(end);
        self.verified_len.fetch_max(end, Ordering::Release);
        Ok(end)
    }

    fn trim_behind(position: &mut Position, keep_from: u64) {
        if position.behind.len() < 2 * BEHIND {
            return;
        }
        let cur_start = position.end - position.behind.len() as u64;
        let min_start = keep_from.min(position.end.saturating_sub(BEHIND as u64));
        if min_start > cur_start {
            let cut = (min_start - cur_start) as usize;
            position.behind.drain(..cut);
        }
    }

    fn decode_chunk(position: &mut Position, want: usize) -> io::Result<usize> {
        let Position { decoder, behind, .. } = position;
        let kept = behind.len();
        behind.resize(kept + want, 0);
        let decoder = decoder.as_mut().expect("a decoder was just made");
        let n = loop {
            match decoder.read(&mut behind[kept..]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result,
            }
        };
        let n = match n {
            Ok(n) => n,
            Err(error) => {
                *position = Position {
                    restarts: position.restarts,
                    ..Position::default()
                };
                return Err(error);
            }
        };
        behind.truncate(kept + n);
        position.end += n as u64;
        Ok(n)
    }

    /// Append up to `max_bytes` of decoded bytes starting at `cursor` into `out`, sharing this
    /// source's single forward decoder and keeping at least `keep_from..` (and `BEHIND` bytes
    /// behind the frontier) in memory so `Positioned::read_at` calls from a line visitor hit
    /// memory instead of decoding the frame a second time. Returns `Ok(0)` at EOF.
    pub(crate) fn stream_into(
        &self,
        cursor: u64,
        keep_from: u64,
        max_bytes: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<usize> {
        if max_bytes == 0 || self.total_len.get().is_some_and(|&len| cursor >= len) {
            return Ok(0);
        }
        if let Some(copy) = self.copy.get().and_then(|copy| copy.as_positioned()) {
            let kept = out.len();
            out.resize(kept + max_bytes, 0);
            let n = copy.read_at(&mut out[kept..], cursor)?;
            out.truncate(kept + n);
            return Ok(n);
        }
        let mut position = self
            .at
            .lock()
            .map_err(|_| io::Error::other("inflated source poisoned"))?;
        let start = position.end - position.behind.len() as u64;
        if cursor >= start && cursor < position.end {
            let from = (cursor - start) as usize;
            let n = max_bytes.min(position.behind.len() - from);
            out.extend_from_slice(&position.behind[from..from + n]);
            return Ok(n);
        }
        if position.eof && cursor >= position.end {
            return Ok(0);
        }
        if position.decoder.is_none() || cursor < start {
            *position = Position {
                decoder: Some(self.decoder()?),
                restarts: position.restarts,
                ..Position::default()
            };
        }
        while position.end <= cursor {
            Self::trim_behind(&mut position, keep_from);
            let want = if position.end == cursor {
                max_bytes.max(super::IO_CHUNK)
            } else {
                super::IO_CHUNK
            };
            let got = Self::decode_chunk(&mut position, want)?;
            if got == 0 {
                if let Some(&expected) = self.total_len.get() {
                    if position.end < expected {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "compressed source decoded short of its length",
                        ));
                    }
                } else {
                    let _ = self.total_len.set(position.end);
                }
                position.eof = true;
                position.decoder = None;
                self.verified_len.fetch_max(position.end, Ordering::Release);
                return Ok(0);
            }
            self.verified_len.fetch_max(position.end, Ordering::Release);
        }
        let start = position.end - position.behind.len() as u64;
        let from = (cursor - start) as usize;
        let n = max_bytes.min(position.behind.len() - from);
        out.extend_from_slice(&position.behind[from..from + n]);
        Ok(n)
    }

    /// Whether the decoded stream has a byte at `at` (for `prefix` boundary checks without
    /// scanning to EOF).
    pub(crate) fn has_byte_at(&self, at: u64) -> io::Result<bool> {
        let mut one = Vec::with_capacity(1);
        Ok(self.stream_into(at, at, 1, &mut one)? > 0)
    }

    /// The private copy reads by position fall back to, decoded on first use.
    fn copied(&self) -> io::Result<&dyn super::bytes::Positioned> {
        if self.copy.get().is_none() {
            let copy = super::bytes::ByteSource::arena()?;
            let size_hint = self
                .total_len
                .get()
                .and_then(|&len| usize::try_from(len).ok())
                .unwrap_or(0);
            copy.append_sized(size_hint, |out| {
                let written = io::copy(&mut self.decoder()?, out)?;
                let _ = self.total_len.set(written);
                self.verified_len.fetch_max(written, Ordering::Release);
                Ok(())
            })
            .map_err(io::Error::other)?;
            let _ = self.copy.set(Box::new(copy));
            if let Ok(mut at) = self.at.lock() {
                *at = Position::default();
            }
        }
        Ok(self
            .copy
            .get()
            .and_then(|copy| copy.as_positioned())
            .expect("an arena reads by position"))
    }
}

impl super::bytes::Positioned for Inflated {
    fn len(&self) -> u64 {
        self.total_len().unwrap_or(0)
    }

    fn read_at(&self, out: &mut [u8], at: u64) -> io::Result<usize> {
        if let Some(copy) = self.copy.get().and_then(|copy| copy.as_positioned()) {
            return copy.read_at(out, at);
        }
        if out.is_empty() || self.total_len.get().is_some_and(|&len| at >= len) {
            return Ok(0);
        }
        let mut position = self
            .at
            .lock()
            .map_err(|_| io::Error::other("inflated source poisoned"))?;
        let start = position.end - position.behind.len() as u64;
        if at >= start && at < position.end {
            let from = (at - start) as usize;
            let n = out.len().min(position.behind.len() - from);
            out[..n].copy_from_slice(&position.behind[from..from + n]);
            return Ok(n);
        }
        if position.eof && at >= position.end {
            return Ok(0);
        }
        if position.decoder.is_none() || at < start {
            let restarts = position.restarts + u32::from(position.end > 0);
            if restarts > RESTARTS {
                drop(position);
                return self.copied()?.read_at(out, at);
            }
            *position = Position {
                decoder: Some(self.decoder()?),
                restarts,
                ..Position::default()
            };
        }
        while at >= position.end {
            let keep_from = position.end;
            Self::trim_behind(&mut position, keep_from);
            let n = Self::decode_chunk(&mut position, super::IO_CHUNK)?;
            if n == 0 {
                if let Some(&expected) = self.total_len.get() {
                    if position.end < expected {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "compressed source decoded short of its length",
                        ));
                    }
                } else {
                    let _ = self.total_len.set(position.end);
                }
                position.eof = true;
                position.decoder = None;
                self.verified_len.fetch_max(position.end, Ordering::Release);
                return Ok(0);
            }
            self.verified_len.fetch_max(position.end, Ordering::Release);
        }
        let from = (at - (position.end - position.behind.len() as u64)) as usize;
        let n = out.len().min(position.behind.len() - from);
        out[..n].copy_from_slice(&position.behind[from..from + n]);
        Ok(n)
    }
}

/// Pure-Rust XXH64 (`seed = 0` in the Zstandard Seekable Format specification).
pub fn xxh64(input: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    #[inline]
    fn round(acc: u64, lane: u64) -> u64 {
        acc.wrapping_add(lane.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
    }

    #[inline]
    fn merge_round(acc: u64, val: u64) -> u64 {
        (acc ^ round(0, val)).wrapping_mul(P1).wrapping_add(P4)
    }

    let mut rem = input;
    let mut h64 = if rem.len() >= 32 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);
        while rem.len() >= 32 {
            v1 = round(v1, u64::from_le_bytes(rem[0..8].try_into().unwrap()));
            v2 = round(v2, u64::from_le_bytes(rem[8..16].try_into().unwrap()));
            v3 = round(v3, u64::from_le_bytes(rem[16..24].try_into().unwrap()));
            v4 = round(v4, u64::from_le_bytes(rem[24..32].try_into().unwrap()));
            rem = &rem[32..];
        }
        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h = merge_round(h, v1);
        h = merge_round(h, v2);
        h = merge_round(h, v3);
        merge_round(h, v4)
    } else {
        seed.wrapping_add(P5)
    };

    h64 = h64.wrapping_add(input.len() as u64);

    while rem.len() >= 8 {
        let k1 = round(0, u64::from_le_bytes(rem[..8].try_into().unwrap()));
        h64 = (h64 ^ k1).rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        rem = &rem[8..];
    }
    if rem.len() >= 4 {
        let k1 = (u32::from_le_bytes(rem[..4].try_into().unwrap()) as u64).wrapping_mul(P1);
        h64 = (h64 ^ k1).rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        rem = &rem[4..];
    }
    for &b in rem {
        h64 = (h64 ^ ((b as u64).wrapping_mul(P5))).rotate_left(11).wrapping_mul(P1);
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(P2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(P3);
    h64 ^= h64 >> 32;
    h64
}

/// Low 32 bits of `XXH64(input, 0)` per the Zstandard Seekable Format checksum specification.
#[inline]
pub fn xxh64_low32(input: &[u8]) -> u32 {
    xxh64(input, 0) as u32
}

/// Compress a single independent Zstandard frame with no cross-frame history.
pub fn compress_independent_frame(uncompressed: &[u8], level: i32) -> io::Result<Vec<u8>> {
    #[cfg(all(feature = "zstd", not(target_family = "wasm")))]
    {
        zstd::bulk::compress(uncompressed, level)
    }
    #[cfg(all(feature = "zstd", target_family = "wasm"))]
    {
        let _ = level;
        Ok(ruzstd::encoding::compress_to_vec(
            uncompressed,
            ruzstd::encoding::CompressionLevel::Fastest,
        ))
    }
    #[cfg(not(feature = "zstd"))]
    {
        let _ = (uncompressed, level);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "zstd frame compression requires the `zstd` feature",
        ))
    }
}

/// Decompress a single independent Zstandard frame of known `expected_decoded_size`, failing closed
/// if the frame header is invalid, truncated, or expands past `expected_decoded_size`.
pub fn decompress_independent_frame(compressed: &[u8], expected_decoded_size: u32) -> io::Result<Vec<u8>> {
    if expected_decoded_size > MAX_SEEKABLE_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("seekable frame uncompressed size {expected_decoded_size} exceeds {MAX_SEEKABLE_FRAME_SIZE} limit"),
        ));
    }
    #[cfg(feature = "zstd")]
    {
        let expected = expected_decoded_size as usize;
        let initial_cap = expected.min(compressed.len().saturating_mul(4).max(64 * 1024));
        let mut reader = decoder(compressed)?.take((expected as u64).saturating_add(1));
        let mut out = Vec::with_capacity(initial_cap);
        reader.read_to_end(&mut out)?;
        if out.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("seekable frame decoded {} bytes, expected {}", out.len(), expected),
            ));
        }
        Ok(out)
    }
    #[cfg(not(feature = "zstd"))]
    {
        let _ = compressed;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "zstd frame decompression requires the `zstd` feature",
        ))
    }
}

/// One compressed frame's physical and logical coordinates in a Zstandard Seekable archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameEntry {
    pub compressed_offset: u64,
    pub compressed_size: u32,
    pub decoded_offset: u64,
    pub decoded_size: u32,
    pub checksum_xxh64_low32: Option<u32>,
}

/// `decoded_offset -> compressed_frame` index parsed from (or serialized to) the Zstandard Seekable
/// Format `0x184D2A5E` skippable seek table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameIndex {
    frames: Vec<FrameEntry>,
    total_compressed_len: u64,
    total_decoded_len: u64,
    has_checksums: bool,
}

impl FrameIndex {
    pub fn frames(&self) -> &[FrameEntry] {
        &self.frames
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn total_compressed_len(&self) -> u64 {
        self.total_compressed_len
    }

    pub fn total_decoded_len(&self) -> u64 {
        self.total_decoded_len
    }

    pub fn has_checksums(&self) -> bool {
        self.has_checksums
    }

    /// Locate the frame containing `decoded_offset` in `O(log N)`.
    pub fn frame_for_offset(&self, decoded_offset: u64) -> Option<usize> {
        if decoded_offset >= self.total_decoded_len {
            return None;
        }
        let idx = self
            .frames
            .partition_point(|f| f.decoded_offset.saturating_add(f.decoded_size as u64) <= decoded_offset);
        (idx < self.frames.len()).then_some(idx)
    }

    /// Compute the half-open frame range `[start_frame..end_frame)` intersecting
    /// `[decoded_offset .. decoded_offset + length)` using checked bounds validation.
    pub fn frames_for_range(&self, decoded_offset: u64, length: u64) -> io::Result<std::ops::Range<usize>> {
        let end_offset = decoded_offset
            .checked_add(length)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "decoded range overflow"))?;
        if end_offset > self.total_decoded_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "decoded range {decoded_offset}..{end_offset} exceeds archive decoded length {}",
                    self.total_decoded_len
                ),
            ));
        }
        if length == 0 {
            return Ok(0..0);
        }
        // Skip empty 0-byte frames cleanly: find first frame with `decoded_end > decoded_offset`.
        let first = self
            .frames
            .partition_point(|f| f.decoded_offset.saturating_add(f.decoded_size as u64) <= decoded_offset);
        // Include every frame with `decoded_offset < end_offset` and `decoded_size > 0`.
        let last_exclusive = self.frames.partition_point(|f| f.decoded_offset < end_offset);
        Ok(first..last_exclusive)
    }

    /// Encode this `FrameIndex` as a trailing `0x184D2A5E` skippable seek table frame.
    pub fn encode_seek_table(&self) -> io::Result<Vec<u8>> {
        let num_frames = u32::try_from(self.frames.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many seekable frames for u32 table"))?;
        let entry_size: u64 = if self.has_checksums { 12 } else { 8 };
        let entries_bytes = (num_frames as u64)
            .checked_mul(entry_size)
            .and_then(|n| n.checked_add(SEEK_FOOTER_LEN))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek table size overflow"))?;
        let frame_size = u32::try_from(entries_bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek table exceeds 4 GiB skippable frame limit",
            )
        })?;
        let total = usize::try_from(SKIPPABLE_HEADER_LEN + entries_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek table allocation overflow"))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&SEEKABLE_SKIPPABLE_MAGIC.to_le_bytes());
        out.extend_from_slice(&frame_size.to_le_bytes());
        for frame in &self.frames {
            out.extend_from_slice(&frame.compressed_size.to_le_bytes());
            out.extend_from_slice(&frame.decoded_size.to_le_bytes());
            if self.has_checksums {
                let csum = frame.checksum_xxh64_low32.unwrap_or(0);
                out.extend_from_slice(&csum.to_le_bytes());
            }
        }
        out.extend_from_slice(&num_frames.to_le_bytes());
        let descriptor = if self.has_checksums {
            SEEK_DESCRIPTOR_CHECKSUM_FLAG
        } else {
            0u8
        };
        out.push(descriptor);
        out.extend_from_slice(&SEEKABLE_FOOTER_MAGIC.to_le_bytes());
        Ok(out)
    }

    /// Parse and strictly validate a trailing `0x184D2A5E` Zstandard Seekable Format seek table
    /// from any positioned reader (`read_exact_at`) of total byte length `total_len`.
    pub fn parse_untrusted<F>(total_len: u64, mut read_exact_at: F) -> io::Result<Self>
    where
        F: FnMut(u64, &mut [u8]) -> io::Result<()>,
    {
        if total_len < SKIPPABLE_HEADER_LEN + SEEK_FOOTER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "archive shorter than minimum 17-byte zstd seekable footer",
            ));
        }
        let mut footer = [0u8; 9];
        read_exact_at(total_len - SEEK_FOOTER_LEN, &mut footer)?;
        let magic = u32::from_le_bytes(footer[5..9].try_into().unwrap());
        if magic != SEEKABLE_FOOTER_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("missing zstd seekable footer magic (got {magic:#010x})"),
            ));
        }
        let descriptor = footer[4];
        if (descriptor & SEEK_DESCRIPTOR_RESERVED_MASK) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-zero reserved bits in seekable descriptor {descriptor:#04x}"),
            ));
        }
        let has_checksums = (descriptor & SEEK_DESCRIPTOR_CHECKSUM_FLAG) != 0;
        let entry_size: u64 = if has_checksums { 12 } else { 8 };
        let num_frames = u32::from_le_bytes(footer[0..4].try_into().unwrap()) as u64;

        let entries_len = num_frames
            .checked_mul(entry_size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "seek table entries size overflow"))?;
        let payload_len = entries_len
            .checked_add(SEEK_FOOTER_LEN)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "seek table payload size overflow"))?;
        let declared_payload_u32 = u32::try_from(payload_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "seek table payload exceeds u32"))?;
        let skippable_total = payload_len
            .checked_add(SKIPPABLE_HEADER_LEN)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "seek table skippable size overflow"))?;
        let skippable_offset = total_len.checked_sub(skippable_total).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "seek table claims more bytes than archive length",
            )
        })?;

        let mut header = [0u8; 8];
        read_exact_at(skippable_offset, &mut header)?;
        let skippable_magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if skippable_magic != SEEKABLE_SKIPPABLE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad seekable skippable frame magic {skippable_magic:#010x}"),
            ));
        }
        let frame_size = u32::from_le_bytes(header[4..8].try_into().unwrap());
        if frame_size != declared_payload_u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("skippable frame size {frame_size} mismatches footer payload {declared_payload_u32}"),
            ));
        }

        let entries_usize = usize::try_from(entries_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "seek table entries exceed address space"))?;
        let mut table_bytes = vec![0u8; entries_usize];
        if entries_usize > 0 {
            read_exact_at(skippable_offset + SKIPPABLE_HEADER_LEN, &mut table_bytes)?;
        }

        let count_usize = usize::try_from(num_frames)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame count exceeds usize"))?;
        let mut frames = Vec::with_capacity(count_usize);
        let mut comp_offset = 0u64;
        let mut dec_offset = 0u64;
        let step = entry_size as usize;

        for chunk in table_bytes.chunks_exact(step) {
            let compressed_size = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let decoded_size = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            if decoded_size > MAX_SEEKABLE_FRAME_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("frame decoded_size {decoded_size} exceeds {MAX_SEEKABLE_FRAME_SIZE} limit"),
                ));
            }
            if decoded_size > 0 && compressed_size == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-empty seekable frame has zero compressed_size",
                ));
            }
            let checksum_xxh64_low32 = has_checksums.then(|| u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            let next_comp = comp_offset
                .checked_add(compressed_size as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "compressed offset overflow"))?;
            if next_comp > skippable_offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame compressed_size overruns seek table offset",
                ));
            }
            let next_dec = dec_offset
                .checked_add(decoded_size as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "decoded offset overflow"))?;
            frames.push(FrameEntry {
                compressed_offset: comp_offset,
                compressed_size,
                decoded_offset: dec_offset,
                decoded_size,
                checksum_xxh64_low32,
            });
            comp_offset = next_comp;
            dec_offset = next_dec;
        }

        if comp_offset != skippable_offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cumulative compressed frame bytes ({comp_offset}) != seek table offset ({skippable_offset})"),
            ));
        }

        Ok(Self {
            frames,
            total_compressed_len: comp_offset,
            total_decoded_len: dec_offset,
            has_checksums,
        })
    }

    /// Parse from an in-memory slice (`wasm32` / mapped pack).
    pub fn parse_slice(archive: &[u8]) -> io::Result<Self> {
        Self::parse_untrusted(archive.len() as u64, |offset, out| {
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "offset out of range"))?;
            let end = start
                .checked_add(out.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "slice end overflow"))?;
            let slice = archive
                .get(start..end)
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated archive slice"))?;
            out.copy_from_slice(slice);
            Ok(())
        })
    }
}

/// Streaming writer producing a standard Zstandard Seekable Format archive (~2 MiB independent
/// frames + trailing `0x184D2A5E` skippable seek table with 32-bit truncated XXH64 checksums).
pub struct SeekableWriter<W> {
    inner: W,
    frame_buf: Vec<u8>,
    max_frame_size: usize,
    level: i32,
    frames: Vec<FrameEntry>,
    compressed_offset: u64,
    decoded_offset: u64,
}

impl<W: Write> SeekableWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_options(inner, DEFAULT_SEEKABLE_FRAME_SIZE, 3)
    }

    pub fn with_options(inner: W, max_frame_size: usize, level: i32) -> Self {
        let clamped = max_frame_size.clamp(1024, MAX_SEEKABLE_FRAME_SIZE as usize);
        Self {
            inner,
            frame_buf: Vec::with_capacity(clamped.min(64 * 1024)),
            max_frame_size: clamped,
            level,
            frames: Vec::new(),
            compressed_offset: 0,
            decoded_offset: 0,
        }
    }

    pub fn decoded_offset(&self) -> u64 {
        self.decoded_offset + self.frame_buf.len() as u64
    }

    fn flush_frame(&mut self) -> io::Result<()> {
        if self.frame_buf.is_empty() {
            return Ok(());
        }
        let decoded_size = u32::try_from(self.frame_buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32"))?;
        let checksum = xxh64_low32(&self.frame_buf);
        let compressed = compress_independent_frame(&self.frame_buf, self.level)?;
        let compressed_size = u32::try_from(compressed.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "compressed frame exceeds u32"))?;
        self.inner.write_all(&compressed)?;

        let next_comp = self
            .compressed_offset
            .checked_add(compressed_size as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "compressed archive offset overflow"))?;
        let next_dec = self
            .decoded_offset
            .checked_add(decoded_size as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "decoded archive offset overflow"))?;

        self.frames.push(FrameEntry {
            compressed_offset: self.compressed_offset,
            compressed_size,
            decoded_offset: self.decoded_offset,
            decoded_size,
            checksum_xxh64_low32: Some(checksum),
        });
        self.compressed_offset = next_comp;
        self.decoded_offset = next_dec;
        self.frame_buf.clear();
        Ok(())
    }

    /// Seal the final frame (if non-empty), write the trailing `0x184D2A5E` skippable seek table,
    /// and return `(writer, FrameIndex)`.
    pub fn finish(mut self) -> io::Result<(W, FrameIndex)> {
        self.flush_frame()?;
        let index = FrameIndex {
            frames: self.frames,
            total_compressed_len: self.compressed_offset,
            total_decoded_len: self.decoded_offset,
            has_checksums: true,
        };
        let seek_table = index.encode_seek_table()?;
        self.inner.write_all(&seek_table)?;
        self.inner.flush()?;
        Ok((self.inner, index))
    }
}

impl<W: Write> Write for SeekableWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            let room = self.max_frame_size - self.frame_buf.len();
            let take = room.min(buf.len());
            self.frame_buf.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
            if self.frame_buf.len() == self.max_frame_size {
                self.flush_frame()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Random-access range reader over a Zstandard Seekable Format archive, decoding ONLY the
/// compressed frames intersecting each requested `(decoded_offset, length)` range and verifying
/// each frame's truncated XXH64 checksum.
pub struct SeekableReader<S> {
    source: S,
    index: FrameIndex,
    frames_decoded: AtomicU64,
}

/// Positioned byte-slice access shared by `File` (`read_at`), `Mmap`, and `&[u8]`.
pub trait PositionedRead {
    fn byte_len(&self) -> io::Result<u64>;
    fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()>;
}

impl PositionedRead for [u8] {
    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }
    fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "slice offset overflow"))?;
        let end = start
            .checked_add(out.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "slice end overflow"))?;
        let slice = self
            .get(start..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "slice read past EOF"))?;
        out.copy_from_slice(slice);
        Ok(())
    }
}

impl PositionedRead for &[u8] {
    fn byte_len(&self) -> io::Result<u64> {
        (**self).byte_len()
    }
    fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        (**self).read_exact_at(offset, out)
    }
}

impl PositionedRead for Vec<u8> {
    fn byte_len(&self) -> io::Result<u64> {
        self.as_slice().byte_len()
    }
    fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.as_slice().read_exact_at(offset, out)
    }
}

impl PositionedRead for std::fs::File {
    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
    fn read_exact_at(&self, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            match super::bytes::read_at(self, out, offset) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "seekable archive truncated during positioned read",
                    ));
                }
                Ok(n) => {
                    offset = offset.saturating_add(n as u64);
                    out = &mut out[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(feature = "mmap")]
impl PositionedRead for memmap2::Mmap {
    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }
    fn read_exact_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self[..].read_exact_at(offset, out)
    }
}

impl<S: PositionedRead> SeekableReader<S> {
    pub fn open(source: S) -> io::Result<Self> {
        let len = source.byte_len()?;
        let index = FrameIndex::parse_untrusted(len, |off, buf| source.read_exact_at(off, buf))?;
        Ok(Self {
            source,
            index,
            frames_decoded: AtomicU64::new(0),
        })
    }

    pub fn index(&self) -> &FrameIndex {
        &self.index
    }

    /// Number of compressed frames decompressed through this reader so far.
    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded.load(Ordering::Relaxed)
    }

    /// Decode and verify a single frame by index.
    pub fn decode_frame(&self, frame_idx: usize) -> io::Result<Vec<u8>> {
        let entry = self
            .index
            .frames
            .get(frame_idx)
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame index out of bounds"))?;
        if entry.decoded_size == 0 {
            return Ok(Vec::new());
        }
        let mut comp = vec![0u8; entry.compressed_size as usize];
        self.source.read_exact_at(entry.compressed_offset, &mut comp)?;
        let decoded = decompress_independent_frame(&comp, entry.decoded_size)?;
        self.frames_decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(expected_csum) = entry.checksum_xxh64_low32 {
            let actual_csum = xxh64_low32(&decoded);
            if actual_csum != expected_csum {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "seekable frame {frame_idx} XXH64 checksum mismatch: got {actual_csum:#010x}, expected {expected_csum:#010x}"
                    ),
                ));
            }
        }
        Ok(decoded)
    }

    /// Read `[decoded_offset .. decoded_offset + length)` by decompressing ONLY the intersecting
    /// independent frames.
    pub fn read_range(&self, decoded_offset: u64, length: u64) -> io::Result<Vec<u8>> {
        let frame_range = self.index.frames_for_range(decoded_offset, length)?;
        let total_len = usize::try_from(length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "requested range exceeds usize"))?;
        if total_len == 0 {
            return Ok(Vec::new());
        }
        let range_end = decoded_offset + length;
        let mut out = Vec::with_capacity(total_len);
        for frame_idx in frame_range {
            let entry = self.index.frames[frame_idx];
            if entry.decoded_size == 0 {
                continue;
            }
            let frame_bytes = self.decode_frame(frame_idx)?;
            let frame_end = entry.decoded_offset + entry.decoded_size as u64;
            let copy_start = decoded_offset.saturating_sub(entry.decoded_offset) as usize;
            let copy_end = (range_end.min(frame_end) - entry.decoded_offset) as usize;
            out.extend_from_slice(&frame_bytes[copy_start..copy_end]);
        }
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An [`Inflated`] source reads by decoded position: forward, back within what it keeps, and
    /// back past that (the frame decoded again from its start), each the plain bytes. Past
    /// [`RESTARTS`] of those it reads one private copy, decoded once, still the plain bytes.
    #[cfg(feature = "zstd")]
    #[test]
    fn inflated_reads_by_position_and_falls_back_to_one_copy() {
        use crate::harness::store::bytes::{spills_created, Positioned};
        let world = cv_testkit::World::new("zst-inflated");
        let plain: Vec<u8> = (0..600_000u32).flat_map(|n| (n % 1000).to_le_bytes()).collect();
        let path = world.base.join("x.jsonl.zst");
        std::fs::write(&path, zstd::encode_all(&plain[..], 1).unwrap()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let source = Inflated::open(&file, file.metadata().unwrap().len(), &path).unwrap();
        assert_eq!(Positioned::len(&source), plain.len() as u64);
        let read = |at: u64| {
            let mut out = [0u8; 1000];
            let n = source.read_at(&mut out, at).unwrap();
            assert!(n > 0, "at {at}");
            assert_eq!(&out[..n], &plain[at as usize..at as usize + n], "at {at}");
        };
        let restarts = || source.at.lock().unwrap().restarts;
        read(0);
        read(1_000_000);
        read(1_000_000 - BEHIND as u64 / 2);
        assert_eq!(restarts(), 0, "back within what it keeps");
        read(10);
        assert_eq!(restarts(), 1, "back past it decodes the frame again");
        let spills = spills_created();
        for k in 0..u64::from(RESTARTS) {
            read(2_000_000 - k);
            read(k);
        }
        assert!(source.copy.get().is_some(), "past its restarts it reads a copy");
        assert_eq!(spills_created() - spills, 1, "one private copy");
        read(5);
        read(2_390_000);
        assert_eq!(source.read_at(&mut [0u8; 4], plain.len() as u64).unwrap(), 0);
    }

    /// Every frame is read, by position too, where the first one's header says how long it alone is.
    #[cfg(feature = "zstd")]
    #[test]
    fn every_frame_is_read_and_bytes_after_the_last_are_an_error() {
        use crate::harness::store::bytes::Positioned;
        let world = cv_testkit::World::new("zst-frames");
        let path = world.base.join("x.jsonl.zst");
        let plain: Vec<u8> = (0..100_000u32).flat_map(|n| (n % 1000).to_le_bytes()).collect();
        let mut streamed = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        streamed.include_checksum(true).unwrap();
        streamed.write_all(&plain[..150_000]).unwrap();
        for first in [
            zstd::bulk::compress(&plain[..150_000], 1).unwrap(),
            streamed.finish().unwrap(),
        ] {
            let mut bytes = first.clone();
            bytes.extend(zstd::bulk::compress(&plain[150_000..], 1).unwrap());
            std::fs::write(&path, &bytes).unwrap();
            let open = || {
                let file = std::fs::File::open(&path).unwrap();
                Inflated::open(&file, file.metadata().unwrap().len(), &path)
            };
            let source = open().unwrap();
            assert_eq!(Positioned::len(&source), plain.len() as u64);
            let mut out = [0u8; 8];
            source.read_at(&mut out, 300_000).unwrap();
            assert_eq!(out, plain[300_000..300_008]);
            let mut read = Vec::new();
            Frames::new(&bytes[..]).unwrap().read_to_end(&mut read).unwrap();
            assert_eq!(read, plain);
            // The one frame alone, whole and cut short, is as long as it says.
            for (len, end) in [(first.len(), first.len() as u64), (first.len() - 9, u64::MAX)] {
                std::fs::write(&path, &first[..len]).unwrap();
                let file = std::fs::File::open(&path).unwrap();
                let alone = Inflated {
                    compressed: std::sync::Arc::new(file.try_clone().unwrap()),
                    dev: super::super::bytes::file_dev(&file).unwrap(),
                    compressed_len: len as u64,
                    total_len: std::sync::OnceLock::new(),
                    verified_len: AtomicU64::new(0),
                    at: Default::default(),
                    copy: Default::default(),
                    decoder_opens: std::sync::atomic::AtomicUsize::new(0),
                };
                let ended = alone.first_frame_end(&first[..18]).unwrap();
                assert!(
                    ended == end || (end == u64::MAX && ended > len as u64),
                    "{ended} of {len}"
                );
            }
            bytes.extend(b"garbage after the frame");
            std::fs::write(&path, &bytes).unwrap();
            let error = open().unwrap_err().to_string();
            assert!(error.contains("x.jsonl.zst"), "{error}");
            assert!(Frames::new(&bytes[..]).unwrap().read_to_end(&mut Vec::new()).is_err());
        }
    }

    #[test]
    fn xxh64_matches_official_reference_vectors() {
        assert_eq!(xxh64(b"", 0), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxh64(b"", 2_654_435_761), 0xAC75_FDA2_929B_17EF);
        assert_eq!(xxh64(b"a", 0), 0xD24E_C4F1_A98C_6E5B);
        assert_eq!(xxh64(b"abc", 0), 0x44BC_2CF5_AD77_0999);
        assert_eq!(
            xxh64(b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ", 0),
            0x7639_D419_DE61_4EED
        );

        // Cross-verify our pure-Rust `xxh64_low32` against libzstd's C `XXH64` frame checksum
        // across every stripe/tail boundary (0..=300 bytes and multi-KiB).
        #[cfg(all(feature = "zstd", not(target_family = "wasm")))]
        for len in (0..=140).chain([222, 511, 512, 513, 4096]) {
            let data: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
            enc.include_checksum(true).unwrap();
            std::io::Write::write_all(&mut enc, &data).unwrap();
            let frame = enc.finish().unwrap();
            let libzstd_csum = u32::from_le_bytes(frame[frame.len() - 4..].try_into().unwrap());
            assert_eq!(
                xxh64_low32(&data),
                libzstd_csum,
                "xxh64 mismatch vs libzstd at len={len}"
            );
        }
    }

    #[cfg(all(feature = "zstd", not(target_family = "wasm")))]
    #[test]
    fn frame_headers_declare_their_content_size() {
        for len in [0usize, 1, 255, 256, 300, 65_791, 65_792, 1 << 20] {
            let text = vec![b'x'; len];
            assert_eq!(
                super::frame_content_size(&zstd::bulk::compress(&text, 1).unwrap()),
                Some(len as u64)
            );
        }
        let mut streamed = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        std::io::Write::write_all(&mut streamed, b"unknown size").unwrap();
        assert_eq!(super::frame_content_size(&streamed.finish().unwrap()), None);
        assert_eq!(super::frame_content_size(b"{\"type\":\"session_meta\"}"), None);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn seekable_multi_frame_range_reads_decode_only_intersecting_frames_and_keep_single_frame_compat() {
        // 10 frames of 4 KiB each = 40 KiB total uncompressed.
        let mut raw = Vec::with_capacity(40 * 1024);
        for i in 0..(40 * 1024) {
            raw.push(((i * 37 + 11) & 0xFF) as u8);
        }

        let mut writer = SeekableWriter::with_options(Vec::new(), 4096, 1);
        writer.write_all(&raw[..10_000]).unwrap();
        writer.write_all(&raw[10_000..]).unwrap();
        let (archive, written_idx) = writer.finish().unwrap();
        assert_eq!(written_idx.len(), 10);
        assert_eq!(written_idx.total_decoded_len(), raw.len() as u64);

        // Single-frame `decoder()` on the archive still cleanly reads frame 0 without breaking.
        let mut frame0 = Vec::new();
        decoder(archive.as_slice()).unwrap().read_to_end(&mut frame0).unwrap();
        assert_eq!(frame0, &raw[..4096]);

        // Random-access `SeekableReader` decodes ONLY the 1 frame containing bytes 20_500..20_600.
        let reader = SeekableReader::open(archive.as_slice()).unwrap();
        assert_eq!(reader.index(), &written_idx);
        let slice_one = reader.read_range(20_500, 100).unwrap();
        assert_eq!(slice_one, &raw[20_500..20_600]);
        assert_eq!(reader.frames_decoded(), 1, "must decode only the 1 intersecting frame");

        // Straddling frame boundary 8190..8200 (frames 1 and 2) decodes exactly 2 more frames.
        let slice_straddle = reader.read_range(8190, 10).unwrap();
        assert_eq!(slice_straddle, &raw[8190..8200]);
        assert_eq!(reader.frames_decoded(), 3);

        // Corrupted frame payload triggers XXH64 checksum rejection.
        let mut corrupted = archive.clone();
        // Flip a byte in frame 5's stored XXH64 checksum in the seek table:
        let csum_offset = corrupted.len() - 9 - (10 - 5) * 12 + 8;
        corrupted[csum_offset] ^= 0xFF;
        let bad_reader = SeekableReader::open(corrupted.as_slice()).unwrap();
        // Reading frame 2 still succeeds without touching corrupted frame 5!
        assert_eq!(bad_reader.read_range(8200, 32).unwrap(), &raw[8200..8232]);
        // Reading frame 5 fails closed on checksum mismatch!
        let err = bad_reader.read_range(5 * 4096 + 10, 32).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("checksum") || err.to_string().contains("decoded"));
    }

    #[test]
    fn untrusted_seek_table_rejects_overflows_reserved_bits_and_mismatched_offsets() {
        // 1. Empty 0-frame seekable archive is valid.
        let empty_idx = FrameIndex {
            frames: Vec::new(),
            total_compressed_len: 0,
            total_decoded_len: 0,
            has_checksums: true,
        };
        let empty_bytes = empty_idx.encode_seek_table().unwrap();
        assert_eq!(FrameIndex::parse_slice(&empty_bytes).unwrap(), empty_idx);

        // 2a. Non-zero Reserved_Bits (bits 6..2 = `0x7C`) in descriptor must fail closed.
        for reserved_bit in [0x04u8, 0x08, 0x10, 0x20, 0x40, 0x7C] {
            let mut bad_desc = empty_bytes.clone();
            let desc_idx = bad_desc.len() - 5;
            bad_desc[desc_idx] |= reserved_bit;
            assert_eq!(
                FrameIndex::parse_slice(&bad_desc).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "reserved descriptor bit {reserved_bit:#04x} must fail closed"
            );
        }

        // 2b. Unused_Bits (bits 1..0 = `0x03`) must be ignored and succeed cleanly.
        for unused_bits in [0x01u8, 0x02, 0x03] {
            let mut ok_desc = empty_bytes.clone();
            let desc_idx = ok_desc.len() - 5;
            ok_desc[desc_idx] |= unused_bits;
            assert_eq!(
                FrameIndex::parse_slice(&ok_desc).unwrap(),
                empty_idx,
                "unused descriptor bits {unused_bits:#04x} must be accepted"
            );
        }

        // 2c. Forged 64 MiB `expected_decoded_size` on a tiny compressed payload fails closed
        // without preallocating 64 MiB upfront.
        #[cfg(feature = "zstd")]
        {
            let tiny = compress_independent_frame(b"tiny payload", 1).unwrap();
            let err = decompress_independent_frame(&tiny, MAX_SEEKABLE_FRAME_SIZE).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        // 3. `num_frames = u32::MAX` must fail cleanly via checked arithmetic without OOM/panic.
        let mut huge_count = empty_bytes.clone();
        let count_idx = huge_count.len() - 9;
        huge_count[count_idx..count_idx + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            FrameIndex::parse_slice(&huge_count).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // 4. Forged frame entry claiming `decoded_size > MAX_SEEKABLE_FRAME_SIZE` is rejected.
        let mut forged = Vec::new();
        forged.extend_from_slice(&[0u8; 16]); // fake compressed frame
        forged.extend_from_slice(&SEEKABLE_SKIPPABLE_MAGIC.to_le_bytes());
        forged.extend_from_slice(&(12u32 + 9).to_le_bytes());
        forged.extend_from_slice(&16u32.to_le_bytes()); // compressed_size
        forged.extend_from_slice(&(MAX_SEEKABLE_FRAME_SIZE + 1).to_le_bytes()); // excessive decoded_size
        forged.extend_from_slice(&0u32.to_le_bytes()); // checksum
        forged.extend_from_slice(&1u32.to_le_bytes()); // num_frames = 1
        forged.push(SEEK_DESCRIPTOR_CHECKSUM_FLAG);
        forged.extend_from_slice(&SEEKABLE_FOOTER_MAGIC.to_le_bytes());
        assert_eq!(
            FrameIndex::parse_slice(&forged).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
