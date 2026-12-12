//! One-shot calls, reusable contexts, and `std::io` streams.

use std::error::Error;
use std::io::{Read, Write};

fn main() -> Result<(), Box<dyn Error>> {
    let input = b"Hello, Brotli! Hello, Brotli! Hello, Brotli!".repeat(20);

    // One-shot. Qualities run from 0 (fastest) to burli::MAX_QUALITY.
    let compressed = burli::compress(&input, 5)?;
    let original = burli::decompress(&compressed)?;
    assert_eq!(original, input);
    println!("one-shot: {} -> {} bytes", input.len(), compressed.len());

    // Into caller buffers. An empty Vec decodes in place, without a copy.
    let mut compressed = Vec::new();
    burli::compress_into(&input, &mut compressed, 5)?;
    let mut original = Vec::new();
    burli::decompress_into(&compressed, &mut original)?;
    assert_eq!(original, input);

    // Check a stream without keeping its output.
    burli::validate(&compressed)?;

    // Reusable contexts keep their tables and buffers across calls.
    let mut compressor = burli::Compressor::new(5)?;
    let mut decompressor = burli::Decompressor::new();
    let compressed = compressor.compress(&input)?;
    assert_eq!(decompressor.decompress(&compressed)?, input);

    // Streams.
    let mut encoder = burli::StreamEncoder::new(Vec::new(), 5)?;
    encoder.write_all(&input)?;
    let compressed = encoder.finish()?;
    let mut decoder = burli::StreamDecoder::new(&compressed[..]);
    let mut original = Vec::new();
    decoder.read_to_end(&mut original)?;
    assert_eq!(original, input);
    println!("stream: {} -> {} bytes", input.len(), compressed.len());
    Ok(())
}
