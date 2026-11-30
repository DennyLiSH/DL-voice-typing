//! WAV byte-format single source: canonical 44-byte header construction,
//! placeholder-header open, finalize size rewrite, chunk-walk salvage, and
//! the read side ([`read_mono_pcm16_16k`]) used by the transcribe window.
//!
//! Every producer of recording WAV files (classic pipeline via
//! `data_saving::write_wav`, record-only streaming via `streaming_recorder`)
//! delegates its byte-format knowledge here, so a layout change happens in
//! exactly one place. All functions are byte-identical to the pre-extraction
//! inline implementations — with one deliberate exception: the read side no
//! longer assumes the fixed 44-byte header (see [`read_mono_pcm16_16k`]).
//!
//! Salvage design (also the doc for [`fix_truncated`]): the data chunk is
//! located by WALKING the RIFF chunk list instead of assuming the fixed
//! 44-byte layout — third-party WAVs (e.g. ffmpeg output with LIST/INFO
//! metadata) legitimately carry extra chunks before `data`, and blindly
//! rewriting offsets 4/40 corrupts them beyond ffprobe repair (E2E
//! 2026-09-12). Size fields are rewritten ONLY on true truncation (declared
//! data size exceeds the bytes actually present — the [`PLACEHOLDER_SIZE`]
//! sentinel our crash case writes always trips this); a file whose declared
//! sizes fit the actual length is left untouched, making salvage idempotent
//! and leaving consistent third-party WAVs byte-for-byte untouched.

use crate::audio::TARGET_SAMPLE_RATE;
use crate::error::AppError;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Canonical WAV header length in bytes: 12-byte RIFF descriptor + 8-byte
/// fmt header + 16-byte fmt body + 8-byte data header.
pub const WAV_HEADER_LEN: u64 = 44;

/// Placeholder size sentinel written at offsets 4 and 40 by
/// [`write_placeholder`] (rewritten on finalize). `u32::MAX` always trips
/// the true-truncation check in [`fix_truncated`], so a file whose finalize
/// never ran is always salvageable.
pub const PLACEHOLDER_SIZE: u32 = u32::MAX;

/// Outcome of [`fix_truncated`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderFix {
    /// Size fields were rewritten — the declared data size exceeded the
    /// bytes actually present (crash-truncated recording with the
    /// `u32::MAX` placeholder, or a truncated third-party WAV).
    Fixed,
    /// Declared sizes fit the actual file length — nothing written. Makes
    /// re-runs idempotent and leaves third-party WAVs (LIST/INFO chunks,
    /// non-44-byte layouts) byte-for-byte untouched.
    AlreadyConsistent,
}

/// Write the canonical 44-byte RIFF/WAVE PCM header for a payload of
/// `samples_len` samples (`bits_per_sample`/8 bytes each), followed by the
/// caller's PCM payload. Byte-identical to the header previously inlined in
/// `data_saving::write_wav`.
pub fn write_full_header<W: Write>(
    w: &mut W,
    samples_len: u32,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
) -> Result<(), AppError> {
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample / 8) as u32;
    let block_align = channels * (bits_per_sample / 8);
    let data_size = samples_len * (bits_per_sample / 8) as u32;
    let file_size = 36 + data_size;

    // RIFF header
    w.write_all(b"RIFF")?;
    w.write_all(&file_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;

    // fmt sub-chunk
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits_per_sample.to_le_bytes())?;

    // data sub-chunk header
    w.write_all(b"data")?;
    w.write_all(&data_size.to_le_bytes())?;

    Ok(())
}

/// Write the 44-byte WAV header with placeholder sizes (rewritten by
/// [`finalize`]). 16kHz mono 16-bit PCM at [`TARGET_SAMPLE_RATE`].
pub fn write_placeholder<W: Write>(w: &mut W) -> Result<(), AppError> {
    w.write_all(b"RIFF")?;
    w.write_all(&PLACEHOLDER_SIZE.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&1u16.to_le_bytes())?; // mono
    w.write_all(&TARGET_SAMPLE_RATE.to_le_bytes())?;
    w.write_all(&(TARGET_SAMPLE_RATE * 2).to_le_bytes())?; // byte rate
    w.write_all(&2u16.to_le_bytes())?; // block align
    w.write_all(&16u16.to_le_bytes())?; // bits per sample
    w.write_all(b"data")?;
    w.write_all(&PLACEHOLDER_SIZE.to_le_bytes())?;
    Ok(())
}

/// Flush and rewrite the header's size fields with the real data size
/// (RIFF size at offset 4, data size at offset 40).
pub fn finalize<W: Write + Seek>(w: &mut W, data_size: u64) -> Result<(), AppError> {
    w.flush()?;
    w.seek(SeekFrom::Start(4))?;
    w.write_all(&((36 + data_size) as u32).to_le_bytes())?;
    w.seek(SeekFrom::Start(40))?;
    w.write_all(&(data_size as u32).to_le_bytes())?;
    w.flush()?;
    Ok(())
}

/// Rewrite a WAV file's header sizes from the actual file length.
/// Used to salvage recordings whose finalize never ran (crash, forced stop).
///
/// The data chunk is located by WALKING the RIFF chunk list instead of
/// assuming the fixed 44-byte layout: third-party WAVs (e.g. ffmpeg output
/// with LIST/INFO metadata) legitimately carry extra chunks before `data`,
/// and blindly rewriting offsets 4/40 corrupts them beyond ffprobe repair
/// (E2E 2026-09-12). Size fields are rewritten ONLY when the declared data
/// size exceeds the bytes actually present (true truncation — the
/// `u32::MAX` placeholder our crash case writes always trips this); a file
/// whose declared sizes fit the actual length is left untouched.
pub fn fix_truncated(path: &Path) -> Result<HeaderFix, AppError> {
    let len = fs::metadata(path)?.len();
    if len < WAV_HEADER_LEN {
        return Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file too small for WAV header: {len} bytes"),
        )));
    }
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let mut magic = [0u8; 12];
    file.read_exact(&mut magic)?;
    if &magic[0..4] != b"RIFF" || &magic[8..12] != b"WAVE" {
        return Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a RIFF/WAVE file",
        )));
    }
    // Walk the chunk list from offset 12 to find the data chunk.
    let mut off: u64 = 12;
    while off + 8 <= len {
        let mut hdr = [0u8; 8];
        file.seek(SeekFrom::Start(off))?;
        file.read_exact(&mut hdr)?;
        let sz = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let body = off + 8;
        if &hdr[0..4] == b"data" {
            let available = len.saturating_sub(body);
            if sz <= available {
                return Ok(HeaderFix::AlreadyConsistent);
            }
            let real = available.min(u32::MAX as u64) as u32;
            file.seek(SeekFrom::Start(off + 4))?;
            file.write_all(&real.to_le_bytes())?;
            let riff = (len - 8).min(u32::MAX as u64) as u32;
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&riff.to_le_bytes())?;
            return Ok(HeaderFix::Fixed);
        }
        // RIFF chunks are word-aligned: an odd body size carries one pad byte.
        off = body.saturating_add(sz).saturating_add(sz & 1);
    }
    Err(AppError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "no data chunk found",
    )))
}

/// Read-side error taxonomy for [`read_mono_pcm16_16k`]. The transcribe
/// window maps each variant to a fixed user-facing message via an
/// exhaustive match (no wildcard arm — a new variant is a compile error
/// there), so variant names are part of the error-message contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WavReadError {
    /// Fewer than 12 bytes (not even the RIFF/WAVE descriptor), or a fmt
    /// chunk whose body declares >= 16 bytes but fewer are actually present
    /// (the file ends inside the fmt body).
    TooShort,
    /// The RIFF/WAVE magic bytes do not match.
    NotWav,
    /// No `fmt ` chunk at all, a fmt body declaring < 16 bytes, or fmt
    /// fields outside 16kHz mono 16-bit PCM (includes the
    /// WAVE_FORMAT_EXTENSIBLE tag 0xFFFE — refused like any non-PCM tag).
    UnsupportedFormat,
    /// No `data` chunk found. A chunk header truncated below 8 bytes also
    /// ends the walk as MissingDataChunk (a half-written "data" id without
    /// its size field is indistinguishable from no data chunk).
    MissingDataChunk,
    /// The data chunk's EFFECTIVE length (min(declared, actually
    /// available)) is odd — the last byte would be half a sample. Never
    /// silently dropped.
    OddDataLength,
}

/// Read 16kHz mono 16-bit PCM samples from an in-memory WAV file.
/// Returns `(samples, duration_ms)` with the same duration formula as the
/// pre-extraction reader: `samples.len() * 1000 / 16_000`, saturating to
/// `u32`.
///
/// The `fmt ` and `data` chunks are located by WALKING the RIFF chunk list
/// (same traversal shape as [`fix_truncated`]: u64 widths, saturating
/// arithmetic, at least 8 bytes of forward progress per iteration) instead
/// of assuming the fixed 44-byte layout — third-party WAVs (e.g. ffmpeg
/// output with LIST/INFO metadata) legitimately carry extra chunks, and
/// chunk order is not assumed (a data chunk before `fmt ` reads the same).
///
/// Behavior contract:
/// - samples = min(declared data size, bytes actually available). A file
///   truncated mid-payload (including our [`PLACEHOLDER_SIZE`] `u32::MAX`
///   declaration) reads what is present instead of erroring; when the
///   declaration fits, trailing chunks after `data` are NOT sampled.
/// - non-data odd-length chunks skip their RIFF pad byte; only an odd
///   EFFECTIVE data length is [`WavReadError::OddDataLength`].
/// - format fields are taken exclusively from the `fmt ` chunk body:
///   missing fmt or a declared body < 16 bytes →
///   [`WavReadError::UnsupportedFormat`] (never a fallback to fixed
///   offsets, which would re-introduce the 44-byte assumption on malformed
///   files); declared >= 16 but fewer bytes present →
///   [`WavReadError::TooShort`].
///
/// Error precedence edge, as a length → error-variant map for a file whose
/// magic bytes are valid (the walk's own boundary rules decide which
/// variant fires):
/// - 12..=19 bytes — no complete chunk header exists yet, so `fmt ` cannot
///   be found at all → [`WavReadError::UnsupportedFormat`] (NOT `TooShort`:
///   the walk cannot even see one chunk).
/// - 20..=35 bytes — the chunk header is visible but the file ends inside
///   the fmt body → [`WavReadError::TooShort`].
/// - 36..=43 bytes — the fmt chunk is complete but no data chunk is
///   reachable → [`WavReadError::MissingDataChunk`].
/// - 44 bytes and up — the walk reaches the data chunk; a short payload is
///   then read leniently (min(declared, available)), not an error.
///
/// Duplicate chunks: the walk keeps the FIRST occurrence of a repeated
/// `fmt ` / `data` id and never overwrites it with a later one. This
/// matches [`fix_truncated`], which returns at the FIRST `data` chunk it
/// meets — the two functions now agree on which chunk is "the" data
/// chunk.
///
/// First-wins is also what keeps the walk honest about chunk boundaries: a
/// `data` chunk whose DECLARED size is smaller than the bytes it actually
/// carries must not be followed into its own payload. A last-wins walk
/// would keep advancing past the declared end, read the payload bytes as
/// a chunk header, and let an incidental "data" / "fmt " literal inside
/// the audio bytes replace the real chunk — silently yielding an empty
/// audio buffer, or rejecting a perfectly valid file.
pub(crate) fn read_mono_pcm16_16k(bytes: &[u8]) -> Result<(Vec<f32>, u32), WavReadError> {
    if bytes.len() < 12 {
        return Err(WavReadError::TooShort);
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(WavReadError::NotWav);
    }
    let len = bytes.len() as u64;
    // Walk the chunk list from offset 12; collect fmt and data wherever
    // they appear (order-independent).
    let mut off: u64 = 12;
    let mut fmt_body: Option<(u64, u64)> = None; // (body offset, declared size)
    let mut data_body: Option<(u64, u64)> = None; // (body offset, declared size)
    while off + 8 <= len {
        let hdr = &bytes[off as usize..(off + 8) as usize];
        let sz = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let body = off + 8;
        // First occurrence wins: `get_or_insert` never replaces a chunk
        // that was already found (see the doc comment above).
        if &hdr[0..4] == b"fmt " {
            fmt_body.get_or_insert((body, sz));
        } else if &hdr[0..4] == b"data" {
            data_body.get_or_insert((body, sz));
        }
        // RIFF chunks are word-aligned: an odd body size carries one pad byte.
        off = body.saturating_add(sz).saturating_add(sz & 1);
    }
    let Some((fmt_off, fmt_declared)) = fmt_body else {
        return Err(WavReadError::UnsupportedFormat);
    };
    if fmt_declared < 16 {
        return Err(WavReadError::UnsupportedFormat);
    }
    if len.saturating_sub(fmt_off) < 16 {
        return Err(WavReadError::TooShort);
    }
    let u16_at = |off: u64| u16::from_le_bytes([bytes[off as usize], bytes[off as usize + 1]]);
    let u32_at = |off: u64| {
        u32::from_le_bytes([
            bytes[off as usize],
            bytes[off as usize + 1],
            bytes[off as usize + 2],
            bytes[off as usize + 3],
        ])
    };
    let audio_format = u16_at(fmt_off);
    let channels = u16_at(fmt_off + 2);
    let sample_rate = u32_at(fmt_off + 4);
    let bits_per_sample = u16_at(fmt_off + 14);
    if audio_format != 1
        || channels != 1
        || sample_rate != TARGET_SAMPLE_RATE
        || bits_per_sample != 16
    {
        return Err(WavReadError::UnsupportedFormat);
    }
    let Some((data_off, data_declared)) = data_body else {
        return Err(WavReadError::MissingDataChunk);
    };
    let available = len.saturating_sub(data_off);
    let effective = data_declared.min(available);
    if effective % 2 != 0 {
        return Err(WavReadError::OddDataLength);
    }
    let payload = &bytes[data_off as usize..(data_off + effective) as usize];
    let samples: Vec<f32> = payload
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect();
    // The reader accepts only TARGET_SAMPLE_RATE, so the duration divisor
    // is that same constant — a literal here would be a second source of
    // truth that could drift away from the format check above.
    let duration_ms =
        (samples.len() as u64 * 1000 / TARGET_SAMPLE_RATE as u64).min(u32::MAX as u64) as u32;
    Ok((samples, duration_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dl-vt-wav-{name}"));
        let _ = fs::remove_dir_all(&dir);
        assert!(fs::create_dir_all(&dir).is_ok());
        dir
    }

    fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    }

    #[test]
    fn test_fix_wav_header_repairs_placeholder_sizes() {
        let dir = temp_dir("fix-header");
        let path = dir.join("2026-08-18_10-00-00.wav");
        let mut bytes = Vec::new();
        {
            let mut c = Cursor::new(&mut bytes);
            assert!(write_placeholder(&mut c).is_ok());
        }
        // 1000 i16 samples = 2000 bytes of payload.
        bytes.extend_from_slice(&vec![0u8; 2000]);
        assert!(fs::write(&path, &bytes).is_ok());

        assert!(fix_truncated(&path).is_ok());
        let fixed = fs::read(&path);
        assert!(fixed.is_ok());
        let fixed = match fixed {
            Ok(b) => b,
            Err(_) => return,
        };
        assert_eq!(read_u32_le(&fixed, 4), 36 + 2000);
        assert_eq!(read_u32_le(&fixed, 40), 2000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fix_wav_header_rejects_zero_byte() {
        let dir = temp_dir("fix-zero");
        let path = dir.join("2026-08-18_10-00-01.wav");
        assert!(fs::write(&path, []).is_ok());
        assert!(fix_truncated(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fix_wav_header_rejects_bad_magic() {
        let dir = temp_dir("fix-magic");
        let path = dir.join("2026-08-18_10-00-02.wav");
        assert!(fs::write(&path, [0u8; 100]).is_ok());
        assert!(fix_truncated(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// ffmpeg-style layout: fmt + LIST/INFO chunk before data, with the data
    /// chunk therefore NOT at the fixed 44-byte offset. `listed_len` bytes of
    /// audio payload are appended and the data size field is set to
    /// `declared_data` (callers pass a larger value to simulate truncation,
    /// or the true length for a consistent file).
    fn build_list_wav(listed_len: usize, declared_data: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&[0u8; 4]); // patched at the end
        bytes.extend_from_slice(b"WAVE");
        // fmt chunk (16-byte PCM mono 16kHz 16-bit)
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&16_000u32.to_le_bytes());
        bytes.extend_from_slice(&32_000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        // LIST chunk with a 26-byte INFO payload (even size → no pad byte)
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&26u32.to_le_bytes());
        bytes.extend_from_slice(b"INFOISFT0123456789abcdefgh");
        // data chunk
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&declared_data.to_le_bytes());
        bytes.extend_from_slice(&vec![7u8; listed_len]);
        let riff = (bytes.len() as u32 - 8).to_le_bytes();
        bytes[4..8].copy_from_slice(&riff);
        bytes
    }

    /// Third-party WAV with LIST/INFO chunks and CONSISTENT sizes must be
    /// left byte-for-byte untouched. The old fixed-44 implementation rewrote
    /// offsets 4/40 unconditionally — offset 40 lands inside the LIST body
    /// and corrupted ffmpeg-produced files beyond ffprobe repair (E2E
    /// 2026-09-12).
    #[test]
    fn test_fix_wav_header_leaves_third_party_list_wav_untouched() {
        let dir = temp_dir("fix-list");
        let path = dir.join("2026-08-18_10-00-10.wav");
        let bytes = build_list_wav(100, 100);
        assert!(fs::write(&path, &bytes).is_ok());

        assert!(matches!(
            fix_truncated(&path),
            Ok(HeaderFix::AlreadyConsistent)
        ));
        let after = fs::read(&path);
        assert!(after.is_ok());
        let after = match after {
            Ok(b) => b,
            Err(_) => return,
        };
        assert_eq!(after, bytes, "third-party WAV must stay byte-identical");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A genuinely truncated third-party WAV (declared data > bytes present,
    /// data chunk NOT at offset 40) is salvaged at the CORRECT offsets: the
    /// data size field inside the real data chunk header, the RIFF size at
    /// 4, and the fmt/LIST bytes untouched.
    #[test]
    fn test_fix_wav_header_repairs_truncated_third_party_wav_at_data_offset() {
        let dir = temp_dir("fix-list-trunc");
        let path = dir.join("2026-08-18_10-00-11.wav");
        let bytes = build_list_wav(400, 1000); // declared 1000, only 400 present
        assert!(fs::write(&path, &bytes).is_ok());

        assert!(matches!(fix_truncated(&path), Ok(HeaderFix::Fixed)));
        let fixed = fs::read(&path);
        assert!(fixed.is_ok());
        let fixed = match fixed {
            Ok(b) => b,
            Err(_) => return,
        };
        // The data chunk starts after fmt(12+8+16=36) + LIST(8+26=34) →
        // header at 70, size field at 74 — NOT the legacy fixed offset 40.
        assert_eq!(read_u32_le(&fixed, 74), 400);
        assert_eq!(read_u32_le(&fixed, 4), (fixed.len() - 8) as u32);
        // fmt + LIST region untouched.
        assert_eq!(&fixed[12..70], &bytes[12..70]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Idempotency: a file whose sizes are already consistent is reported
    /// as such and never rewritten (the old design rewrote every WAV header
    /// on every startup).
    #[test]
    fn test_fix_wav_header_consistent_file_reports_no_write() {
        let dir = temp_dir("fix-idempotent");
        let path = dir.join("2026-08-18_10-00-12.wav");
        let mut bytes = Vec::new();
        {
            let mut c = Cursor::new(&mut bytes);
            assert!(write_placeholder(&mut c).is_ok());
        }
        bytes.extend_from_slice(&vec![0u8; 2000]);
        assert!(fs::write(&path, &bytes).is_ok());

        assert!(matches!(fix_truncated(&path), Ok(HeaderFix::Fixed)));
        let after_first = fs::read(&path);
        assert!(after_first.is_ok());
        let after_first = match after_first {
            Ok(b) => b,
            Err(_) => return,
        };
        assert!(matches!(
            fix_truncated(&path),
            Ok(HeaderFix::AlreadyConsistent)
        ));
        let after_second = fs::read(&path);
        assert!(after_second.is_ok());
        let after_second = match after_second {
            Ok(b) => b,
            Err(_) => return,
        };
        assert_eq!(after_second, after_first);
        let _ = fs::remove_dir_all(&dir);
    }

    // --- Read side (read_mono_pcm16_16k) ---

    /// A complete 16-byte fmt body: PCM (1), mono, 16kHz, byte-rate 32000,
    /// block-align 2, 16 bits.
    fn fmt_pcm_mono_16k() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&1u16.to_le_bytes()); // audio_format = PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&16_000u32.to_le_bytes());
        b.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
        b.extend_from_slice(&2u16.to_le_bytes()); // block align
        b.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        b
    }

    /// One raw RIFF chunk: id + LE size + body (+1 pad byte when the body
    /// length is odd, per the RIFF word-alignment rule).
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend_from_slice(id);
        c.extend_from_slice(&(body.len() as u32).to_le_bytes());
        c.extend_from_slice(body);
        if body.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    /// Chunk-list entries for [`build_wav`]: an ordinary chunk whose
    /// declared size equals its body length, or a data chunk whose size
    /// field is independent of the bytes actually present (truncation /
    /// placeholder simulations).
    enum TestChunk {
        Chunk(&'static [u8; 4], Vec<u8>),
        Data { declared: u32, payload: Vec<u8> },
    }

    /// Assemble a raw WAV byte vector: RIFF/WAVE descriptor + the caller's
    /// chunk list in the given order (layout tests need arbitrary orders,
    /// e.g. data before fmt). The RIFF size field is patched at the end.
    fn build_wav(chunks: &[TestChunk]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&[0u8; 4]); // patched below
        bytes.extend_from_slice(b"WAVE");
        for c in chunks {
            match c {
                TestChunk::Chunk(id, body) => bytes.extend_from_slice(&chunk(id, body)),
                TestChunk::Data { declared, payload } => {
                    bytes.extend_from_slice(b"data");
                    bytes.extend_from_slice(&declared.to_le_bytes());
                    bytes.extend_from_slice(payload);
                }
            }
        }
        let riff = (bytes.len() as u32 - 8).to_le_bytes();
        bytes[4..8].copy_from_slice(&riff);
        bytes
    }

    fn pcm_payload(samples_in: &[i16]) -> Vec<u8> {
        let mut payload = Vec::new();
        for s in samples_in {
            payload.extend_from_slice(&s.to_le_bytes());
        }
        payload
    }

    fn expected_samples(samples_in: &[i16]) -> Vec<f32> {
        samples_in.iter().map(|&s| s as f32 / 32768.0).collect()
    }

    /// Contracts 1/3/6: round-trip through our own writer (sample-for-sample
    /// and the duration formula), zero-length data, and lenient reads when
    /// the declared data size exceeds the bytes actually present (plain
    /// truncation and the `u32::MAX` placeholder).
    #[test]
    fn wav_read_round_trips_and_lenient_lengths() {
        // Round-trip: write_full_header + payload reads back exactly.
        let samples_in: Vec<i16> = (0..32).map(|i| (i * 1000 - 15000) as i16).collect();
        let payload = pcm_payload(&samples_in);
        let mut bytes = Vec::new();
        {
            let mut c = Cursor::new(&mut bytes);
            assert!(write_full_header(&mut c, samples_in.len() as u32, 16_000, 1, 16).is_ok());
        }
        bytes.extend_from_slice(&payload);
        let (samples, duration_ms) = read_mono_pcm16_16k(&bytes).expect("round-trip must read");
        assert_eq!(samples, expected_samples(&samples_in), "sample-for-sample");
        assert_eq!(duration_ms, 2); // 32 samples * 1000 / 16000, int div

        // Zero-length data → empty samples, duration 0.
        let zero = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: 0,
                payload: vec![],
            },
        ]);
        let (samples, duration_ms) =
            read_mono_pcm16_16k(&zero).expect("zero-length data must read");
        assert!(samples.is_empty());
        assert_eq!(duration_ms, 0);

        // Declared (16) > available (10 bytes = 5 samples) → lenient read of
        // the real bytes, not an error.
        let full_samples: Vec<i16> = (0..8).map(|i| (i * 1000) as i16).collect();
        let payload = pcm_payload(&full_samples);
        let truncated = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: 16,
                payload: payload[..10].to_vec(),
            },
        ]);
        let (samples, _) =
            read_mono_pcm16_16k(&truncated).expect("truncated payload must read leniently");
        assert_eq!(samples.len(), 5);
        assert_eq!(samples[4], 4000.0 / 32768.0);

        // Our write_placeholder `u32::MAX` declaration also reads leniently.
        let mut placeholder = Vec::new();
        {
            let mut c = Cursor::new(&mut placeholder);
            assert!(write_placeholder(&mut c).is_ok());
        }
        placeholder.extend_from_slice(&payload);
        let (samples, duration_ms) =
            read_mono_pcm16_16k(&placeholder).expect("u32::MAX placeholder must read leniently");
        assert_eq!(samples.len(), 8);
        assert_eq!(samples[7], 7000.0 / 32768.0);
        assert_eq!(duration_ms, 0); // 8 samples → 0 ms (int div)
    }

    /// Contracts 2/4/5: the chunk walk is layout-independent — LIST/INFO
    /// before data, data before fmt, trailing chunks after data excluded,
    /// odd-length non-data chunks skipped through their pad byte.
    #[test]
    fn wav_read_walks_chunks_in_any_layout() {
        let samples_in: Vec<i16> = (1..=6).map(|i| (i * 111) as i16).collect();
        let payload = pcm_payload(&samples_in);
        let expected = expected_samples(&samples_in);
        let data_declared = samples_in.len() as u32 * 2;

        // LIST/INFO between fmt and data (26-byte even body → no pad).
        let with_list = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Chunk(b"LIST", b"INFOISFT0123456789abcdefgh".to_vec()),
            TestChunk::Data {
                declared: data_declared,
                payload: payload.clone(),
            },
        ]);
        let (samples, _) = read_mono_pcm16_16k(&with_list).expect("LIST before data must read");
        assert_eq!(samples, expected, "LIST between fmt and data");

        // Data BEFORE fmt reads the same samples (order-independent walk).
        let data_first = build_wav(&[
            TestChunk::Data {
                declared: data_declared,
                payload: payload.clone(),
            },
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
        ]);
        let (samples, _) = read_mono_pcm16_16k(&data_first).expect("data-first layout must read");
        assert_eq!(samples, expected, "data before fmt");

        // Trailing chunks after data are NOT sampled: only the declared
        // data bytes become samples.
        let with_tail = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: data_declared,
                payload: payload.clone(),
            },
            TestChunk::Chunk(b"LIST", b"ID3TAGS0123456789abcdefgh".to_vec()),
        ]);
        let (samples, _) =
            read_mono_pcm16_16k(&with_tail).expect("trailing LIST must not break read");
        assert_eq!(
            samples, expected,
            "trailing chunk bytes must not be sampled"
        );

        // Odd-length non-data chunk carries one pad byte; the walk skips it
        // and the data chunk after it is located correctly.
        let odd_list = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Chunk(b"LIST", b"INFOISFT0123456789abcdefghijklm".to_vec()), // 31 bytes
            TestChunk::Data {
                declared: data_declared,
                payload: payload.clone(),
            },
        ]);
        assert_eq!(b"INFOISFT0123456789abcdefghijklm".len() % 2, 1);
        let (samples, _) =
            read_mono_pcm16_16k(&odd_list).expect("odd LIST pad byte must be skipped");
        assert_eq!(samples, expected, "data located after the padded odd chunk");
    }

    /// A malformed third-party WAV whose `data` chunk DECLARES fewer bytes
    /// than it actually carries must still be read from the FIRST `data`
    /// chunk: the walk must not step into the payload and mistake payload
    /// bytes for another chunk id.
    ///
    /// Layout: RIFF/WAVE + a valid 16-byte fmt (PCM mono 16kHz 16-bit) +
    /// a data chunk whose size field says 4 while 12 bytes follow. The
    /// payload's bytes 4..8 carry a fake chunk id ("data" or "fmt ") and
    /// bytes 8..12 a fake size field — with a last-wins walk the payload
    /// bytes overwrite the real chunk (fake "data" → 0 samples, fake "fmt "
    /// → the real fmt chunk is lost and the file is rejected).
    #[test]
    fn wav_read_uses_the_first_data_chunk() {
        // Samples 0xFFF0 (-16) and 0x4000 (16384) → -16/32768 and 0.5.
        let mut payload = vec![0xF0u8, 0xFF, 0x00, 0x40];
        payload.extend_from_slice(b"data"); // fake chunk id
        payload.extend_from_slice(&0u32.to_le_bytes()); // fake size field
        let fake_data_id = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: 4,
                payload: payload.clone(),
            },
        ]);

        let mut payload = vec![0xF0u8, 0xFF, 0x00, 0x40];
        payload.extend_from_slice(b"fmt "); // fake chunk id
        payload.extend_from_slice(&16u32.to_le_bytes()); // fake size field
        let fake_fmt_id = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: 4,
                payload,
            },
        ]);

        // Both malformed shapes must read the SAME two samples out of the
        // first data chunk (min(declared 4, available 12) = 4 bytes = 2
        // samples) — asserted together so a single RED run shows both.
        let read = |bytes: &[u8]| read_mono_pcm16_16k(bytes).map(|(samples, _)| samples);
        let expected = vec![-16.0f32 / 32768.0, 0.5];
        assert_eq!(
            (read(&fake_data_id), read(&fake_fmt_id)),
            (Ok(expected.clone()), Ok(expected)),
            "a short-declared data chunk must be read from the first data chunk, \
             never from chunk-id bytes inside its own payload"
        );
    }

    /// Contracts 7/8 + all five error variants, including both degenerate
    /// fmt layouts (no fmt chunk; fmt body declaring < 16 bytes).
    #[test]
    fn wav_read_rejects_degenerate_layouts() {
        // TooShort: fewer than 12 bytes (not even the RIFF/WAVE descriptor).
        let err = read_mono_pcm16_16k(&[0u8; 11]).expect_err("11 bytes must be TooShort");
        assert_eq!(err, WavReadError::TooShort);

        // NotWav: 12+ bytes with wrong magic.
        let err = read_mono_pcm16_16k(&[0u8; 100]).expect_err("zero magic must be NotWav");
        assert_eq!(err, WavReadError::NotWav);

        // UnsupportedFormat: no fmt chunk at all.
        let no_fmt = build_wav(&[TestChunk::Data {
            declared: 4,
            payload: vec![0, 0, 0, 0],
        }]);
        let err =
            read_mono_pcm16_16k(&no_fmt).expect_err("missing fmt chunk must be UnsupportedFormat");
        assert_eq!(err, WavReadError::UnsupportedFormat);

        // UnsupportedFormat: fmt body declares only 10 bytes.
        let short_fmt = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()[..10].to_vec()),
            TestChunk::Data {
                declared: 4,
                payload: vec![0, 0, 0, 0],
            },
        ]);
        let err = read_mono_pcm16_16k(&short_fmt)
            .expect_err("fmt body declaring < 16 must be UnsupportedFormat");
        assert_eq!(err, WavReadError::UnsupportedFormat);

        // TooShort: fmt declares 16 but the file ends inside the fmt body.
        let cut = build_wav(&[TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k())]);
        let cut = &cut[..cut.len() - 4]; // chop the last 4 fmt bytes
        let err =
            read_mono_pcm16_16k(cut).expect_err("file ending inside the fmt body must be TooShort");
        assert_eq!(err, WavReadError::TooShort);

        // UnsupportedFormat: WAVE_FORMAT_EXTENSIBLE (0xFFFE) refused like
        // any non-PCM tag (same verdict as the old reader).
        let mut ext = fmt_pcm_mono_16k();
        ext[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes());
        let extensible = build_wav(&[
            TestChunk::Chunk(b"fmt ", ext),
            TestChunk::Data {
                declared: 4,
                payload: vec![0, 0, 0, 0],
            },
        ]);
        let err = read_mono_pcm16_16k(&extensible)
            .expect_err("WAVE_FORMAT_EXTENSIBLE must be UnsupportedFormat");
        assert_eq!(err, WavReadError::UnsupportedFormat);

        // UnsupportedFormat: each fmt field outside 16kHz mono 16-bit.
        let mut stereo = fmt_pcm_mono_16k();
        stereo[2..4].copy_from_slice(&2u16.to_le_bytes());
        let mut low_rate = fmt_pcm_mono_16k();
        low_rate[4..8].copy_from_slice(&8_000u32.to_le_bytes());
        let mut eight_bit = fmt_pcm_mono_16k();
        eight_bit[14..16].copy_from_slice(&8u16.to_le_bytes());
        for (label, body) in [
            ("stereo", stereo),
            ("rate 8kHz", low_rate),
            ("8-bit", eight_bit),
        ] {
            let wav = build_wav(&[
                TestChunk::Chunk(b"fmt ", body),
                TestChunk::Data {
                    declared: 4,
                    payload: vec![0, 0, 0, 0],
                },
            ]);
            let err =
                read_mono_pcm16_16k(&wav).expect_err(&format!("{label} must be UnsupportedFormat"));
            assert_eq!(err, WavReadError::UnsupportedFormat, "{label}");
        }

        // MissingDataChunk: a valid fmt but no data chunk.
        let no_data = build_wav(&[TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k())]);
        let err =
            read_mono_pcm16_16k(&no_data).expect_err("missing data chunk must be MissingDataChunk");
        assert_eq!(err, WavReadError::MissingDataChunk);

        // Contract 8: a chunk header truncated below 8 bytes ends the walk —
        // a half-written "data" id without its size field is MissingDataChunk.
        let mut half_header = build_wav(&[TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k())]);
        half_header.extend_from_slice(b"data");
        let err = read_mono_pcm16_16k(&half_header)
            .expect_err("truncated data header must be MissingDataChunk");
        assert_eq!(err, WavReadError::MissingDataChunk);

        // OddDataLength: the data chunk's effective length
        // (min(declared, available) = 3) is odd — never silently truncated.
        let odd = build_wav(&[
            TestChunk::Chunk(b"fmt ", fmt_pcm_mono_16k()),
            TestChunk::Data {
                declared: 3,
                payload: vec![1, 2, 3],
            },
        ]);
        let err =
            read_mono_pcm16_16k(&odd).expect_err("odd effective data length must be OddDataLength");
        assert_eq!(err, WavReadError::OddDataLength);
    }
}
