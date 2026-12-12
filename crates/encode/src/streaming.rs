use burli_core::{
    CompressError, Options,
    bits::BitWriter,
    format::{MAX_BLOCK_BITS, MIN_BLOCK_BITS},
};
use std::io::{self, Write};

/// `std::io::Write` Brotli stream encoder.
///
/// The encoder keeps match-finder workspace and bit-writer capacity while it
/// accepts chunks. It buffers up to one meta-block of input, so a write may
/// accept only part of the supplied slice. Call [`finish`](Self::finish) to
/// write the final empty meta-block and recover the wrapped writer.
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
    buffered: Vec<u8>,
    pending_output: Vec<u8>,
    pending_pos: usize,
    block_size: usize,
    input_pos: usize,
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
        let block_bits = options.block_bits().unwrap_or(MIN_BLOCK_BITS);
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
            buffered: Vec::new(),
            pending_output: Vec::new(),
            pending_pos: 0,
            block_size: 1_usize << block_bits,
            input_pos: 0,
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
    /// resumes where the writer failed.
    pub fn reset(&mut self, inner: W) -> Result<W, CompressError> {
        self.end_stream()?;
        let finished = core::mem::replace(&mut self.inner, inner);
        self.start_stream()?;
        Ok(finished)
    }

    /// Bytes this encoder holds on the heap: its match-finder tables made
    /// so far and its input and output buffers. The wrapped writer is not
    /// counted.
    pub fn heap_size(&self) -> usize {
        core::mem::size_of::<crate::encode::Workspace>()
            + self.workspace.heap_size()
            + self.writer.capacity()
            + self.buffered.capacity()
            + self.pending_output.capacity()
    }

    fn start_stream(&mut self) -> Result<(), CompressError> {
        self.writer.clear();
        self.buffered.clear();
        self.pending_output.clear();
        self.pending_pos = 0;
        self.input_pos = 0;
        self.ended = false;
        self.workspace.reset_stream();
        write_stream_header(&mut self.writer, &self.options)
    }

    /// Writes the rest of the stream. After a writer error, a repeated call
    /// resumes where the writer failed.
    fn end_stream(&mut self) -> Result<(), CompressError> {
        let failed = |_| CompressError::Format("failed to write compressed Brotli stream");
        if !self.ended {
            self.write_buffered_chunk().map_err(failed)?;
            crate::metablock::write_last_empty_meta_block(&mut self.writer)?;
            self.ended = true;
        }
        self.write_final_bytes().map_err(failed)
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

    fn write_meta_block(
        &mut self,
        input: &[u8],
        allow_cross_collector_shortcuts: bool,
    ) -> io::Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        let next_input_pos = self
            .input_pos
            .checked_add(input.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Brotli input overflow"))?;
        let result = if self.options.quality() == 0 {
            crate::metablock::write_uncompressed_meta_block(&mut self.writer, input)
        } else {
            crate::encode::write_stream_chunk_with_workspace(
                &mut self.writer,
                input,
                self.input_pos,
                allow_cross_collector_shortcuts,
                &self.options,
                &mut self.workspace,
            )
        };
        result.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.input_pos = next_input_pos;
        self.write_full_bytes()
    }

    fn write_buffered_chunk(&mut self) -> io::Result<()> {
        if self.buffered.is_empty() {
            return Ok(());
        }
        let mut chunk = core::mem::take(&mut self.buffered);
        let allow_shortcuts = self.input_pos == 0 && chunk.len() < self.block_size;
        let result = self.write_meta_block(&chunk, allow_shortcuts);
        // Keep the allocation for the next meta-block.
        chunk.clear();
        self.buffered = chunk;
        result
    }

    fn write_full_bytes(&mut self) -> io::Result<()> {
        self.write_pending_output()?;
        self.pending_output = self.writer.take_full_bytes();
        self.write_pending_output()
    }

    fn write_final_bytes(&mut self) -> io::Result<()> {
        self.write_pending_output()?;
        self.writer.finish_into(&mut self.pending_output);
        self.write_pending_output()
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
    if options.quality() == 0 {
        crate::metablock::write_window_bits(writer, options.window_bits())
    } else {
        crate::encode::write_stream_header(writer, options)
    }
}

impl<W: Write> Write for StreamEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Complete earlier writes before accepting any new input. An error
        // therefore always leaves the caller's current slice unconsumed.
        self.write_full_bytes()?;
        if self.buffered.len() == self.block_size {
            self.write_buffered_chunk()?;
        }
        let count = buf.len().min(self.block_size - self.buffered.len());
        self.input_pos
            .checked_add(self.buffered.len())
            .and_then(|pos| pos.checked_add(count))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Brotli input overflow"))?;
        self.buffered.extend_from_slice(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_full_bytes()?;
        self.write_buffered_chunk()?;
        if !self.writer.written_bits().is_multiple_of(8) {
            // A metadata block aligns the stream without terminating it.
            crate::metablock::write_empty_metadata_meta_block(&mut self.writer)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.write_full_bytes()?;
        }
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
        for quality in 0..=5 {
            let mut reused = StreamEncoder::new(Vec::new(), quality).unwrap();
            for (i, input) in inputs.iter().enumerate() {
                let mut fresh = StreamEncoder::new(Vec::new(), quality).unwrap();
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
                    "q{quality}, input {i}"
                );
                assert_eq!(burli_decode::decompress(&expected).unwrap(), *input);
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
    fn stream_encoder_keeps_only_tail_buffer() {
        let input = vec![3_u8; (1 << 16) * 2 + 7];
        let mut encoder = StreamEncoder::new(Vec::new(), 0).unwrap();

        encoder.write_all(&input).unwrap();

        assert_eq!(encoder.buffered.len(), 7);
        let encoded = encoder.finish().unwrap();
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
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
