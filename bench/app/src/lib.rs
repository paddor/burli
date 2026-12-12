//! Stand-in for an application's library crate.
//!
//! `burli_perf_verify` calls burli through this crate, so burli's generic
//! and `#[inline]` code compiles in a library crate, as in applications.
//! Compiled in the gate binary instead, the compiler could specialize the
//! codec on the gate's own calls.

#![forbid(unsafe_code)]

use std::io::{self, Read as _, Write as _};

use burli::{BurliError, DecodeStatus, PushDecoder, StreamDecoder, StreamEncoder};

/// [`burli::compress`].
pub fn compress(input: &[u8], quality: u8) -> Vec<u8> {
    burli::compress(input, quality).expect("compress")
}

/// [`burli::compress_into`], appending to `output`.
pub fn compress_into(input: &[u8], quality: u8, output: &mut Vec<u8>) -> usize {
    burli::compress_into(input, output, quality).expect("compress_into")
}

/// [`burli::Compressor`].
pub struct Compressor(burli::Compressor);

impl Compressor {
    /// Create a compressor for `quality`.
    pub fn new(quality: u8) -> Self {
        Self(burli::Compressor::new(quality).expect("quality"))
    }

    /// [`burli::Compressor::compress_into`], appending to `output`.
    pub fn compress_into(&mut self, input: &[u8], output: &mut Vec<u8>) -> usize {
        self.0.compress_into(input, output).expect("compress_into")
    }
}

/// One kept [`StreamEncoder`], one stream per input, ended with
/// [`StreamEncoder::reset`].
pub struct StreamCompressor(StreamEncoder<Vec<u8>>);

impl StreamCompressor {
    /// Create a stream encoder for `quality`.
    pub fn new(quality: u8) -> Self {
        Self(StreamEncoder::new(Vec::new(), quality).expect("quality"))
    }

    /// Writes `input` `chunk` bytes at a time and returns its stream.
    pub fn compress(&mut self, input: &[u8], chunk: usize) -> Vec<u8> {
        for part in input.chunks(chunk) {
            self.0.write_all(part).expect("write");
        }
        self.0.reset(Vec::new()).expect("reset")
    }
}

/// A new [`StreamEncoder`] into a `Vec`, written `chunk` bytes at a time.
pub fn stream_compress(input: &[u8], quality: u8, chunk: usize) -> Vec<u8> {
    let mut encoder = StreamEncoder::new(Vec::new(), quality).expect("quality");
    for part in input.chunks(chunk) {
        encoder.write_all(part).expect("write");
    }
    encoder.finish().expect("finish")
}

/// [`burli::decompress`].
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, BurliError> {
    burli::decompress(input)
}

/// [`burli::decompress_into`], appending to `output`.
pub fn decompress_into(input: &[u8], output: &mut Vec<u8>) -> Result<usize, BurliError> {
    burli::decompress_into(input, output)
}

/// [`burli::decompress_into_slice`].
pub fn decompress_into_slice(input: &[u8], output: &mut [u8]) -> Result<usize, BurliError> {
    burli::decompress_into_slice(input, output)
}

/// [`burli::Decompressor`].
#[derive(Default)]
pub struct Decompressor(burli::Decompressor);

impl Decompressor {
    /// Create a decompressor.
    pub fn new() -> Self {
        Self(burli::Decompressor::new())
    }

    /// [`burli::Decompressor::decompress_into`], appending to `output`.
    pub fn decompress_into(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
    ) -> Result<usize, BurliError> {
        self.0.decompress_into(input, output)
    }

    /// [`burli::Decompressor::decompress_into_slice`].
    pub fn decompress_into_slice(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, BurliError> {
        self.0.decompress_into_slice(input, output)
    }
}

/// A new [`PushDecoder`] fed `chunk` input bytes at a time, writing through
/// a `room`-byte buffer that is appended to `output`, as a network reader
/// does.
pub fn push_decompress(
    input: &[u8],
    chunk: usize,
    room: &mut [u8],
    output: &mut Vec<u8>,
) -> Result<usize, BurliError> {
    let before = output.len();
    let mut decoder = PushDecoder::new();
    let mut offset = 0;
    loop {
        let end = (offset + chunk).min(input.len());
        let progress = decoder.decompress(&input[offset..end], room)?;
        offset += progress.consumed;
        output.extend_from_slice(&room[..progress.written]);
        match progress.status {
            DecodeStatus::Finished => return Ok(output.len() - before),
            DecodeStatus::NeedsInput if offset == input.len() => {
                return Err(BurliError::Format("truncated stream"));
            }
            DecodeStatus::NeedsInput | DecodeStatus::NeedsOutput => {}
        }
    }
}

/// A new [`StreamDecoder`] over `input`, `read_to_end` into `output`.
pub fn stream_decompress(input: &[u8], output: &mut Vec<u8>) -> io::Result<usize> {
    StreamDecoder::new(input).read_to_end(output)
}
