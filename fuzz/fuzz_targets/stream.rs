#![no_main]
//! `StreamEncoder` with options, writes, flushes, and resets the input
//! picks. After each flush, the stream so far decodes to the input so far,
//! and each finished stream decodes with burli and rust-brotli.

use std::io::{Read, Write};

use burli::{DecodeStatus, Options, PushDecoder, StreamEncoder};
use libfuzzer_sys::fuzz_target;

/// Streams stop growing here, to keep runs short.
const MAX_STREAM: usize = 4 << 20;

struct Ops<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Ops<'_> {
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn bytes(&mut self, len: usize) -> &[u8] {
        let end = (self.pos + len).min(self.data.len());
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        bytes
    }
}

/// Feeds `input`, more of a stream, to `decoder`, and appends the output.
fn push(decoder: &mut PushDecoder, mut input: &[u8], out: &mut Vec<u8>) {
    let mut room = vec![0; 1 << 16];
    loop {
        let progress = decoder.decompress(input, &mut room).unwrap();
        out.extend_from_slice(&room[..progress.written]);
        input = &input[progress.consumed..];
        match progress.status {
            DecodeStatus::NeedsInput if input.is_empty() => return,
            DecodeStatus::Finished => {
                assert!(input.is_empty(), "bytes after the stream end");
                return;
            }
            _ => {}
        }
    }
}

fn assert_decodes(encoded: &[u8], input: &[u8]) {
    assert!(burli::decompress(encoded).unwrap() == input, "burli");
    let mut decoded = Vec::new();
    rust_brotli::Decompressor::new(encoded, 4096)
        .read_to_end(&mut decoded)
        .unwrap();
    assert!(decoded == input, "rust-brotli");
}

fuzz_target!(|data: &[u8]| {
    let mut ops = Ops { data, pos: 0 };
    let (Some(quality), Some(window), Some(block)) = (ops.byte(), ops.byte(), ops.byte()) else {
        return;
    };
    let block_bits = (block % 10 != 0).then_some(16 + block % 9);
    let options = Options::default()
        .with_quality(quality % 6)
        .unwrap()
        .with_window_bits(10 + window % 15)
        .unwrap()
        .with_block_bits(block_bits)
        .unwrap();
    let mut encoder = StreamEncoder::with_options(Vec::new(), options).unwrap();
    let mut decoder = PushDecoder::new();
    let mut decoded = Vec::new();
    // The input of the current stream, and how much of the encoder's
    // output the decoder has.
    let mut stream = Vec::new();
    let mut fed = 0;
    while let Some(op) = ops.byte() {
        match op % 8 {
            0 => {
                encoder.flush().unwrap();
                let out = encoder.get_ref();
                push(&mut decoder, &out[fed..], &mut decoded);
                fed = out.len();
                assert!(decoded == stream, "flushed stream");
            }
            1 => {
                let finished = encoder.reset(Vec::new()).unwrap();
                assert_decodes(&finished, &stream);
                push(&mut decoder, &finished[fed..], &mut decoded);
                assert!(decoder.is_finished());
                decoder = PushDecoder::new();
                decoded.clear();
                stream.clear();
                fed = 0;
            }
            2 | 3 => {
                // Bytes of the input.
                let len = usize::from(ops.byte().unwrap_or(0)) << (op >> 6);
                let chunk = ops.bytes(len);
                encoder.write_all(chunk).unwrap();
                stream.extend_from_slice(chunk);
            }
            _ => {
                // A run that repeats earlier bytes of the stream, up to 4 MiB
                // back and 32 KiB long, so blocks copy from far back and
                // small windows slide.
                let (Some(distance), Some(len)) = (ops.byte(), ops.byte()) else {
                    break;
                };
                if stream.is_empty() {
                    continue;
                }
                let distance = 1 + (usize::from(distance) << (2 * (op % 8))) % stream.len();
                let len = (usize::from(len) + 1) << (op >> 5);
                let from = stream.len() - distance;
                let chunk: Vec<u8> = (0..len).map(|i| stream[from + i % distance]).collect();
                encoder.write_all(&chunk).unwrap();
                stream.extend_from_slice(&chunk);
            }
        }
        if stream.len() > MAX_STREAM {
            break;
        }
    }
    let finished = encoder.finish().unwrap();
    assert_decodes(&finished, &stream);
});
