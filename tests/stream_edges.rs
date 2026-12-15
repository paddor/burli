//! `StreamEncoder` edge cases: flushes, resets, window and block sizes,
//! empty streams, and writers that fail and recover.
#![cfg(feature = "std")]

use std::io::{self, Read, Write};

use burli::{DecodeStatus, Options, PushDecoder, StreamEncoder};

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
}

/// Text-like input: random words, strings again from near and far back,
/// and random bytes.
fn mixed_input(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut input = Vec::with_capacity(len + 70_000);
    while input.len() < len {
        match rng.below(8) {
            0..=2 => {
                for _ in 0..=rng.below(200) {
                    input.extend((0..=rng.below(8)).map(|_| b'a' + rng.below(26) as u8));
                    input.push(b' ');
                }
            }
            3..=6 if input.len() > 4 => {
                let distance = 1 + rng.below(input.len());
                for _ in 0..4 + rng.below(500) {
                    input.push(input[input.len() - distance]);
                }
            }
            _ => input.extend((0..=rng.below(20_000)).map(|_| rng.next() as u8)),
        }
    }
    input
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

/// Decodes a whole stream with both decoders.
fn assert_decodes(encoded: &[u8], input: &[u8], label: &str) {
    assert!(
        burli::decompress(encoded).unwrap() == input,
        "burli: {label}"
    );
    let mut decoded = Vec::new();
    rust_brotli::Decompressor::new(encoded, 4096)
        .read_to_end(&mut decoded)
        .unwrap();
    assert!(decoded == input, "rust-brotli: {label}");
}

/// Streams in writes of random sizes, with random flushes and resets. After
/// each flush, the stream so far decodes to the input so far.
#[test]
fn random_writes_flushes_and_resets_round_trip() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    // Windows from the smallest up, with blocks larger than the window, and
    // streams long enough that windows up to 2^18 slide.
    let configs: [(u8, Option<u8>, usize); 6] = [
        (10, None, 600_000),
        (12, Some(16), 600_000),
        (16, None, 600_000),
        (18, Some(17), 900_000),
        (22, None, 300_000),
        (24, Some(24), 300_000),
    ];
    for quality in 0..=5 {
        for (window_bits, block_bits, len) in configs {
            let options = Options::default()
                .with_quality(quality)
                .unwrap()
                .with_window_bits(window_bits)
                .unwrap()
                .with_block_bits(block_bits)
                .unwrap();
            let label = format!("q{quality} window {window_bits} block {block_bits:?}");
            let input = mixed_input(&mut rng, len);
            let mut encoder = StreamEncoder::with_options(Vec::new(), options).unwrap();
            let mut decoder = PushDecoder::new();
            let mut decoded = Vec::new();
            // Where the current stream starts in `input`, and how much of
            // the encoder's output the decoder has.
            let mut stream_start = 0;
            let mut fed = 0;
            let mut pos = 0;
            let mut streams = 0;
            while pos < input.len() {
                let len = match rng.below(4) {
                    0 => rng.below(40),
                    1 => rng.below(5_000),
                    _ => rng.below(150_000),
                }
                .min(input.len() - pos);
                encoder.write_all(&input[pos..pos + len]).unwrap();
                pos += len;
                match rng.below(12) {
                    0..=3 => {
                        encoder.flush().unwrap();
                        let out = encoder.get_ref();
                        push(&mut decoder, &out[fed..], &mut decoded);
                        fed = out.len();
                        assert!(
                            decoded == input[stream_start..pos],
                            "{label}: flushed stream {streams} at {pos}"
                        );
                    }
                    4 => {
                        let finished = encoder.reset(Vec::new()).unwrap();
                        assert_decodes(&finished, &input[stream_start..pos], &label);
                        push(&mut decoder, &finished[fed..], &mut decoded);
                        assert!(decoder.is_finished(), "{label}: stream {streams}");
                        decoder = PushDecoder::new();
                        decoded.clear();
                        stream_start = pos;
                        fed = 0;
                        streams += 1;
                    }
                    _ => {}
                }
            }
            let finished = encoder.finish().unwrap();
            assert_decodes(&finished, &input[stream_start..], &label);
        }
    }
}

#[test]
fn empty_writes_flushes_and_streams() {
    for quality in 0..=5 {
        let label = format!("q{quality}");
        let encoder = StreamEncoder::new(Vec::new(), quality).unwrap();
        assert_decodes(&encoder.finish().unwrap(), b"", &label);

        let mut encoder = StreamEncoder::new(Vec::new(), quality).unwrap();
        assert_eq!(encoder.write(b"").unwrap(), 0);
        encoder.flush().unwrap();
        encoder.flush().unwrap();
        let empty = encoder.reset(Vec::new()).unwrap();
        assert_decodes(&empty, b"", &label);

        // Single bytes, each flushed, then a flush with nothing new.
        for byte in b"abcab" {
            encoder.write_all(&[*byte]).unwrap();
            encoder.flush().unwrap();
        }
        encoder.flush().unwrap();
        assert_decodes(&encoder.finish().unwrap(), b"abcab", &label);
    }
}

/// A writer that refuses some calls, as a non-blocking socket does, takes
/// part of others, and is interrupted now and then.
struct FlakyWriter {
    out: Vec<u8>,
    calls: usize,
}

impl Write for FlakyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        match self.calls % 5 {
            0 => Err(io::ErrorKind::WouldBlock.into()),
            1 => Err(io::ErrorKind::Interrupted.into()),
            _ => {
                let count = buf.len().min(1 + self.calls % 700);
                self.out.extend_from_slice(&buf[..count]);
                Ok(count)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.calls += 1;
        if self.calls.is_multiple_of(3) {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}

fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> T {
    loop {
        match op() {
            Ok(value) => return value,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("{error}"),
        }
    }
}

#[test]
fn writes_and_flushes_resume_after_writer_errors() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let input = mixed_input(&mut rng, 400_000);
    for quality in 0..=5 {
        let options = Options::default()
            .with_quality(quality)
            .unwrap()
            .with_window_bits(16)
            .unwrap();
        let writer = FlakyWriter {
            out: Vec::new(),
            calls: 0,
        };
        let mut encoder = StreamEncoder::with_options(writer, options).unwrap();
        let mut pos = 0;
        while pos < input.len() {
            let end = (pos + 1 + rng.below(30_000)).min(input.len());
            while pos < end {
                pos += retry(|| encoder.write(&input[pos..end]));
            }
            if rng.below(3) == 0 {
                retry(|| encoder.flush());
            }
        }
        // `reset` resumes a failed end of the stream when repeated.
        let finished = loop {
            let next = FlakyWriter {
                out: Vec::new(),
                calls: 0,
            };
            if let Ok(writer) = encoder.reset(next) {
                break writer;
            }
        };
        assert_decodes(&finished.out, &input, &format!("q{quality}"));
    }
}
