use alloc::vec::Vec;

use crate::{
    compressed::{CodeTables, DistancePolicy, DistanceRing, MetaBlockDecodeParams},
    dictionary::RawDictionary,
};
use burli_core::{
    BurliError, DecompressError,
    bits::BitReader,
    format::{MAX_WINDOW_BITS, MIN_WINDOW_BITS},
};

const MAX_META_BLOCK_SIZE: usize = 1 << 24;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MetaBlockHeader {
    LastEmpty,
    Metadata { len: usize, is_last: bool },
    Uncompressed { len: usize },
    Compressed { len: usize, is_last: bool },
}

#[cfg(test)]
pub fn decompress_with_limit(
    input: &[u8],
    max_output_size: usize,
) -> Result<Vec<u8>, DecompressError> {
    decompress_with_raw_dictionary_and_limit(input, RawDictionary::empty(), max_output_size)
}

pub(crate) fn decompress_concat_payload_with_limit(
    input: &[u8],
    payload_bit_len: usize,
    window_bits: u8,
    max_output_size: usize,
) -> Result<(Vec<u8>, bool), DecompressError> {
    if !(MIN_WINDOW_BITS..=MAX_WINDOW_BITS).contains(&window_bits) {
        return Err(BurliError::InvalidWindowBits(window_bits));
    }
    if payload_bit_len > input.len().saturating_mul(8) {
        return Err(BurliError::Format(
            "concat fragment bit length exceeds payload",
        ));
    }
    let padding_reader = BitReader::with_bit_pos(input, payload_bit_len)?;
    if !padding_reader.remaining_bits_are_zero() {
        return Err(BurliError::Format("non-zero concat fragment padding"));
    }

    let mut output = Vec::new();
    let mut reader = BitReader::new(input);
    let mut distances = DistanceRing::new();
    let mut tables = CodeTables::default();
    let mut has_copy = false;

    while reader.consumed_bits() < payload_bit_len {
        match read_meta_block_header(&mut reader)? {
            MetaBlockHeader::LastEmpty => {
                return Err(BurliError::Format(
                    "concat fragment contains stream trailer",
                ));
            }
            MetaBlockHeader::Metadata { .. } => {
                return Err(BurliError::Format(
                    "concat fragment contains metadata block",
                ));
            }
            MetaBlockHeader::Uncompressed { len } => {
                let needed = output
                    .len()
                    .checked_add(len)
                    .ok_or(BurliError::Format("Brotli output length overflow"))?;
                if needed > max_output_size {
                    return Err(BurliError::OutputLimitExceeded {
                        limit: max_output_size,
                        needed,
                    });
                }
                output.reserve(len);

                reader.read_zero_padding_to_byte()?;
                let bytes = reader.read_aligned_bytes(len)?;
                output.extend_from_slice(bytes);
            }
            MetaBlockHeader::Compressed { len, is_last } => {
                if is_last {
                    return Err(BurliError::Format(
                        "concat fragment contains final meta-block",
                    ));
                }
                has_copy |= crate::compressed::decode_meta_block_with_base_and_policy(
                    &mut reader,
                    &mut output,
                    MetaBlockDecodeParams {
                        output_base: 0,
                        len,
                        is_last,
                        max_output_size,
                        window_bits,
                        raw_dictionary: RawDictionary::empty(),
                    },
                    &mut distances,
                    &mut tables,
                    DistancePolicy::LocalOnly,
                )?;
            }
        }
        if reader.consumed_bits() > payload_bit_len {
            return Err(BurliError::Format("concat fragment payload overread"));
        }
    }

    if reader.consumed_bits() != payload_bit_len {
        return Err(BurliError::Format("concat fragment payload underread"));
    }
    Ok((output, has_copy))
}

pub(crate) fn decompress_with_raw_dictionary_and_limit(
    input: &[u8],
    raw_dictionary: RawDictionary<'_>,
    max_output_size: usize,
) -> Result<Vec<u8>, DecompressError> {
    let mut output = Vec::new();
    decompress_into_empty_with_limit(input, max_output_size, &mut output, raw_dictionary)?;
    Ok(output)
}

pub(crate) fn validate(input: &[u8]) -> Result<(), DecompressError> {
    let mut reader = BitReader::new(input);
    let window_bits = read_window_bits(&mut reader)?;
    let window_size = (1_usize << window_bits) - 16;
    let mut distances = DistanceRing::new();
    let mut tables = CodeTables::default();
    // Keep only sliding-window history. Delay compaction until the largest
    // legal meta-block so validation does not repeatedly move the window.
    let mut output = Vec::new();
    let mut output_base = 0_usize;

    loop {
        match read_meta_block_header(&mut reader)? {
            MetaBlockHeader::LastEmpty => {
                finish_stream(&reader)?;
                return Ok(());
            }
            MetaBlockHeader::Metadata { len, is_last } => {
                reader.read_zero_padding_to_byte()?;
                let _ = reader.read_aligned_bytes(len)?;
                if is_last {
                    finish_stream(&reader)?;
                    return Ok(());
                }
            }
            MetaBlockHeader::Uncompressed { len } => {
                reader.read_zero_padding_to_byte()?;
                let bytes = reader.read_aligned_bytes(len)?;
                output.extend_from_slice(bytes);
            }
            MetaBlockHeader::Compressed { len, is_last } => {
                crate::compressed::decode_meta_block_with_base(
                    &mut reader,
                    &mut output,
                    MetaBlockDecodeParams {
                        output_base,
                        len,
                        is_last,
                        max_output_size: usize::MAX,
                        window_bits,
                        raw_dictionary: RawDictionary::empty(),
                    },
                    &mut distances,
                    &mut tables,
                )?;
                if is_last {
                    finish_stream(&reader)?;
                    return Ok(());
                }
            }
        }

        if output.len() > MAX_META_BLOCK_SIZE {
            let keep_from = output.len() - window_size;
            output.drain(..keep_from);
            // Copies reach at most a window back, so the base counts output
            // up to a window back. It then fits a `usize` on any stream, as
            // past 4 GiB on 32-bit targets.
            output_base = (output_base + keep_from).min(window_size);
        }
    }
}

pub(crate) fn decompress_into_empty_with_limit(
    input: &[u8],
    max_output_size: usize,
    output: &mut Vec<u8>,
    raw_dictionary: RawDictionary<'_>,
) -> Result<usize, DecompressError> {
    decompress_into_empty_with_tables(
        input,
        max_output_size,
        output,
        raw_dictionary,
        &mut CodeTables::default(),
    )
}

/// As [`decompress_into_empty_with_limit`], reading prefix codes into
/// `tables`.
pub(crate) fn decompress_into_empty_with_tables(
    input: &[u8],
    max_output_size: usize,
    output: &mut Vec<u8>,
    raw_dictionary: RawDictionary<'_>,
    tables: &mut CodeTables,
) -> Result<usize, DecompressError> {
    debug_assert_eq!(*output, b"");

    let mut reader = BitReader::new(input);
    let window_bits = read_window_bits(&mut reader)?;
    let mut distances = DistanceRing::new();

    loop {
        match read_meta_block_header(&mut reader)? {
            MetaBlockHeader::LastEmpty => {
                finish_stream(&reader)?;
                return Ok(output.len());
            }
            MetaBlockHeader::Metadata { len, is_last } => {
                reader.read_zero_padding_to_byte()?;
                let _metadata = reader.read_aligned_bytes(len)?;
                if is_last {
                    finish_stream(&reader)?;
                    return Ok(output.len());
                }
            }
            MetaBlockHeader::Uncompressed { len } => {
                let needed = output
                    .len()
                    .checked_add(len)
                    .ok_or(BurliError::Format("Brotli output length overflow"))?;
                if needed > max_output_size {
                    return Err(BurliError::OutputLimitExceeded {
                        limit: max_output_size,
                        needed,
                    });
                }
                output.reserve(len);

                reader.read_zero_padding_to_byte()?;
                let bytes = reader.read_aligned_bytes(len)?;
                output.extend_from_slice(bytes);
            }
            MetaBlockHeader::Compressed { len, is_last } => {
                crate::compressed::decode_meta_block_with_base(
                    &mut reader,
                    output,
                    MetaBlockDecodeParams {
                        output_base: 0,
                        len,
                        is_last,
                        max_output_size,
                        window_bits,
                        raw_dictionary,
                    },
                    &mut distances,
                    tables,
                )?;
                if is_last {
                    finish_stream(&reader)?;
                    return Ok(output.len());
                }
            }
        }
    }
}

pub(crate) fn read_window_bits(reader: &mut BitReader<'_>) -> Result<u8, DecompressError> {
    if !reader.read_bit()? {
        return Ok(16);
    }

    let high = reader.read_bits(3)? as u8;
    if high != 0 {
        return Ok(17 + high);
    }

    let low = reader.read_bits(3)? as u8;
    if low == 1 {
        return Err(BurliError::Format(
            "large-window Brotli streams are not supported",
        ));
    }
    if low != 0 {
        let window_bits = 8 + low;
        if !(MIN_WINDOW_BITS..=MAX_WINDOW_BITS).contains(&window_bits) {
            return Err(BurliError::InvalidWindowBits(window_bits));
        }
        return Ok(window_bits);
    }

    Ok(17)
}

pub(crate) fn read_meta_block_header(
    reader: &mut BitReader<'_>,
) -> Result<MetaBlockHeader, DecompressError> {
    let is_last = reader.read_bit()?;
    if is_last && reader.read_bit()? {
        return Ok(MetaBlockHeader::LastEmpty);
    }

    let nibbles_code = reader.read_bits(2)? as u8;
    if nibbles_code == 3 {
        if reader.read_bit()? {
            return Err(BurliError::Format("reserved Brotli metadata bit set"));
        }
        return Ok(MetaBlockHeader::Metadata {
            len: read_metadata_len(reader)?,
            is_last,
        });
    }

    let len = read_meta_block_len(reader, nibbles_code)?;
    if is_last {
        return Ok(MetaBlockHeader::Compressed { len, is_last });
    }

    if reader.read_bit()? {
        Ok(MetaBlockHeader::Uncompressed { len })
    } else {
        Ok(MetaBlockHeader::Compressed { len, is_last })
    }
}

fn read_meta_block_len(
    reader: &mut BitReader<'_>,
    nibbles_code: u8,
) -> Result<usize, DecompressError> {
    let size_nibbles = usize::from(nibbles_code) + 4;
    let mut len_minus_one = 0_usize;

    for index in 0..size_nibbles {
        let nibble = reader.read_bits(4)? as usize;
        if index + 1 == size_nibbles && size_nibbles > 4 && nibble == 0 {
            return Err(BurliError::Format("exuberant Brotli meta-block length"));
        }
        len_minus_one |= nibble << (index * 4);
    }

    let len = len_minus_one + 1;
    if len > MAX_META_BLOCK_SIZE {
        return Err(BurliError::Format("Brotli meta-block exceeds 16 MiB"));
    }

    Ok(len)
}

fn read_metadata_len(reader: &mut BitReader<'_>) -> Result<usize, DecompressError> {
    let size_bytes = reader.read_bits(2)? as usize;
    if size_bytes == 0 {
        return Ok(0);
    }

    let mut len_minus_one = 0_usize;
    for index in 0..size_bytes {
        let byte = reader.read_bits(8)? as usize;
        if index + 1 == size_bytes && size_bytes > 1 && byte == 0 {
            return Err(BurliError::Format("exuberant Brotli metadata block length"));
        }
        len_minus_one |= byte << (index * 8);
    }

    Ok(len_minus_one + 1)
}

pub(crate) fn finish_stream(reader: &BitReader<'_>) -> Result<(), DecompressError> {
    if reader.remaining_bits() >= 8 {
        return Err(BurliError::Format("trailing bytes after Brotli stream"));
    }
    if !reader.remaining_bits_are_zero() {
        return Err(BurliError::Format("non-zero trailing Brotli padding"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_payload_checks_window_bits() {
        let mut writer = burli_core::bits::BitWriter::new();
        for (width, value) in [
            (1, 0),
            (2, 0),
            (16, 0),
            (1, 0), // One-byte compressed block.
            (3, 0),
            (6, 0),
            (2, 0),
            (2, 0), // Single block types and trees.
            (2, 1),
            (2, 0),
            (8, u64::from(b'A')), // Literal tree.
            (2, 1),
            (2, 0),
            (10, 8), // Insert one literal.
            (2, 1),
            (2, 0),
            (6, 0), // Unused distance tree.
        ] {
            writer.write_bits(width, value).unwrap();
        }
        let bit_len = writer.written_bits();
        let payload = writer.into_bytes();

        for window_bits in 0..=u8::MAX {
            let result =
                crate::decompress_concat_payload_with_limit(&payload, bit_len, window_bits, 1);
            if (MIN_WINDOW_BITS..=MAX_WINDOW_BITS).contains(&window_bits) {
                assert_eq!(result.unwrap(), (b"A".to_vec(), false));
            } else {
                assert_eq!(result, Err(BurliError::InvalidWindowBits(window_bits)));
                assert_eq!(
                    crate::decompress_concat_payload_with_limit(&[], 0, window_bits, 0),
                    Err(BurliError::InvalidWindowBits(window_bits)),
                );
            }
        }
    }

    #[test]
    fn decodes_empty_stream() {
        assert_eq!(decompress_with_limit(&[0x06], usize::MAX).unwrap(), b"");
    }

    #[test]
    fn decodes_uncompressed_google_test_stream_shape() {
        let encoded = [
            0x21, 0x03, 0x20, 0x00, 0x08, b'h', b'e', b'l', b'l', b'o', 0x03,
        ];

        assert_eq!(
            decompress_with_limit(&encoded, usize::MAX).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn enforces_output_limit_before_copy() {
        let encoded = [
            0x21, 0x03, 0x20, 0x00, 0x08, b'h', b'e', b'l', b'l', b'o', 0x03,
        ];

        assert_eq!(
            decompress_with_limit(&encoded, 4),
            Err(BurliError::OutputLimitExceeded {
                limit: 4,
                needed: 5
            })
        );
    }

    #[test]
    fn rejects_trailing_bytes() {
        assert!(matches!(
            decompress_with_limit(&[0x06, 0x00], usize::MAX),
            Err(BurliError::Format("trailing bytes after Brotli stream"))
        ));
    }
}
