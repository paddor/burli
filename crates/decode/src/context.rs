use alloc::vec::Vec;

use burli_core::{DecompressError, format::DEFAULT_MAX_OUTPUT_SIZE};

use crate::{Options, RawDictionary, compressed::CodeTables, stored};

#[derive(Clone, Debug)]
/// Reusable one-shot Brotli decompressor.
///
/// The decompressor keeps its prefix code tables across calls, and scratch
/// output capacity across [`decompress_into`](Self::decompress_into) calls
/// on non-empty vectors and
/// [`decompress_into_slice`](Self::decompress_into_slice) calls.
pub struct Decompressor {
    max_output_size: usize,
    raw_dictionary: RawDictionary,
    scratch: Vec<u8>,
    tables: CodeTables,
}

impl Decompressor {
    /// Create a decompressor with no practical output limit.
    pub const fn new() -> Self {
        Self {
            max_output_size: DEFAULT_MAX_OUTPUT_SIZE,
            raw_dictionary: RawDictionary::empty(),
            scratch: Vec::new(),
            tables: CodeTables::new(),
        }
    }

    /// Create a decompressor with explicit [`Options`].
    pub fn with_options(options: &Options) -> Self {
        Self {
            max_output_size: options.max_output_size(),
            raw_dictionary: RawDictionary::empty(),
            scratch: Vec::new(),
            tables: CodeTables::new(),
        }
    }

    /// Create a decompressor with a hard output limit.
    pub fn with_limit(max_output_size: usize) -> Self {
        Self::with_options(&Options::new().with_max_output_size(max_output_size))
    }

    /// Create a decompressor with a raw LZ77 prefix dictionary.
    pub fn with_raw_dictionary(dictionary: RawDictionary) -> Self {
        Self::with_raw_dictionary_and_options(dictionary, &Options::new())
    }

    /// Create a decompressor with a raw LZ77 prefix dictionary and hard output
    /// limit.
    pub fn with_raw_dictionary_and_limit(
        dictionary: RawDictionary,
        max_output_size: usize,
    ) -> Self {
        Self::with_raw_dictionary_and_options(
            dictionary,
            &Options::new().with_max_output_size(max_output_size),
        )
    }

    /// Create a decompressor with a raw LZ77 prefix dictionary and explicit
    /// [`Options`].
    pub fn with_raw_dictionary_and_options(dictionary: RawDictionary, options: &Options) -> Self {
        Self {
            max_output_size: options.max_output_size(),
            raw_dictionary: dictionary,
            scratch: Vec::new(),
            tables: CodeTables::new(),
        }
    }

    /// Bytes this decompressor holds on the heap: its prefix code tables,
    /// scratch output, and copy of the raw dictionary.
    pub fn heap_size(&self) -> usize {
        self.tables.heap_size() + self.scratch.capacity() + self.raw_dictionary.heap_size()
    }

    /// Return current decode options.
    pub fn options(&self) -> Options {
        Options::new().with_max_output_size(self.max_output_size)
    }

    /// Replace decode options without releasing reusable buffers or changing
    /// the dictionary.
    pub fn reset_options(&mut self, options: &Options) {
        self.max_output_size = options.max_output_size();
    }

    /// Return the configured raw LZ77 prefix dictionary.
    pub const fn raw_dictionary(&self) -> &RawDictionary {
        &self.raw_dictionary
    }

    /// Return the configured maximum output size.
    pub const fn max_output_size(&self) -> usize {
        self.max_output_size
    }

    /// Replace the output limit without releasing reusable buffers.
    pub fn set_limit(&mut self, max_output_size: usize) {
        self.max_output_size = max_output_size;
    }

    /// Replace the raw LZ77 prefix dictionary.
    pub fn set_raw_dictionary(&mut self, dictionary: &RawDictionary) {
        self.raw_dictionary = dictionary.clone();
    }

    /// Remove the raw LZ77 prefix dictionary.
    pub fn clear_raw_dictionary(&mut self) {
        self.raw_dictionary = RawDictionary::empty();
    }

    /// Decompress `input` into a new `Vec`.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed streams or output-limit violations.
    pub fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>, DecompressError> {
        let mut output = Vec::new();
        self.decode(input, self.max_output_size, &mut output)?;
        Ok(output)
    }

    /// Decodes `input` into empty `output` with this decompressor's tables.
    fn decode(
        &mut self,
        input: &[u8],
        max_output_size: usize,
        output: &mut Vec<u8>,
    ) -> Result<usize, DecompressError> {
        stored::decompress_into_empty_with_tables(
            input,
            max_output_size,
            output,
            crate::dictionary::RawDictionary::new(self.raw_dictionary.as_bytes()),
            &mut self.tables,
        )
    }

    /// Decompress `input` and append to `output`.
    ///
    /// Returns the number of bytes appended. The caller buffer is not modified
    /// on decode errors.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed streams or output-limit violations.
    pub fn decompress_into(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
    ) -> Result<usize, DecompressError> {
        if output.is_empty() {
            // Decode in place. A failed decode leaves the output empty again.
            let result = self.decode(input, self.max_output_size, output);
            if result.is_err() {
                output.clear();
            }
            return result;
        }

        // Backward references must not reach bytes that were already in
        // `output`, so decode separately and append.
        let before = output.len();
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        let result = self.decode(input, self.max_output_size, &mut scratch);
        if result.is_ok() {
            output.extend_from_slice(&scratch);
        }
        self.scratch = scratch;
        result.map(|_| output.len() - before)
    }

    /// Decompress `input` into a caller-provided slice.
    ///
    /// Returns the number of bytes written. The slice is not partially written
    /// on size errors.
    ///
    /// # Errors
    ///
    /// Returns [`DecompressError::OutputLimitExceeded`] when `output` is too
    /// small.
    pub fn decompress_into_slice(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, DecompressError> {
        let limit = self.max_output_size.min(output.len());
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        let result = self.decode(input, limit, &mut scratch);
        if result.is_ok() {
            output[..scratch.len()].copy_from_slice(&scratch);
        }
        self.scratch = scratch;
        result
    }
}

impl Default for Decompressor {
    fn default() -> Self {
        Self::new()
    }
}

#[deprecated(since = "0.2.0", note = "use Decompressor directly")]
pub type DecompressContext = Decompressor;
