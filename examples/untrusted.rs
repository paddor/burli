//! Decoding input from untrusted sources with bounded output.
//!
//! A small Brotli stream can decode to gigabytes. Plain `decompress` has no
//! practical limit, so give untrusted input a limit or a fixed buffer.

use std::error::Error;

use burli::BurliError;
use burli::decode::Options;

fn main() -> Result<(), Box<dyn Error>> {
    // 16 MiB of zeros compress to a few bytes.
    let bomb = burli::compress(&vec![0; 16 << 20], 1)?;
    println!("{} compressed bytes", bomb.len());

    // A limit fails the decode once the output would pass it.
    let limit = Options::new().with_max_output_size(1 << 20);
    match burli::decompress_with_options(&bomb, &limit) {
        Err(BurliError::OutputLimitExceeded { limit, needed }) => {
            println!("limit {limit} bytes: refused, needs at least {needed}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // A decompressor can hold the limit for many inputs.
    let mut decompressor = burli::Decompressor::with_options(&limit);
    assert!(decompressor.decompress(&bomb).is_err());

    // A caller slice bounds the output as well.
    let mut buffer = vec![0; 64 * 1024];
    assert!(burli::decompress_into_slice(&bomb, &mut buffer).is_err());

    // Validation checks a whole stream without keeping its output.
    burli::validate(&bomb)?;
    let mut corrupt = bomb.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    println!(
        "corrupt stream: {:?}",
        burli::validate(&corrupt).unwrap_err()
    );
    Ok(())
}
