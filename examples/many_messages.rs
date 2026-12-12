//! Many short messages with one compressor, one decompressor and one stream
//! encoder, as a server would handle them per connection.

use std::error::Error;
use std::io::Write;

fn main() -> Result<(), Box<dyn Error>> {
    let messages: Vec<Vec<u8>> = (0..1000)
    .map(|i| {
        let items: Vec<String> = (0..4)
            .map(|n| {
                format!(
                    r#"{{"sku":"item-{}","name":"Item {}","quantity":{},"price_cents":{}}}"#,
                    (i + n) % 97,
                    (i + n) % 97,
                    n + 1,
                    (i * 31 + n * 7) % 5000,
                )
            })
            .collect();
        format!(
            r#"{{"order_id":{i},"customer":"customer-{}","status":"paid","currency":"EUR","items":[{}]}}"#,
            i % 53,
            items.join(","),
        )
        .into_bytes()
    })
    .collect();

    // A compressor and a decompressor make their tables on the first call
    // and reuse them after. `compress_into` and `decompress_into` reuse the
    // caller's buffers as well.
    let mut compressor = burli::Compressor::new(4)?;
    let mut decompressor = burli::Decompressor::new();
    let mut compressed = Vec::new();
    let mut decoded = Vec::new();
    let (mut raw_bytes, mut compressed_bytes) = (0, 0);
    for message in &messages {
        compressed.clear();
        compressor.compress_into(message, &mut compressed)?;
        decoded.clear();
        decompressor.decompress_into(&compressed, &mut decoded)?;
        assert_eq!(&decoded, message);
        raw_bytes += message.len();
        compressed_bytes += compressed.len();
    }
    println!(
        "{} messages: {raw_bytes} -> {compressed_bytes} bytes",
        messages.len()
    );
    println!(
        "heap held: compressor {} bytes, decompressor {} bytes",
        compressor.heap_size(),
        decompressor.heap_size()
    );

    // One stream per message from the same encoder. `reset` finishes the
    // stream, starts the next one, and keeps the encoder's tables.
    let mut encoder = burli::StreamEncoder::new(Vec::new(), 4)?;
    for message in &messages[..3] {
        encoder.write_all(message)?;
        let stream = encoder.reset(Vec::new())?;
        assert_eq!(&burli::decompress(&stream)?, message);
    }
    Ok(())
}
