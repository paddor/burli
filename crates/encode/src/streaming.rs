use burli_core::{
    CompressError, Options,
    bits::BitWriter,
    format::{MAX_BLOCK_BITS, MIN_BLOCK_BITS},
};
use std::io::{self, Write};

/// Block size, as log2 bytes, without [`Options::with_block_bits`]. Blocks
/// of 1 MiB cost fewer codes than smaller ones, and streams up to their
/// size take the one-shot path.
const DEFAULT_BLOCK_BITS: u8 = 20;

/// `std::io::Write` Brotli stream encoder.
///
/// The encoder keeps match-finder workspace and bit-writer capacity while it
/// accepts chunks. It buffers up to one block of input, 1 MiB unless the
/// options set block bits, so a write may accept only part of the supplied
/// slice, and output comes a block at a time. Each block copies from the
/// stream before it, up to the window size back, so the encoder keeps up
/// to two windows of input. Call [`finish`](Self::finish) to write the
/// final empty meta-block and recover the wrapped writer.
/// [`flush`](Write::flush) makes pending input decodable without ending the
/// stream. [`reset`](Self::reset) finishes the stream and starts another
/// one, keeping the workspace.
pub struct StreamEncoder<W> {
    inner: W,
    options: Options,
    writer: BitWriter,
    /// Boxed, so moving the encoder copies a few words instead of the
    /// workspace arrays.
    workspace: Box<crate::encode::Workspace>,
    /// Encoded input that later blocks copy from, then the buffered input
    /// from `start` on.
    window: Vec<u8>,
    start: usize,
    /// Where `window` starts in the stream, folded by
    /// [`fold_base`](crate::encode::fold_base) past 32 MiB.
    window_base: usize,
    pending_output: Vec<u8>,
    pending_pos: usize,
    block_size: usize,
    /// Whether the final meta-block is written, so a failed end of the
    /// stream can be repeated without writing it twice.
    ended: bool,
}

impl<W: Write> StreamEncoder<W> {
    /// Create a stream encoder for `quality`.
    ///
    /// # Errors
    ///
    /// Returns [`CompressError::InvalidQuality`] outside Brotli's quality range.
    pub fn new(inner: W, quality: u8) -> Result<Self, CompressError> {
        Self::with_options(inner, Options::default().with_quality(quality)?)
    }

    /// Create a stream encoder with explicit [`Options`].
    ///
    /// # Errors
    ///
    /// Returns an error for invalid block bits or unsupported encoder options.
    pub fn with_options(inner: W, options: Options) -> Result<Self, CompressError> {
        let block_bits = options.block_bits().unwrap_or(DEFAULT_BLOCK_BITS);
        if !(MIN_BLOCK_BITS..=MAX_BLOCK_BITS).contains(&block_bits) {
            return Err(CompressError::InvalidBlockBits(block_bits));
        }
        let mut writer = BitWriter::new();
        write_stream_header(&mut writer, &options)?;
        Ok(Self {
            inner,
            options,
            writer,
            workspace: Box::default(),
            window: Vec::new(),
            start: 0,
            window_base: 0,
            pending_output: Vec::new(),
            pending_pos: 0,
            block_size: 1_usize << block_bits,
            ended: false,
        })
    }

    /// Return current options.
    pub const fn options(&self) -> &Options {
        &self.options
    }

    /// Finish the Brotli stream and return the wrapped writer.
    ///
    /// # Errors
    ///
    /// Returns an error if writing to the wrapped writer fails.
    pub fn finish(mut self) -> Result<W, CompressError> {
        self.end_stream()?;
        Ok(self.inner)
    }

    /// Finish the Brotli stream, start a new one into `inner` with the same
    /// options, and return the writer that holds the finished stream.
    ///
    /// The encoder keeps its match-finder workspace and buffers, so short
    /// streams in a row skip their allocation and zeroing.
    ///
    /// # Errors
    ///
    /// Returns an error if writing to the wrapped writer fails. The encoder
    /// then keeps the unfinished stream and its writer, and a repeated call
    /// resumes where the writer failed. Writes and flushes fail until then.
    pub fn reset(&mut self, inner: W) -> Result<W, CompressError> {
        self.end_stream()?;
        let finished = core::mem::replace(&mut self.inner, inner);
        self.start_stream()?;
        Ok(finished)
    }

    /// Bytes this encoder holds on the heap: its match-finder tables made
    /// so far, its window of input, and its output buffers. The wrapped
    /// writer is not counted.
    pub fn heap_size(&self) -> usize {
        core::mem::size_of::<crate::encode::Workspace>()
            + self.workspace.heap_size()
            + self.writer.capacity()
            + self.window.capacity()
            + self.pending_output.capacity()
    }

    fn start_stream(&mut self) -> Result<(), CompressError> {
        self.writer.clear();
        self.window.clear();
        self.start = 0;
        self.window_base = 0;
        self.pending_output.clear();
        self.pending_pos = 0;
        self.ended = false;
        self.workspace.reset_stream();
        write_stream_header(&mut self.writer, &self.options)
    }

    /// Writes the rest of the stream. After a writer error, a repeated call
    /// resumes where the writer failed.
    fn end_stream(&mut self) -> Result<(), CompressError> {
        let failed = |_| CompressError::Format("failed to write compressed Brotli stream");
        if !self.ended {
            // The last block and the end of the stream go out in one write.
            self.encode_buffered_block(true).map_err(failed)?;
            crate::metablock::write_last_empty_meta_block(&mut self.writer)?;
            self.writer.align_to_byte()?;
            self.ended = true;
        }
        self.write_full_bytes().map_err(failed)
    }

    /// Return the wrapped writer without writing stream termination.
    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Return a reference to the wrapped writer.
    pub const fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Return a mutable reference to the wrapped writer, for example to take
    /// the bytes written so far out of a `Vec<u8>`. Writing to it directly
    /// corrupts the stream.
    pub const fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Encodes the buffered input into the bit writer. `ending` says the
    /// stream ends after it.
    fn encode_buffered_block(&mut self, ending: bool) -> io::Result<()> {
        if self.start == self.window.len() {
            return Ok(());
        }
        let result = if ending && self.window_base == 0 && self.start == 0 {
            // The whole stream in one block, as one-shot compression
            // writes it, with the small-input paths and tables.
            crate::encode::write_stream_chunk_with_workspace(
                &mut self.writer,
                &self.window,
                0,
                self.window.len() < self.block_size,
                &self.options,
                &mut self.workspace,
            )
        } else {
            self.slide_window();
            crate::encode::write_stream_history_chunk(
                &mut self.writer,
                &self.window,
                self.start,
                self.window_base,
                &self.options,
                &mut self.workspace,
            )
        };
        result.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.start = self.window.len();
        Ok(())
    }

    /// Drops encoded input from the front of the window once it holds
    /// more than two windows of it, keeping at least one. A window's worth
    /// of input moves for each window encoded.
    fn slide_window(&mut self) {
        let window_size = 1_usize << self.options.window_bits();
        if self.start <= 2 * window_size {
            return;
        }
        let shift = (self.start - window_size) / crate::encode::HISTORY_SHIFT_STEP
            * crate::encode::HISTORY_SHIFT_STEP;
        if shift == 0 {
            return;
        }
        self.window.drain(..shift);
        self.start -= shift;
        self.window_base = crate::encode::fold_base(self.window_base + shift);
        self.workspace.rebase_history(shift);
    }

    /// The most input the window holds: encoded input up to the limit of
    /// [`slide_window`](Self::slide_window), a block encoded past it, and
    /// the next block.
    fn max_window_len(&self) -> usize {
        let window_size = 1_usize << self.options.window_bits();
        (2 * window_size).max(window_size + crate::encode::HISTORY_SHIFT_STEP) + 2 * self.block_size
    }

    fn write_full_bytes(&mut self) -> io::Result<()> {
        self.write_pending_output()?;
        // The writer goes on in the emptied buffer, so the output of each
        // block reuses one of two allocations.
        self.writer.swap_full_bytes(&mut self.pending_output);
        self.write_pending_output()
    }

    /// Fails once the stream's last meta-block is written, after a failed
    /// [`reset`](Self::reset): input after it would not decode.
    fn check_not_ended(&self) -> io::Result<()> {
        if self.ended {
            return Err(io::Error::other(
                "Brotli stream ended by a failed reset; repeat the reset",
            ));
        }
        Ok(())
    }

    fn write_pending_output(&mut self) -> io::Result<()> {
        while self.pending_pos < self.pending_output.len() {
            match self.inner.write(&self.pending_output[self.pending_pos..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write compressed Brotli stream",
                    ));
                }
                Ok(count) => self.pending_pos += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.pending_output.clear();
        self.pending_pos = 0;
        Ok(())
    }
}

fn write_stream_header(writer: &mut BitWriter, options: &Options) -> Result<(), CompressError> {
    crate::encode::write_stream_header(writer, options)
}

impl<W: Write> Write for StreamEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_not_ended()?;
        // Complete earlier writes before accepting any new input. An error
        // therefore always leaves the caller's current slice unconsumed.
        self.write_full_bytes()?;
        if self.window.len() - self.start == self.block_size {
            self.encode_buffered_block(false)?;
            self.write_full_bytes()?;
        }
        let count = buf
            .len()
            .min(self.block_size - (self.window.len() - self.start));
        let len = self.window.len();
        if self.window.capacity() - len < count {
            // Grow as a `Vec` does, but not past what the window can hold.
            let target = (2 * self.window.capacity())
                .min(self.max_window_len())
                .max(len + count);
            self.window.reserve_exact(target - len);
        }
        self.window.extend_from_slice(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_not_ended()?;
        self.encode_buffered_block(false)?;
        if !self.writer.written_bits().is_multiple_of(8) {
            // A metadata block aligns the stream without terminating it.
            crate::metablock::write_empty_metadata_meta_block(&mut self.writer)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
        // The block and its alignment go out in one write.
        self.write_full_bytes()?;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn stream_encoder_flush_exposes_pending_bytes() {
        for quality in 0..=5 {
            let mut encoder = StreamEncoder::new(Vec::new(), quality).unwrap();
            let mut expected = Vec::new();
            for len in [0, 1, 7, 32, 4096, (1 << 16) + 7] {
                let input: Vec<_> = b"hello hello streaming Brotli"
                    .iter()
                    .copied()
                    .cycle()
                    .take(len)
                    .collect();
                encoder.write_all(&input).unwrap();
                expected.extend_from_slice(&input);
                encoder.flush().unwrap();

                assert_ne!(encoder.inner, b"");
                let mut decoder =
                    burli_decode::streaming::StreamDecoder::new(encoder.inner.as_slice());
                let mut decoded = vec![0; expected.len()];
                decoder.read_exact(&mut decoded).unwrap();
                assert_eq!(decoded, expected, "q{quality}, len {len}");
                assert!(burli_decode::decompress(&encoder.inner).is_err());

                let before = encoder.inner.len();
                encoder.flush().unwrap();
                assert_eq!(encoder.inner.len(), before);
            }
            let encoded = encoder.finish().unwrap();
            assert_eq!(burli_decode::decompress(&encoded).unwrap(), expected);
        }
    }

    /// Blocks of 64 KiB, so that inputs of a few blocks stay small, and the
    /// default.
    const BLOCK_BITS: [Option<u8>; 2] = [Some(16), None];

    fn encoder<W: Write>(inner: W, quality: u8, block_bits: Option<u8>) -> StreamEncoder<W> {
        let options = Options::default()
            .with_quality(quality)
            .unwrap()
            .with_block_bits(block_bits)
            .unwrap();
        StreamEncoder::with_options(inner, options).unwrap()
    }

    #[test]
    fn reset_streams_match_fresh_encoders() {
        let inputs: Vec<Vec<u8>> = [0, 1, 100, 5_000, (1 << 16) + 9, 200_000]
            .iter()
            .map(|&len| {
                b"reset me, reset me not, "
                    .iter()
                    .copied()
                    .cycle()
                    .take(len)
                    .collect()
            })
            .collect();
        for (quality, block_bits) in (0..=5).flat_map(|q| BLOCK_BITS.map(|b| (q, b))) {
            let mut reused = encoder(Vec::new(), quality, block_bits);
            for (i, input) in inputs.iter().enumerate() {
                let mut fresh = encoder(Vec::new(), quality, block_bits);
                fresh.write_all(input).unwrap();
                reused.write_all(input).unwrap();
                if i % 2 == 1 {
                    fresh.flush().unwrap();
                    reused.flush().unwrap();
                }
                let expected = fresh.finish().unwrap();
                assert_eq!(
                    reused.reset(Vec::new()).unwrap(),
                    expected,
                    "q{quality}, block {block_bits:?}, input {i}"
                );
                assert_eq!(burli_decode::decompress(&expected).unwrap(), *input);
            }
        }
    }

    #[test]
    fn streams_after_reset_skip_stale_history() {
        let text = b"stale tables, stale tables, fresh stream ".repeat(8_000);
        let random: Vec<u8> = (0..70_000_u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for (quality, block_bits) in (0..=5).flat_map(|q| BLOCK_BITS.map(|b| (q, b))) {
            let mut reused = encoder(Vec::new(), quality, block_bits);
            // A flush cuts the stream into blocks of history.
            reused.write_all(&text[..100_000]).unwrap();
            reused.flush().unwrap();
            reused.write_all(&text[100_000..]).unwrap();
            drop(reused.reset(Vec::new()).unwrap());
            // The first blocks skip the matchers: a few bytes, then bytes
            // that look incompressible. The text after them must not match
            // the positions of the stream before.
            let streams: [&[&[u8]]; 2] = [&[&text[..6], &text], &[&random, &text]];
            for parts in streams {
                let mut fresh = encoder(Vec::new(), quality, block_bits);
                for part in parts {
                    fresh.write_all(part).unwrap();
                    fresh.flush().unwrap();
                    reused.write_all(part).unwrap();
                    reused.flush().unwrap();
                }
                let expected = fresh.finish().unwrap();
                assert_eq!(reused.reset(Vec::new()).unwrap(), expected, "q{quality}");
                assert_eq!(burli_decode::decompress(&expected).unwrap(), parts.concat());
            }
        }
    }

    /// Fails the first write after `fail_at` bytes, then accepts everything.
    struct FailOnce {
        bytes: Vec<u8>,
        fail_at: usize,
        failed: bool,
    }

    impl Write for FailOnce {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if !self.failed && self.bytes.len() + buf.len() > self.fail_at {
                self.failed = true;
                return Err(io::Error::other("disk full"));
            }
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writes_after_a_failed_reset() {
        let failing = |fail_at| FailOnce {
            bytes: Vec::new(),
            fail_at,
            failed: false,
        };
        for (quality, block_bits) in (0..=5).flat_map(|q| BLOCK_BITS.map(|b| (q, b))) {
            for input in [b"one block ".repeat(100), b"two blocks ".repeat(8000)] {
                let mut probe = encoder(Vec::new(), quality, block_bits);
                probe.write_all(&input).unwrap();
                let before_reset = probe.get_ref().len();
                let expected = probe.finish().unwrap();
                // Fail in the last block with data, then in the stream end.
                for fail_at in [before_reset, expected.len() - 1] {
                    let label = format!(
                        "q{quality}, block {block_bits:?}, {} bytes, fail at {fail_at}",
                        input.len()
                    );
                    let mut stream = encoder(failing(fail_at), quality, block_bits);
                    stream.write_all(&input).unwrap();
                    assert!(stream.reset(failing(usize::MAX)).is_err(), "{label}");
                    // The end of the stream is encoded before any of it is
                    // written, so input after it would not decode.
                    assert!(stream.write(b"more").is_err(), "{label}");
                    assert!(stream.flush().is_err(), "{label}");
                    let finished = stream.reset(failing(usize::MAX)).unwrap();
                    let decoded = burli_decode::decompress(&finished.bytes).unwrap();
                    assert!(decoded == input, "{label}");
                }
            }
        }
    }

    #[test]
    fn failed_reset_resumes_when_repeated() {
        let input = b"retry the end of the stream ".repeat(3000);
        for quality in [0, 1, 5] {
            let mut fresh = StreamEncoder::new(Vec::new(), quality).unwrap();
            fresh.write_all(&input).unwrap();
            let expected = fresh.finish().unwrap();
            for fail_at in [0, 1, expected.len() / 2, expected.len() - 1] {
                let writer = FailOnce {
                    bytes: Vec::new(),
                    fail_at,
                    failed: false,
                };
                let mut encoder = StreamEncoder::new(writer, quality).unwrap();
                // Writes may hit the failure too; repeat them like the reset.
                let mut rest = &input[..];
                while !rest.is_empty() {
                    if let Ok(count) = encoder.write(rest) {
                        rest = &rest[count..];
                    }
                }
                let next = || FailOnce {
                    bytes: Vec::new(),
                    fail_at: usize::MAX,
                    failed: true,
                };
                let finished = match encoder.reset(next()) {
                    Ok(finished) => finished,
                    Err(_) => encoder.reset(next()).unwrap(),
                };
                assert!(finished.failed);
                assert_eq!(finished.bytes, expected, "q{quality}, fail at {fail_at}");
            }
        }
    }

    #[test]
    fn stream_encoder_buffers_only_the_tail() {
        let input = vec![3_u8; (1 << DEFAULT_BLOCK_BITS) * 2 + 7];
        let mut encoder = StreamEncoder::new(Vec::new(), 0).unwrap();

        encoder.write_all(&input).unwrap();

        assert_eq!(encoder.window.len() - encoder.start, 7);
        let encoded = encoder.finish().unwrap();
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    /// Bytes of an xorshift generator.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, limit: usize) -> usize {
            (self.next() % limit as u64) as usize
        }

        fn letters(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| b'a' + self.below(26) as u8).collect()
        }
    }

    #[test]
    fn stream_blocks_copy_from_earlier_blocks() {
        // Random letters repeat no strings, so only the second block copies.
        let block = Rng(7).letters(1 << 16);
        let input = [&block[..], &block[..]].concat();
        for quality in 0..=5 {
            let mut encoder = encoder(Vec::new(), quality, Some(16));
            encoder.write_all(&input).unwrap();
            let encoded = encoder.finish().unwrap();
            assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
            // About 4.7 bits a letter for the first block.
            assert!(
                encoded.len() < 44_000,
                "q{quality}: {} bytes",
                encoded.len()
            );
        }
    }

    fn q0_stream(chunks: &[&[u8]], flush: bool) -> Vec<u8> {
        let mut encoder = StreamEncoder::new(Vec::new(), 0).unwrap();
        for chunk in chunks {
            encoder.write_all(chunk).unwrap();
            if flush {
                encoder.flush().unwrap();
            }
        }
        let encoded = encoder.finish().unwrap();
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), chunks.concat());
        encoded
    }

    #[test]
    fn q0_flushed_small_body_matches_whole() {
        let body = b"<li><a href=\"/en-US/docs/Web\">Web</a></li>\n".repeat(16);
        let whole = q0_stream(&[&body], false);
        let flushed = q0_stream(&[&body], true);
        // The flush adds at most an empty metadata meta-block.
        assert!(
            flushed.len() <= whole.len() + 2,
            "flushed {} bytes, whole {}",
            flushed.len(),
            whole.len()
        );
    }

    #[test]
    fn q0_blocks_copy_from_a_small_first_block() {
        // Random letters repeat no strings, so only the second write copies.
        // It starts mid-block: empty table entries stand for position 0.
        let block = Rng(11).letters(4096);
        let first = q0_stream(&[&block], true);
        let both = q0_stream(&[&block, &block[1000..]], true);
        assert!(
            both.len() < first.len() + 400,
            "first {} bytes, both {}",
            first.len(),
            both.len()
        );
    }

    /// Text-like input of random letters, earlier strings again from near
    /// and far back, and random bytes.
    fn mixed_input(rng: &mut Rng, len: usize) -> Vec<u8> {
        let mut input = Vec::with_capacity(len + 100_000);
        while input.len() < len {
            match rng.below(8) {
                0..=2 => {
                    let len = 1 + rng.below(2_000);
                    let letters = rng.letters(len);
                    input.extend_from_slice(&letters);
                }
                3..=6 if input.len() > 4 => {
                    let distance = 1 + rng.below(input.len().min(1 << 20));
                    let copy_len = 4 + rng.below(500);
                    for _ in 0..copy_len {
                        input.push(input[input.len() - distance]);
                    }
                }
                _ => {
                    let random_len = 1 + rng.below(70_000);
                    input.extend((0..random_len).map(|_| rng.next() as u8));
                }
            }
        }
        input
    }

    /// A stream long enough for its window base to fold decodes, on each
    /// encoder path.
    #[test]
    fn streams_past_the_base_fold_round_trip() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let input = mixed_input(&mut rng, 38 << 20);
        for quality in [0, 1, 3, 5] {
            let options = Options::default()
                .with_quality(quality)
                .unwrap()
                .with_window_bits(16)
                .unwrap()
                .with_block_bits(Some(16))
                .unwrap();
            let mut encoder = StreamEncoder::with_options(Vec::new(), options).unwrap();
            for chunk in input.chunks(1 << 20) {
                encoder.write_all(chunk).unwrap();
            }
            // The window holds the last bytes of the input; its base is
            // folded below where they start.
            assert!(encoder.window_base < input.len() - encoder.window.len());
            let encoded = encoder.finish().unwrap();
            assert!(
                burli_decode::decompress(&encoded).unwrap() == input,
                "q{quality}"
            );
        }
    }

    #[test]
    fn stream_round_trips_writes_and_flushes() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let input = mixed_input(&mut rng, 1_300_000);
        for quality in 0..=5 {
            for (window_bits, block_bits) in [(16, None), (19, Some(16)), (22, Some(17))] {
                let options = Options::default()
                    .with_quality(quality)
                    .unwrap()
                    .with_window_bits(window_bits)
                    .unwrap()
                    .with_block_bits(block_bits)
                    .unwrap();
                let mut encoder = StreamEncoder::with_options(Vec::new(), options).unwrap();
                let mut rest = &input[..];
                while !rest.is_empty() {
                    let len = rest.len().min(1 + rng.below(100_000));
                    encoder.write_all(&rest[..len]).unwrap();
                    rest = &rest[len..];
                    if rng.below(4) == 0 {
                        encoder.flush().unwrap();
                    }
                }
                // Small windows slide, and the window stays bounded.
                assert!(encoder.window.capacity() <= encoder.max_window_len());
                assert_eq!(encoder.window_base > 0, window_bits < 22);
                let encoded = encoder.finish().unwrap();
                assert!(
                    burli_decode::decompress(&encoded).unwrap() == input,
                    "q{quality}, window {window_bits}, block {block_bits:?}"
                );
            }
        }
    }

    #[test]
    fn stream_encoder_q5_round_trips_multiple_chunks() {
        let input = b"abcdefghijklmnopqrstuvwxyz0123456789".repeat(4096);
        let mut encoder = StreamEncoder::new(Vec::new(), 5).unwrap();

        encoder.write_all(&input[..10_000]).unwrap();
        encoder.write_all(&input[10_000..]).unwrap();
        let encoded = encoder.finish().unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }
}
