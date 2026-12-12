//! Brotli encoder implementation for Bürli.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
pub mod context;
#[cfg(feature = "alloc")]
#[doc(hidden)]
pub mod diagnostics;
#[cfg(feature = "std")]
pub mod streaming;

#[cfg(feature = "alloc")]
mod encode;
#[cfg(feature = "alloc")]
mod metablock;

pub use burli_core::{CompressError, Options};

/// Highest quality the encoder implements. Brotli defines qualities up to
/// 11, and [`Options::with_quality`] accepts them, but encoding above this
/// one returns [`CompressError::Unsupported`].
pub const MAX_QUALITY: u8 = 5;

/// Compress `input` at Brotli `quality`.
///
/// # Errors
///
/// Returns an error for invalid quality values or unsupported encoder options.
#[cfg(feature = "alloc")]
pub fn compress(input: &[u8], quality: u8) -> Result<alloc::vec::Vec<u8>, CompressError> {
    let options = Options::default().with_quality(quality)?;
    compress_with_options(input, &options)
}

/// Compress `input` with explicit [`Options`].
///
/// # Errors
///
/// Returns an error when the options are outside the implemented encoder scope.
#[cfg(feature = "alloc")]
pub fn compress_with_options(
    input: &[u8],
    options: &Options,
) -> Result<alloc::vec::Vec<u8>, CompressError> {
    encode::compress_with_options(input, options)
}

/// Compress `input` and append the Brotli stream to `output`.
///
/// # Errors
///
/// Returns an error for invalid quality values or unsupported encoder options.
#[cfg(feature = "alloc")]
pub fn compress_into(
    input: &[u8],
    output: &mut alloc::vec::Vec<u8>,
    quality: u8,
) -> Result<usize, CompressError> {
    let options = Options::default().with_quality(quality)?;
    if let Some(bytes) = encode::compress_one_pass(input, &options)? {
        output.extend_from_slice(&bytes);
        return Ok(bytes.len());
    }
    let mut workspace = encode::Workspace::default();
    let mut writer = burli_core::bits::BitWriter::new();
    encode::compress_into_with_options_workspace(
        input,
        &options,
        &mut workspace,
        &mut writer,
        output,
    )
}

/// Compress `input` into a caller-provided slice.
///
/// # Errors
///
/// Returns [`CompressError::OutputLimitExceeded`] if `output` is too small.
#[cfg(feature = "alloc")]
pub fn compress_into_slice(
    input: &[u8],
    output: &mut [u8],
    quality: u8,
) -> Result<usize, CompressError> {
    let compressed = compress(input, quality)?;
    if compressed.len() > output.len() {
        return Err(CompressError::OutputLimitExceeded {
            limit: output.len(),
            needed: compressed.len(),
        });
    }
    output[..compressed.len()].copy_from_slice(&compressed);
    Ok(compressed.len())
}

#[doc(hidden)]
#[cfg(feature = "alloc")]
pub fn encode_literal_fragment_with_options(
    input: &[u8],
    options: &Options,
) -> Result<(alloc::vec::Vec<u8>, usize), CompressError> {
    encode::encode_literal_fragment_with_options(input, options)
}

#[doc(hidden)]
#[cfg(feature = "alloc")]
pub fn encode_concat_fragment_with_options(
    input: &[u8],
    options: &Options,
) -> Result<(alloc::vec::Vec<u8>, usize, bool), CompressError> {
    encode::encode_concat_fragment_with_options(input, options)
}

#[doc(hidden)]
#[cfg(feature = "alloc")]
pub fn encode_concat_fragment_into_writer(
    input: &[u8],
    options: &Options,
    writer: &mut burli_core::bits::BitWriter,
    byte_align: bool,
) -> Result<bool, CompressError> {
    encode::encode_concat_fragment_into_writer(input, options, writer, byte_align)
}

#[doc(hidden)]
#[cfg(feature = "alloc")]
pub fn write_concat_stream_header(
    writer: &mut burli_core::bits::BitWriter,
    options: &Options,
) -> Result<(), CompressError> {
    encode::write_stream_header_to_writer(writer, options)
}

#[doc(hidden)]
#[cfg(feature = "alloc")]
pub fn write_concat_stream_trailer(
    writer: &mut burli_core::bits::BitWriter,
) -> Result<(), CompressError> {
    encode::write_last_empty_meta_block_to_writer(writer)
}
