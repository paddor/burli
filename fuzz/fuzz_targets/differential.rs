#![no_main]
//! Arbitrary input decodes in burli as in Google's C decoder. A stream C
//! accepts, burli accepts with the same output and the same stream end; a
//! stream C refuses, burli refuses; a stream whose output passes the limit
//! in C fails on the limit in burli. Burli checks each meta-block length
//! against the limit before it reads the block, so it may refuse on the
//! limit a stream C refuses later. An odd first byte adds a raw dictionary
//! to both.
//!
//! A copy that starts in the raw dictionary and runs past its end goes on
//! into the window, as RFC 9841 section 3.2 says. C refuses it with
//! `BROTLI_DECODER_ERROR_COMPOUND_DICTIONARY`, so such input is skipped.

use std::ffi::{c_int, c_void};
use std::io::Read;
use std::ptr;

use burli::decode::{Options, RawDictionary};
use burli::{BurliError, DecodeStatus, PushDecoder, StreamDecoder};
use libfuzzer_sys::fuzz_target;

const LIMIT: usize = 1 << 20;
const DICTIONARY: &[u8] =
    b"<!doctype html><title>raw dictionary</title><p class=\"x\">0123456789abcdef</p>";

const BROTLI_SHARED_DICTIONARY_RAW: c_int = 0;
const BROTLI_DECODER_RESULT_ERROR: c_int = 0;
const BROTLI_DECODER_RESULT_SUCCESS: c_int = 1;
const BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT: c_int = 2;
const BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT: c_int = 3;
const BROTLI_DECODER_ERROR_COMPOUND_DICTIONARY: c_int = -18;

enum BrotliDecoderState {}

#[link(name = "brotlidec")]
#[link(name = "brotlicommon")]
unsafe extern "C" {
    fn BrotliDecoderCreateInstance(
        alloc_func: *mut c_void,
        free_func: *mut c_void,
        opaque: *mut c_void,
    ) -> *mut BrotliDecoderState;
    fn BrotliDecoderDestroyInstance(state: *mut BrotliDecoderState);
    fn BrotliDecoderAttachDictionary(
        state: *mut BrotliDecoderState,
        kind: c_int,
        data_size: usize,
        data: *const u8,
    ) -> c_int;
    fn BrotliDecoderDecompressStream(
        state: *mut BrotliDecoderState,
        available_in: *mut usize,
        next_in: *mut *const u8,
        available_out: *mut usize,
        next_out: *mut *mut u8,
        total_out: *mut usize,
    ) -> c_int;
    fn BrotliDecoderGetErrorCode(state: *const BrotliDecoderState) -> c_int;
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The stream ended after `consumed` bytes of input.
    Finished { output: Vec<u8>, consumed: usize },
    /// The output passed `LIMIT`.
    OverLimit,
    /// A malformed or truncated stream.
    Refused,
    /// A raw dictionary copy past the dictionary end, which C refuses and
    /// RFC 9841 allows.
    Undecided,
}

fn c_decode(input: &[u8], dictionary: Option<&[u8]>) -> Outcome {
    let mut output = Vec::new();
    let mut room = vec![0_u8; 1 << 16];
    // SAFETY: the decoder state lives until the end of the block, and each
    // pointer and length pair covers a live buffer.
    unsafe {
        let state = BrotliDecoderCreateInstance(ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        assert!(!state.is_null(), "C decoder allocation failed");
        if let Some(dictionary) = dictionary {
            let attached = BrotliDecoderAttachDictionary(
                state,
                BROTLI_SHARED_DICTIONARY_RAW,
                dictionary.len(),
                dictionary.as_ptr(),
            );
            assert_eq!(attached, 1, "C decoder dictionary attach failed");
        }
        let mut available_in = input.len();
        let mut next_in = input.as_ptr();
        let outcome = loop {
            let mut available_out = room.len();
            let mut next_out = room.as_mut_ptr();
            let result = BrotliDecoderDecompressStream(
                state,
                &raw mut available_in,
                &raw mut next_in,
                &raw mut available_out,
                &raw mut next_out,
                ptr::null_mut(),
            );
            output.extend_from_slice(&room[..room.len() - available_out]);
            if output.len() > LIMIT {
                break Outcome::OverLimit;
            }
            match result {
                BROTLI_DECODER_RESULT_SUCCESS => {
                    break Outcome::Finished {
                        output,
                        consumed: input.len() - available_in,
                    };
                }
                BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT => {}
                BROTLI_DECODER_RESULT_ERROR
                    if BrotliDecoderGetErrorCode(state)
                        == BROTLI_DECODER_ERROR_COMPOUND_DICTIONARY =>
                {
                    break Outcome::Undecided;
                }
                BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT | BROTLI_DECODER_RESULT_ERROR => {
                    break Outcome::Refused;
                }
                other => panic!("unexpected C decoder result {other}"),
            }
        };
        BrotliDecoderDestroyInstance(state);
        outcome
    }
}

fn push_decode(input: &[u8], dictionary: &RawDictionary) -> Outcome {
    let options = Options::new().with_max_output_size(LIMIT);
    let mut decoder = PushDecoder::with_raw_dictionary_and_options(dictionary.clone(), &options);
    let mut output = Vec::new();
    let mut room = vec![0_u8; 1 << 16];
    let mut pos = 0;
    loop {
        let progress = match decoder.decompress(&input[pos..], &mut room) {
            Ok(progress) => progress,
            Err(BurliError::OutputLimitExceeded { .. }) => return Outcome::OverLimit,
            Err(_) => return Outcome::Refused,
        };
        output.extend_from_slice(&room[..progress.written]);
        pos += progress.consumed;
        match progress.status {
            DecodeStatus::Finished => {
                return Outcome::Finished {
                    output,
                    consumed: pos,
                };
            }
            DecodeStatus::NeedsInput => {
                assert_eq!(pos, input.len(), "push decoder left input");
                return Outcome::Refused;
            }
            DecodeStatus::NeedsOutput => {}
        }
    }
}

fn is_limit<T>(result: &Result<T, BurliError>) -> bool {
    matches!(result, Err(BurliError::OutputLimitExceeded { .. }))
}

fuzz_target!(|data: &[u8]| {
    let Some((&control, input)) = data.split_first() else {
        return;
    };
    let with_dictionary = control & 1 == 1;
    let dictionary = if with_dictionary {
        RawDictionary::new(DICTIONARY)
    } else {
        RawDictionary::empty()
    };

    let expected = c_decode(input, with_dictionary.then_some(DICTIONARY));
    if expected == Outcome::Undecided {
        return;
    }
    let pushed = push_decode(input, &dictionary);
    if !(expected == Outcome::Refused && pushed == Outcome::OverLimit) {
        assert_eq!(pushed, expected, "push decoder");
    }

    let one_shot = burli::decompress_with_raw_dictionary_and_limit(input, &dictionary, LIMIT);
    let mut decoder =
        StreamDecoder::with_raw_dictionary_and_limit(input, dictionary.clone(), LIMIT);
    let mut streamed = Vec::new();
    let stream = decoder.read_to_end(&mut streamed);
    // A raw dictionary changes what a stream decodes to, and `validate`
    // takes none.
    let validation = (!with_dictionary).then(|| burli::validate(input));

    match &expected {
        Outcome::Finished { output, consumed } if *consumed == input.len() => {
            assert!(one_shot.as_ref() == Ok(output), "one-shot");
            assert!(stream.is_ok() && streamed == *output, "stream decoder");
            assert!(validation.is_none_or(|v| v.is_ok()), "validate");
        }
        Outcome::Finished { output, .. } => {
            // Bytes after the stream end: the stream decoder stops at the
            // end, the others refuse them.
            assert!(
                one_shot.is_err() && !is_limit(&one_shot),
                "one-shot trailing"
            );
            assert!(stream.is_ok() && streamed == *output, "stream decoder");
            assert!(validation.is_none_or(|v| v.is_err()), "validate trailing");
        }
        Outcome::OverLimit => {
            assert!(is_limit(&one_shot), "one-shot limit: {one_shot:?}");
            assert!(stream.is_err(), "stream decoder limit");
        }
        Outcome::Refused => {
            assert!(one_shot.is_err(), "one-shot");
            assert!(stream.is_err(), "stream decoder");
            assert!(validation.is_none_or(|v| v.is_err()), "validate");
        }
        Outcome::Undecided => unreachable!(),
    }
});
