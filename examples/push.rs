//! Decoding input that arrives in pieces into a fixed output buffer, as an
//! event loop would, without `std::io`.

use std::error::Error;

use burli::{DecodeStatus, PushDecoder};

fn main() -> Result<(), Box<dyn Error>> {
    let input: Vec<u8> = (0..20_000)
        .flat_map(|i: u32| format!("line {i}: the quick brown fox\n").into_bytes())
        .collect();
    let compressed = burli::compress(&input, 5)?;

    let mut decoder = PushDecoder::new();
    let mut room = [0; 4096];
    let mut decoded = Vec::new();
    // Input arrives in network-sized pieces.
    for piece in compressed.chunks(1500) {
        let mut rest = piece;
        loop {
            let progress = decoder.decompress(rest, &mut room)?;
            rest = &rest[progress.consumed..];
            decoded.extend_from_slice(&room[..progress.written]);
            match progress.status {
                // More output is ready: call again with the rest.
                DecodeStatus::NeedsOutput => {}
                DecodeStatus::NeedsInput | DecodeStatus::Finished => break,
            }
        }
    }
    assert!(decoder.is_finished(), "truncated stream");
    assert_eq!(decoded, input);
    println!("{} -> {} bytes in pieces", compressed.len(), decoded.len());
    Ok(())
}
