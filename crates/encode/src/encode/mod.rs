use alloc::{vec, vec::Vec};

use burli_core::{
    BurliError, CompressError, Options,
    bits::{BitWriter, MAX_BITS_PER_OP},
    format::MIN_BLOCK_BITS,
};

mod context_literals;
mod fixed_codes;
mod literal_runs;
mod load;
mod one_pass;
mod prefix_code;
mod q1;
mod q2;
mod q3;
mod q4;
mod q5;
mod sparse;
mod static_dictionary_hash;
mod tokens;
mod tune;
mod two_pass;

const MAX_LITERAL_ONLY_QUALITY: u8 = crate::MAX_QUALITY;
const MAX_META_BLOCK_SIZE: usize = 1 << 24;
const MIN_MATCH_BYTES: usize = 4;
const LITERAL_ALPHABET_SIZE: usize = 256;
const COMMAND_ALPHABET_SIZE: usize = 704;
const CODE_LENGTH_ALPHABET_SIZE: usize = 18;
const MAX_CODE_BITS: u8 = 15;
const FAST_CODE_BITS: u8 = 14;
const CODE_LENGTH_ORDER: [u8; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const MAX_SIMPLE_PREFIX_SYMBOLS: usize = 4;
const INITIAL_LAST_DISTANCE: usize = 4;
const STATIC_CODE_LENGTH_DEPTH: [u8; CODE_LENGTH_ALPHABET_SIZE] =
    [4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 0, 4, 4];
const STATIC_CODE_LENGTH_BITS: [u16; CODE_LENGTH_ALPHABET_SIZE] =
    [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 15, 31, 0, 11, 7];

const INITIAL_DISTANCE_RING: [usize; 4] = [INITIAL_LAST_DISTANCE, 11, 15, 16];

#[derive(Clone, Debug, Default)]
pub(crate) struct Workspace {
    /// Hash table of the q0 one-pass encoder for pieces above 16 KiB.
    one_pass_table: Vec<u16>,
    /// Hash table of the q0 encoder for inputs above 64 KiB.
    long_table: Vec<u32>,
    /// The q0 history collector's codes, made by the first stream that
    /// takes it. Boxed, so one-shot calls do not zero them.
    #[cfg(feature = "std")]
    long_codes: Option<Box<one_pass::LongCodes>>,
    q1: q1::Workspace,
    two_pass: two_pass::Commands,
    q2: q2::Workspace,
    q3: q3::Workspace,
    q4: q4::Workspace,
    q5: q5::Workspace,
    distance_ring: DistanceRing,
    /// The last input byte of the meta-blocks so far, which literal contexts
    /// of the next one start from.
    last_byte: u8,
    /// Whether the tables of this quality's history collector hold
    /// positions of the stream so far, see [`write_stream_history_chunk`].
    #[cfg(feature = "std")]
    history: bool,
    /// Whether the q1 history collector matches as for binary input, as
    /// the stream's first history block looked.
    #[cfg(feature = "std")]
    history_binary: bool,
}

/// Refills `table` with `len` entries of `fill`, keeping its allocation.
///
/// Hash tables above 16 KiB live in a workspace instead of on the stack:
/// with LTO, the tables of all collectors add up in one frame, which then
/// overflows the 512 KiB stacks of fibers and of .NET 8 threads on macOS.
fn reset_table<T: Copy>(table: &mut Vec<T>, len: usize, fill: T) -> &mut [T] {
    table.clear();
    table.resize(len, fill);
    table
}

/// The decoder's last four distances at the next meta-block boundary.
///
/// Brotli keeps this ring across meta-blocks. Collectors that emit
/// ring-relative distance codes start from it, and every meta-block that
/// writes copies advances it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DistanceRing([usize; 4]);

impl Default for DistanceRing {
    fn default() -> Self {
        Self(INITIAL_DISTANCE_RING)
    }
}

impl DistanceRing {
    const fn last(self) -> usize {
        self.0[0]
    }

    fn push(&mut self, distance: usize) {
        self.0 = [distance, self.0[0], self.0[1], self.0[2]];
    }

    /// Push up to four distances, newest first.
    fn push_newest_first(&mut self, newest: &[usize]) {
        let count = newest.len().min(self.0.len());
        let old = self.0;
        self.0[..count].copy_from_slice(&newest[..count]);
        self.0[count..].copy_from_slice(&old[..old.len() - count]);
    }

    /// Advance past `tokens` the way a decoder does. Copies that reuse the
    /// last distance and static dictionary references leave the ring as is.
    fn advance_tokens(
        &mut self,
        tokens: &[Token],
        input_base: usize,
        max_backward_distance: usize,
    ) {
        let mut newest = [0; 4];
        let mut count = 0;
        for token in tokens.iter().rev() {
            if !token.is_copy() || token.use_last_distance || token.distance_code == Some(0) {
                continue;
            }
            let pos = token.insert_start + token.insert_len;
            if token.distance > input_base.saturating_add(pos).min(max_backward_distance) {
                continue;
            }
            newest[count] = token.distance;
            count += 1;
            if count == newest.len() {
                break;
            }
        }
        self.push_newest_first(&newest[..count]);
    }
}

/// Copy commands a meta-block writer emitted, for advancing the distance ring.
enum Copies {
    /// No copy commands.
    None,
    /// Copies from a token collector.
    Tokens(Vec<Token>),
    /// The writer advanced the ring itself.
    Tracked,
}

#[derive(Clone, Debug, Default)]
struct PrefixCodeScratch {
    used: Vec<(u16, usize)>,
    keys: Vec<u64>,
    sorted_keys: Vec<u64>,
    parent_keys: Vec<u64>,
    parents: Vec<u16>,
    lengths: Vec<u8>,
    tree: Vec<u16>,
}

impl PrefixCodeScratch {
    fn heap_size(&self) -> usize {
        vec_bytes(&self.used)
            + vec_bytes(&self.keys)
            + vec_bytes(&self.sorted_keys)
            + vec_bytes(&self.parent_keys)
            + vec_bytes(&self.parents)
            + vec_bytes(&self.lengths)
            + vec_bytes(&self.tree)
    }

    fn reserve_for(&mut self, frequency_symbols: usize, tree_symbols: usize) {
        self.used
            .reserve(frequency_symbols.saturating_sub(self.used.capacity()));
        // One extra slot for the merge sentinel.
        self.keys
            .reserve((frequency_symbols + 1).saturating_sub(self.keys.capacity()));
        self.sorted_keys
            .reserve((frequency_symbols + 1).saturating_sub(self.sorted_keys.capacity()));
        self.parent_keys
            .reserve(frequency_symbols.saturating_sub(self.parent_keys.capacity()));
        self.parents.reserve(
            frequency_symbols
                .saturating_mul(2)
                .saturating_sub(1)
                .saturating_sub(self.parents.capacity()),
        );
        self.lengths
            .reserve(frequency_symbols.saturating_sub(self.lengths.capacity()));
        self.tree
            .reserve(tree_symbols.saturating_sub(self.tree.capacity()));
    }
}

pub fn compress_with_options(input: &[u8], options: &Options) -> Result<Vec<u8>, CompressError> {
    // Stored inputs skip building the workspace, which zeroes several KiB.
    if stores_whole_input(input, options) {
        return crate::metablock::compress_uncompressed_with_options(input, options);
    }
    if let Some(output) = compress_one_pass(input, options)? {
        return Ok(output);
    }
    let mut workspace = Workspace::default();
    compress_with_options_workspace(input, options, &mut workspace)
}

/// Bytes the elements of `vec` take on the heap.
fn vec_bytes<T>(vec: &Vec<T>) -> usize {
    vec.capacity() * core::mem::size_of::<T>()
}

impl Workspace {
    /// Bytes the tables and buffers made so far take on the heap.
    pub(crate) fn heap_size(&self) -> usize {
        #[cfg(feature = "std")]
        let long_codes = self
            .long_codes
            .as_ref()
            .map_or(0, |_| core::mem::size_of::<one_pass::LongCodes>());
        #[cfg(not(feature = "std"))]
        let long_codes = 0;
        vec_bytes(&self.one_pass_table)
            + vec_bytes(&self.long_table)
            + long_codes
            + self.q1.heap_size()
            + self.two_pass.heap_size()
            + self.q2.heap_size()
            + self.q3.heap_size()
            + self.q4.heap_size()
            + self.q5.heap_size()
    }

    pub(crate) fn reset_stream(&mut self) {
        self.distance_ring = DistanceRing::default();
        self.last_byte = 0;
        #[cfg(feature = "std")]
        {
            self.history = false;
        }
        self.load_distance_ring();
    }

    /// Moves the positions in the history tables `shift` bytes toward the
    /// start, after the stream encoder dropped that many bytes from the
    /// front of its window. Positions that fall off the front go empty, or
    /// to the first byte where tables have no empty entry. The collectors
    /// check each candidate they take, so either is safe.
    ///
    /// The q0 table keeps only the low 18 bits of its positions, so
    /// `shift` must be a multiple of [`one_pass::LONG_MAX_DISTANCE`], which
    /// leaves its entries as they are.
    #[cfg(feature = "std")]
    pub(crate) fn rebase_history(&mut self, shift: usize) {
        debug_assert_eq!(shift % one_pass::LONG_MAX_DISTANCE, 0);
        if !self.history {
            return;
        }
        let shift = u32::try_from(shift).unwrap_or(u32::MAX);
        // The q1 table holds positions, and 0 when empty.
        for entry in &mut self.q1.table {
            *entry = entry.saturating_sub(shift);
        }
        self.q2.rebase(shift);
        self.q3.rebase(shift);
        self.q4.rebase(shift);
        self.q5.rebase(shift);
    }

    /// Start every ring-relative collector from the decoder's ring.
    fn load_distance_ring(&mut self) {
        let ring = self.distance_ring.0;
        self.q2.set_dist_cache(ring);
        self.q3.set_dist_cache(ring);
        self.q4.set_dist_cache(ring);
        self.q5.set_dist_cache(ring);
    }
}

pub(crate) fn compress_with_options_workspace(
    input: &[u8],
    options: &Options,
    workspace: &mut Workspace,
) -> Result<Vec<u8>, CompressError> {
    let mut writer = BitWriter::with_capacity(max_literal_only_size(input.len()));
    let mut output = Vec::new();
    compress_into_with_options_workspace(input, options, workspace, &mut writer, &mut output)?;
    Ok(output)
}

pub(crate) fn compress_into_with_options_workspace(
    input: &[u8],
    options: &Options,
    workspace: &mut Workspace,
    writer: &mut BitWriter,
    output: &mut Vec<u8>,
) -> Result<usize, CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli encoding is implemented yet",
        ));
    }
    workspace.reset_stream();
    if stores_whole_input(input, options) {
        let before = output.len();
        let uncompressed = crate::metablock::compress_uncompressed_with_options(input, options)?;
        output.extend_from_slice(&uncompressed);
        return Ok(output.len() - before);
    }

    writer.clear();
    writer.reserve(max_literal_only_size(input.len()));
    crate::metablock::write_window_bits(writer, options.window_bits())?;
    if input.is_empty() {
        crate::metablock::write_last_empty_meta_block(writer)?;
        return Ok(writer.finish_into(output));
    }

    write_compressed_meta_blocks(writer, input, options, workspace)?;
    crate::metablock::write_last_empty_meta_block(writer)?;

    let compressed_len = writer.finished_len();
    if compressed_len < input.len() + min_stored_overhead(input.len(), options) {
        return Ok(writer.finish_into(output));
    }

    let uncompressed_options = options.clone().with_quality(0)?;
    let uncompressed =
        crate::metablock::compress_uncompressed_with_options(input, &uncompressed_options)?;
    if uncompressed.len() < compressed_len {
        writer.clear();
        let before = output.len();
        output.extend_from_slice(&uncompressed);
        Ok(output.len() - before)
    } else {
        Ok(writer.finish_into(output))
    }
}

/// Fewest bytes that stored meta-blocks of `input_len` bytes add: 3 per
/// meta-block. Compressed output up to that size is no longer than the
/// stored form, so it need not be built.
fn min_stored_overhead(input_len: usize, options: &Options) -> usize {
    let block_size = 1_usize << options.block_bits().unwrap_or(MIN_BLOCK_BITS);
    3 * input_len.div_ceil(block_size).max(1)
}

/// Whether all of `input` is written uncompressed: tiny inputs at q0, and
/// short low-compressibility inputs. q0 stores those up to the block
/// sampler's size, and q1 to q5 below their literal-code size.
fn stores_whole_input(input: &[u8], options: &Options) -> bool {
    let max_stored = match options.quality() {
        0 if input.len() <= 256 => return !input.is_empty(),
        0 => tune::LOW_COMPRESS_SAMPLE_MIN_INPUT,
        // Unsupported qualities fail in the regular path.
        quality => match tune::LOW_COMPRESS_LITERAL_MIN_INPUT.get(usize::from(quality)) {
            Some(&max_stored) => max_stored,
            None => return false,
        },
    };
    !input.is_empty() && input.len() < max_stored && sparse::small_store(input)
}

pub(crate) fn q0_store_stats(
    input: &[u8],
    options: &Options,
) -> Result<crate::diagnostics::Q0StoreStats, CompressError> {
    let mut stats = crate::diagnostics::Q0StoreStats {
        input_bytes: input.len(),
        ..crate::diagnostics::Q0StoreStats::default()
    };
    let plan = EncoderPlan::from_options(input.len(), options)?;
    if plan.path != EncoderPath::FastOnePass {
        return Ok(stats);
    }

    let allow_cross = input.len() <= plan.block_size;
    let mut input_base = 0_usize;
    for chunk in input.chunks(plan.block_size) {
        stats.blocks += 1;
        let decision = sparse::decision(chunk);
        let Some(sample) = decision.sample else {
            input_base += chunk.len();
            continue;
        };

        stats.sampled_blocks += 1;
        stats.sampled_positions += sample.len;
        stats.sampled_load_bytes += sample.len * 8;
        stats.duplicate_6_count += sample.duplicate_6_count;
        stats.sampled_match_bytes += sample.duplicate_6_count * 6;
        stats.zero_count += sample.zero_count;
        stats.printable_count += sample.printable_count;
        stats.max_sample_miss_streak = stats.max_sample_miss_streak.max(sample.max_miss_streak);

        if decision.store_uncompressed {
            stats.store_candidate_blocks += 1;
        }

        if decision.store_uncompressed && sparse::q0_store_block(input_base, allow_cross) {
            stats.stored_blocks += 1;
            stats.stored_bytes += chunk.len();
            let full_probe_positions = chunk.len().saturating_sub(7);
            stats.skipped_probe_positions += full_probe_positions.saturating_sub(sample.len);
        }
        input_base += chunk.len();
    }

    Ok(stats)
}

#[cfg(feature = "std")]
pub(crate) fn write_stream_header(
    writer: &mut BitWriter,
    options: &Options,
) -> Result<(), CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli encoding is implemented yet",
        ));
    }
    crate::metablock::write_window_bits(writer, options.window_bits())
}

#[cfg(feature = "std")]
pub(crate) fn write_stream_chunk_with_workspace(
    writer: &mut BitWriter,
    input: &[u8],
    input_base: usize,
    allow_cross_collector_shortcuts: bool,
    options: &Options,
    workspace: &mut Workspace,
) -> Result<(), CompressError> {
    if input.is_empty() {
        return Ok(());
    }
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli encoding is implemented yet",
        ));
    }
    let plan = EncoderPlan::from_options(input.len(), options)?;
    plan.write_meta_block_with_workspace(
        writer,
        input,
        input_base,
        allow_cross_collector_shortcuts,
        workspace,
    )
}

/// The stream encoder drops bytes from the front of its window in
/// multiples of this, as [`Workspace::rebase_history`] needs.
#[cfg(feature = "std")]
pub(crate) const HISTORY_SHIFT_STEP: usize = one_pass::LONG_MAX_DISTANCE;

/// Stream positions from here on fold to smaller ones (see [`fold_base`]).
#[cfg(feature = "std")]
const FOLD_FROM: usize = 32 << 20;

/// Folding keeps stream positions modulo this: the bits that pick the q0
/// blocks to store (`sparse::q0_store_block`).
#[cfg(feature = "std")]
const FOLD_PERIOD: usize =
    (tune::Q0_LOW_COMPRESS_STORE_BLOCK_MASK + 1) << tune::Q0_LOW_COMPRESS_STORE_BLOCK_BITS;

// The meta-block writers compare a stream position, plus a position in
// their input, only with the window and these input sizes.
#[cfg(feature = "std")]
const _: () = {
    assert!(FOLD_FROM.is_multiple_of(FOLD_PERIOD));
    assert!(FOLD_FROM > 1 << burli_core::format::MAX_WINDOW_BITS);
    assert!(FOLD_FROM > tune::Q2_USE_DICTIONARY_MAX_INPUT);
    assert!(FOLD_FROM > tune::Q4_LARGE_INPUT_MIN);
    assert!(FOLD_FROM > tune::Q5_LARGE_INPUT_MIN);
};

/// Folds `base`, where a stream encoder's window starts in the stream, to a
/// position that encodes the same and stays below `FOLD_FROM +
/// FOLD_PERIOD`. A stream of any length then keeps it in a `usize`, also
/// past 4 GiB on 32-bit targets.
///
/// The meta-block writers compare a position only with the window and with
/// input size thresholds, all below `FOLD_FROM`, so positions past it
/// compare alike. q0 picks the blocks to store by the position's bits under
/// `FOLD_PERIOD`, which folding keeps.
#[cfg(feature = "std")]
pub(crate) const fn fold_base(base: usize) -> usize {
    if base < FOLD_FROM {
        base
    } else {
        FOLD_FROM + (base - FOLD_FROM) % FOLD_PERIOD
    }
}

/// Writes `input[start..]`, the next bytes of a stream, as meta-blocks
/// whose copies may reach back into `input[..start]`, the stream's bytes
/// right before them. `input` starts `input_base` bytes into the stream.
/// The history tables of `workspace` carry over from the call before, until
/// [`Workspace::reset_stream`]; when the caller drops bytes from the front
/// of its window, [`Workspace::rebase_history`] moves them along.
#[cfg(feature = "std")]
pub(crate) fn write_stream_history_chunk(
    writer: &mut BitWriter,
    input: &[u8],
    start: usize,
    input_base: usize,
    options: &Options,
    workspace: &mut Workspace,
) -> Result<(), CompressError> {
    if input.len() == start {
        return Ok(());
    }
    let plan = EncoderPlan::from_options(input.len() - start, options)?;
    workspace.load_distance_ring();
    let copies = plan.write_history_meta_block(writer, input, start, input_base, workspace)?;
    debug_assert!(!matches!(copies, Copies::Tokens(_)));
    if let Some(&last) = input.last() {
        workspace.last_byte = last;
    }
    Ok(())
}

pub(crate) fn encode_literal_fragment_with_options(
    input: &[u8],
    options: &Options,
) -> Result<(Vec<u8>, usize), CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli concat fragments are implemented yet",
        ));
    }

    let mut writer = BitWriter::with_capacity(max_literal_only_size(input.len()));
    let block_size = options
        .block_bits()
        .map_or(MAX_META_BLOCK_SIZE, |bits| 1_usize << bits)
        .min(MAX_META_BLOCK_SIZE);
    for chunk in input.chunks(block_size) {
        write_compressed_literal_meta_block(&mut writer, chunk)?;
    }
    let bit_len = writer.written_bits();
    Ok((writer.into_bytes(), bit_len))
}

pub(crate) fn encode_concat_fragment_with_options(
    input: &[u8],
    options: &Options,
) -> Result<(Vec<u8>, usize, bool), CompressError> {
    encode_concat_fragment_with_options_inner(input, options, false)
}

fn encode_concat_fragment_with_options_inner(
    input: &[u8],
    options: &Options,
    byte_align: bool,
) -> Result<(Vec<u8>, usize, bool), CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli concat fragments are implemented yet",
        ));
    }
    if input.is_empty() {
        return Ok((Vec::new(), 0, false));
    }

    let mut writer = BitWriter::with_capacity(max_literal_only_size(input.len()));
    let has_copy = encode_concat_fragment_into_writer(input, options, &mut writer, byte_align)?;
    let bit_len = writer.written_bits();
    Ok((writer.into_bytes(), bit_len, has_copy))
}

pub(crate) fn encode_concat_fragment_into_writer(
    input: &[u8],
    options: &Options,
    writer: &mut BitWriter,
    byte_align: bool,
) -> Result<bool, CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli concat fragments are implemented yet",
        ));
    }
    if input.is_empty() {
        if byte_align {
            crate::metablock::write_empty_metadata_meta_block(writer)?;
        }
        return Ok(false);
    }

    let mut workspace = Workspace::default();
    workspace.reset_stream();
    let plan = EncoderPlan::from_options(input.len(), options)?;
    let mut has_copy = false;

    for chunk in input.chunks(plan.block_size) {
        has_copy |= write_concat_meta_block(
            writer,
            chunk,
            plan.max_backward_distance.min(chunk.len()),
            options.quality(),
            &mut workspace,
        )?;
    }

    if byte_align {
        crate::metablock::write_empty_metadata_meta_block(writer)?;
    }
    Ok(has_copy)
}

pub(crate) fn write_stream_header_to_writer(
    writer: &mut BitWriter,
    options: &Options,
) -> Result<(), CompressError> {
    if options.quality() > MAX_LITERAL_ONLY_QUALITY {
        return Err(BurliError::Unsupported(
            "only q0..q5 Brotli concat streams are implemented yet",
        ));
    }
    crate::metablock::write_window_bits(writer, options.window_bits())
}

pub(crate) fn write_last_empty_meta_block_to_writer(
    writer: &mut BitWriter,
) -> Result<(), CompressError> {
    crate::metablock::write_last_empty_meta_block(writer)
}

fn max_literal_only_size(input_len: usize) -> usize {
    input_len
        .saturating_add(input_len / 1024)
        .saturating_add(256)
}

/// Writes q0 `input` with the one-pass encoder, as meta-blocks of
/// [`one_pass::MAX_INPUT`] bytes or of the window, whichever is shorter.
/// Pieces that look incompressible, or do not shrink, are stored. Advances
/// `ring` past the copies. Long pieces hash into `table`.
fn write_one_pass_meta_blocks(
    writer: &mut BitWriter,
    input: &[u8],
    mut input_base: usize,
    allow_cross_collector_shortcuts: bool,
    max_backward_distance: usize,
    table: &mut Vec<u16>,
    ring: &mut DistanceRing,
) -> Result<(), CompressError> {
    for piece in input.chunks(max_backward_distance.min(one_pass::MAX_INPUT)) {
        // From the sampler's size up, pieces that look incompressible are
        // stored without matching.
        let store = sparse::decision(piece).store_uncompressed
            && sparse::q0_store_block(input_base, allow_cross_collector_shortcuts);
        if store || !one_pass::write(writer, piece, max_backward_distance, table, ring)? {
            crate::metablock::write_uncompressed_meta_block(writer, piece)?;
        }
        input_base += piece.len();
    }
    Ok(())
}

/// Compresses q0 `input` that fits one one-pass meta-block, without the
/// workspace, whose tables take several KiB to clear. Returns `None` for
/// other inputs and qualities.
pub(crate) fn compress_one_pass(
    input: &[u8],
    options: &Options,
) -> Result<Option<Vec<u8>>, CompressError> {
    if options.quality() != 0 || options.block_bits().is_some() {
        return Ok(None);
    }
    let max_backward_distance = (1_usize << options.window_bits()) - 16;
    if input.len() < EncoderPath::FastOnePass.min_match_len()
        || input.len() > tune::Q0_ONE_PASS_MAX_INPUT
        || input.len() > max_backward_distance
    {
        return Ok(None);
    }

    let mut writer = BitWriter::with_capacity(max_literal_only_size(input.len()));
    crate::metablock::write_window_bits(&mut writer, options.window_bits())?;
    let mut ring = DistanceRing::default();
    write_one_pass_meta_blocks(
        &mut writer,
        input,
        0,
        true,
        max_backward_distance,
        &mut Vec::new(),
        &mut ring,
    )?;
    crate::metablock::write_last_empty_meta_block(&mut writer)?;

    // As in `compress_into_with_options_workspace`.
    let compressed_len = writer.finished_len();
    if compressed_len >= input.len() + min_stored_overhead(input.len(), options) {
        let uncompressed = crate::metablock::compress_uncompressed_with_options(input, options)?;
        if uncompressed.len() < compressed_len {
            return Ok(Some(uncompressed));
        }
    }
    Ok(Some(writer.into_bytes()))
}

fn write_compressed_meta_blocks(
    writer: &mut BitWriter,
    input: &[u8],
    options: &Options,
    workspace: &mut Workspace,
) -> Result<(), CompressError> {
    let plan = EncoderPlan::from_options(input.len(), options)?;
    let allow_cross_collector_shortcuts = input.len() <= plan.block_size;

    let mut input_base = 0_usize;
    for chunk in input.chunks(plan.block_size) {
        plan.write_meta_block_with_workspace(
            writer,
            chunk,
            input_base,
            allow_cross_collector_shortcuts,
            workspace,
        )?;
        input_base = input_base
            .checked_add(chunk.len())
            .ok_or(BurliError::Format("Brotli input position overflow"))?;
    }

    Ok(())
}

fn write_concat_meta_block(
    writer: &mut BitWriter,
    input: &[u8],
    max_backward_distance: usize,
    quality: u8,
    workspace: &mut Workspace,
) -> Result<bool, CompressError> {
    if input.len() < MIN_MATCH_BYTES {
        write_compressed_literal_meta_block(writer, input)?;
        return Ok(false);
    }

    let mut tokens = Vec::new();
    let (q2, sink) = (&mut workspace.q2, &mut tokens);
    match quality {
        0 => q2::collect_without_dictionary_no_lazy_sparse_tail_no_last_distance_probe(
            input,
            max_backward_distance,
            q2,
            sink,
        ),
        1 => q2::collect_without_dictionary_no_lazy_sparse_tail(
            input,
            max_backward_distance,
            q2,
            sink,
        ),
        2 => q2::collect_without_dictionary_no_lazy(input, max_backward_distance, q2, sink),
        3 => q2::collect_without_dictionary_one_lazy(input, max_backward_distance, q2, sink),
        _ => q2::collect_without_dictionary(input, max_backward_distance, q2, sink),
    }

    sanitize_concat_tokens(&mut tokens)?;
    if !tokens.iter().any(|token| token.is_copy()) {
        write_compressed_literal_meta_block(writer, input)?;
        return Ok(false);
    }

    let symbol_limit = if quality <= 1 {
        tune::Q1_DELAYED_SYMBOLS
    } else {
        tune::MAX_DELAYED_SYMBOLS
    };
    write_token_batches_with_symbol_limit(writer, input, &tokens, symbol_limit)?;
    Ok(true)
}

fn sanitize_concat_tokens(tokens: &mut [Token]) -> Result<(), CompressError> {
    for token in tokens {
        if !token.is_copy() {
            continue;
        }

        let copy_position = token
            .insert_start
            .checked_add(token.insert_len)
            .ok_or(BurliError::Format("Brotli concat token position overflow"))?;
        if token.distance == 0 || token.distance > copy_position {
            return Err(BurliError::Format(
                "Brotli concat token uses non-local distance",
            ));
        }
        token.distance_code = None;
        token.use_last_distance = false;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EncoderPlan {
    path: EncoderPath,
    quality: u8,
    block_size: usize,
    max_backward_distance: usize,
    q1_fast_literal_prefix: bool,
}

impl EncoderPlan {
    fn from_options(input_len: usize, options: &Options) -> Result<Self, CompressError> {
        let quality = options.quality();
        if quality > MAX_LITERAL_ONLY_QUALITY {
            return Err(BurliError::Unsupported(
                "only q0..q5 Brotli encoding is implemented yet",
            ));
        }

        let max_backward_distance = (1_usize << options.window_bits()) - 16;
        let block_size = match options.block_bits() {
            Some(bits) => 1_usize << bits,
            // The one-pass encoder splits q0 input into meta-blocks itself.
            None if quality == 0 => MAX_META_BLOCK_SIZE,
            None if quality == 1 && input_len <= max_backward_distance => MAX_META_BLOCK_SIZE,
            None if quality == 1 => max_backward_distance + 16,
            None if quality == 2 => ((max_backward_distance + 16) << 1).min(MAX_META_BLOCK_SIZE),
            None if quality == 3 => ((max_backward_distance + 16) << 1).min(MAX_META_BLOCK_SIZE),
            None if quality == 4 => ((max_backward_distance + 16) << 1).min(MAX_META_BLOCK_SIZE),
            None if quality == 5 => ((max_backward_distance + 16) << 1).min(MAX_META_BLOCK_SIZE),
            None => 1_usize << MIN_BLOCK_BITS,
        }
        .min(MAX_META_BLOCK_SIZE);

        Ok(Self {
            path: EncoderPath::for_quality(quality),
            quality,
            block_size,
            max_backward_distance,
            q1_fast_literal_prefix: quality != 1 || input_len <= max_backward_distance,
        })
    }

    fn write_meta_block_with_workspace(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        input_base: usize,
        allow_cross_collector_shortcuts: bool,
        workspace: &mut Workspace,
    ) -> Result<(), CompressError> {
        workspace.load_distance_ring();
        let copies = self.write_meta_block_copies(
            writer,
            input,
            input_base,
            allow_cross_collector_shortcuts,
            workspace,
        )?;
        match copies {
            Copies::None | Copies::Tracked => {}
            Copies::Tokens(tokens) => {
                workspace.distance_ring.advance_tokens(
                    &tokens,
                    input_base,
                    self.max_backward_distance,
                );
            }
        }
        if let Some(&last) = input.last() {
            workspace.last_byte = last;
        }
        Ok(())
    }

    fn write_meta_block_copies(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        input_base: usize,
        allow_cross_collector_shortcuts: bool,
        workspace: &mut Workspace,
    ) -> Result<Copies, CompressError> {
        let local_max_backward_distance = self.max_backward_distance.min(input.len());
        let global_max_backward_distance = self.max_backward_distance;
        if input.len() < self.path.min_match_len() {
            write_compressed_literal_meta_block(writer, input)?;
            return Ok(Copies::None);
        }

        if self.path == EncoderPath::FastOnePass {
            if input.len() <= tune::Q0_ONE_PASS_MAX_INPUT {
                write_one_pass_meta_blocks(
                    writer,
                    input,
                    input_base,
                    allow_cross_collector_shortcuts,
                    global_max_backward_distance,
                    &mut workspace.one_pass_table,
                    &mut workspace.distance_ring,
                )?;
                return Ok(Copies::Tracked);
            }

            if global_max_backward_distance >= one_pass::LONG_MAX_DISTANCE {
                one_pass::write_long(
                    writer,
                    input,
                    0,
                    true,
                    &mut workspace.long_table,
                    &mut one_pass::LongCodes::default(),
                    &mut workspace.distance_ring,
                )?;
            } else {
                write_one_pass_meta_blocks(
                    writer,
                    input,
                    input_base,
                    allow_cross_collector_shortcuts,
                    global_max_backward_distance,
                    &mut workspace.one_pass_table,
                    &mut workspace.distance_ring,
                )?;
            }
            return Ok(Copies::Tracked);
        }

        // Matching finds little in low-compressibility input, and its
        // literals alone compress about as well. Short blocks gain little
        // from a Huffman code, so lower qualities store them.
        if sparse::is_low_compressibility_block(input) {
            self.write_low_compressibility_meta_blocks(writer, input, workspace.last_byte)?;
            return Ok(Copies::None);
        }

        if let Some(copies) = self.write_sparse_binary_meta_block(
            writer,
            input,
            input_base,
            local_max_backward_distance,
            global_max_backward_distance,
            workspace,
        )? {
            return Ok(copies);
        }

        if self.path == EncoderPath::FastTwoPass {
            if input.len() <= tune::Q1_TWO_PASS_MAX_INPUT {
                two_pass::write(
                    writer,
                    input,
                    local_max_backward_distance,
                    &mut workspace.distance_ring,
                    &mut workspace.q1,
                    &mut workspace.two_pass,
                )?;
                return Ok(Copies::Tracked);
            }
            let table = &mut workspace.q1.table;
            let last_distance = workspace.distance_ring.last();
            let max = local_max_backward_distance.min(tune::Q1_LONG_MAX_DISTANCE);
            return self.write_tokens(
                writer,
                input,
                0,
                input_base,
                tune::Q1_DELAYED_SYMBOLS,
                0,
                &mut workspace.distance_ring,
                |sink| {
                    // Binary code and data repeat shorter strings than text.
                    if two_pass::looks_binary(input) {
                        two_pass::collect_long::<
                            { tune::Q1_LONG_BINARY_TABLE_SIZE },
                            { tune::Q1_LONG_BINARY_MIN_MATCH },
                            { tune::Q1_LONG_BINARY_TAIL },
                        >(input, 0, true, max, last_distance, table, sink);
                    } else {
                        two_pass::collect_long::<
                            { tune::Q1_LONG_TABLE_SIZE },
                            { tune::Q1_LONG_MIN_MATCH },
                            { tune::Q1_LONG_TAIL },
                        >(input, 0, true, max, last_distance, table, sink);
                    }
                },
            );
        }

        let ring = &mut workspace.distance_ring;
        let max = local_max_backward_distance;
        if self.path == EncoderPath::StaticEntropy {
            if allow_cross_collector_shortcuts
                && (tune::Q2_MEDIUM_H3_MIN_INPUT..=tune::Q2_MEDIUM_H3_MAX_INPUT)
                    .contains(&input.len())
            {
                let q3 = &mut workspace.q3;
                return self.write_tokens(
                    writer,
                    input,
                    0,
                    input_base,
                    tune::MAX_DELAYED_SYMBOLS,
                    0,
                    ring,
                    |sink| {
                        if input.len() <= tune::Q2_FAST_H3_MAX_INPUT {
                            q3::collect_fast_sweep_no_lazy(input, max, q3, sink);
                        } else if input.len() <= tune::Q2_SWEEP1_H3_MAX_INPUT {
                            q3::collect_fast_sweep(input, max, q3, sink);
                        } else {
                            q3::collect(input, max, q3, sink);
                        }
                    },
                );
            }

            let q2 = &mut workspace.q2;
            return self.write_tokens(
                writer,
                input,
                0,
                input_base,
                tune::MAX_DELAYED_SYMBOLS,
                Q2_MAX_STATIC_COMMANDS,
                ring,
                |sink| {
                    if input.len() < tune::Q2_STATIC_NO_DICTIONARY_MAX_INPUT {
                        q2::collect_without_dictionary(input, max, q2, sink);
                    } else {
                        q2::collect(input, input_base, global_max_backward_distance, q2, sink);
                    }
                },
            );
        }

        if self.path == EncoderPath::RegularNoSplit {
            let use_medium_sweep1 = (tune::Q3_MEDIUM_SWEEP1_MIN_INPUT
                ..=tune::Q3_MEDIUM_SWEEP1_MAX_INPUT)
                .contains(&input.len());
            let q3 = &mut workspace.q3;
            return self.write_tokens(
                writer,
                input,
                0,
                input_base,
                tune::MAX_DELAYED_SYMBOLS,
                0,
                ring,
                |sink| {
                    if input.len() <= tune::Q3_FAST_SWEEP_MAX_INPUT || use_medium_sweep1 {
                        q3::collect_fast_sweep(input, max, q3, sink);
                    } else {
                        q3::collect(input, max, q3, sink);
                    }
                },
            );
        }

        if self.path == EncoderPath::RegularSplit {
            if allow_cross_collector_shortcuts && input.len() <= tune::Q4_TINY_CONTEXT_MAX_INPUT {
                let q5 = &mut workspace.q5;
                return self.write_tokens(
                    writer,
                    input,
                    0,
                    input_base,
                    tune::Q5_DELAYED_SYMBOLS,
                    0,
                    ring,
                    |sink| q5::collect(input, input_base, global_max_backward_distance, q5, sink),
                );
            }
            let q4 = &mut workspace.q4;
            return self.write_tokens(
                writer,
                input,
                0,
                input_base,
                tune::Q4_DELAYED_SYMBOLS,
                0,
                ring,
                |sink| q4::collect(input, input_base, global_max_backward_distance, q4, sink),
            );
        }

        if self.path == EncoderPath::ContextModeled {
            let q5 = &mut workspace.q5;
            return self.write_tokens(
                writer,
                input,
                0,
                input_base,
                tune::Q5_DELAYED_SYMBOLS,
                0,
                ring,
                |sink| q5::collect(input, input_base, global_max_backward_distance, q5, sink),
            );
        }

        unreachable!("all scoped encoder paths are handled above")
    }

    /// Writes `input[start..]` as meta-blocks whose copies may reach back
    /// into `input[..start]`, with the history collector of the quality.
    /// Its tables start empty on the first call that runs it in a stream,
    /// and hold the positions of the calls before after that.
    #[cfg(feature = "std")]
    fn write_history_meta_block(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        start: usize,
        input_base: usize,
        workspace: &mut Workspace,
    ) -> Result<Copies, CompressError> {
        let block = &input[start..];
        let max = self.max_backward_distance;
        if block.len() < self.path.min_match_len() {
            write_compressed_literal_meta_block(writer, block)?;
            return Ok(Copies::None);
        }

        if self.path == EncoderPath::FastOnePass {
            if max >= one_pass::LONG_MAX_DISTANCE
                && start == 0
                && block.len() < tune::Q0_ONE_PASS_MAX_INPUT
            {
                // A first block that a flush cuts short takes a fixed code
                // for its size, as one-shot input of its size does, instead
                // of codes from counts. Below the sampler's size, only
                // blocks that do not shrink are stored. Later blocks copy
                // through its table.
                if one_pass::write_first(
                    writer,
                    block,
                    &mut workspace.long_table,
                    workspace.long_codes.get_or_insert_default(),
                    &mut workspace.distance_ring,
                )? {
                    workspace.history = true;
                } else {
                    crate::metablock::write_uncompressed_meta_block(writer, block)?;
                }
                return Ok(Copies::Tracked);
            }
            if max >= one_pass::LONG_MAX_DISTANCE {
                let reset = !core::mem::replace(&mut workspace.history, true);
                one_pass::write_long(
                    writer,
                    input,
                    start,
                    reset,
                    &mut workspace.long_table,
                    workspace.long_codes.get_or_insert_default(),
                    &mut workspace.distance_ring,
                )?;
            } else {
                // Windows below the long reach keep copies in the block.
                write_one_pass_meta_blocks(
                    writer,
                    block,
                    input_base + start,
                    false,
                    max,
                    &mut workspace.one_pass_table,
                    &mut workspace.distance_ring,
                )?;
            }
            return Ok(Copies::Tracked);
        }

        if sparse::is_low_compressibility_block(block) {
            self.write_low_compressibility_meta_blocks(writer, block, workspace.last_byte)?;
            return Ok(Copies::None);
        }

        // Tables reset only once a collector runs on them: blocks before
        // leave them as an earlier stream left them.
        let reset = !core::mem::replace(&mut workspace.history, true);
        if self.path == EncoderPath::FastTwoPass {
            // Binary and text tables differ in size and hash, so the first
            // block picks one for the stream.
            if reset {
                workspace.history_binary = two_pass::looks_binary(block);
            }
            let binary = workspace.history_binary;
            let table = &mut workspace.q1.table;
            let last_distance = workspace.distance_ring.last();
            let max = max.min(tune::Q1_LONG_MAX_DISTANCE);
            return self.write_tokens(
                writer,
                input,
                start,
                input_base,
                tune::Q1_DELAYED_SYMBOLS,
                0,
                &mut workspace.distance_ring,
                |sink| {
                    if binary {
                        two_pass::collect_long::<
                            { tune::Q1_LONG_BINARY_TABLE_SIZE },
                            { tune::Q1_LONG_BINARY_MIN_MATCH },
                            { tune::Q1_LONG_BINARY_TAIL },
                        >(
                            input, start, reset, max, last_distance, table, sink
                        );
                    } else {
                        two_pass::collect_long::<
                            { tune::Q1_LONG_TABLE_SIZE },
                            { tune::Q1_LONG_MIN_MATCH },
                            { tune::Q1_LONG_TAIL },
                        >(
                            input, start, reset, max, last_distance, table, sink
                        );
                    }
                },
            );
        }

        let ring = &mut workspace.distance_ring;
        match self.path {
            EncoderPath::StaticEntropy => {
                let q2 = &mut workspace.q2;
                self.write_tokens(
                    writer,
                    input,
                    start,
                    input_base,
                    tune::MAX_DELAYED_SYMBOLS,
                    // Blocks end meta-blocks early, so few of their commands
                    // say little about whether codes pay off, as one-shot
                    // medium inputs find.
                    0,
                    ring,
                    |sink| q2::collect_history(input, start, reset, input_base, max, q2, sink),
                )
            }
            EncoderPath::RegularNoSplit => {
                let q3 = &mut workspace.q3;
                self.write_tokens(
                    writer,
                    input,
                    start,
                    input_base,
                    tune::MAX_DELAYED_SYMBOLS,
                    0,
                    ring,
                    |sink| q3::collect_history(input, start, reset, max, q3, sink),
                )
            }
            EncoderPath::RegularSplit => {
                let q4 = &mut workspace.q4;
                self.write_tokens(
                    writer,
                    input,
                    start,
                    input_base,
                    tune::Q4_DELAYED_SYMBOLS,
                    0,
                    ring,
                    |sink| q4::collect_history(input, start, reset, input_base, max, q4, sink),
                )
            }
            EncoderPath::ContextModeled => {
                let q5 = &mut workspace.q5;
                self.write_tokens(
                    writer,
                    input,
                    start,
                    input_base,
                    tune::Q5_DELAYED_SYMBOLS,
                    0,
                    ring,
                    |sink| q5::collect_history(input, start, reset, input_base, max, q5, sink),
                )
            }
            EncoderPath::FastOnePass | EncoderPath::FastTwoPass => {
                unreachable!("q0 and q1 are handled above")
            }
        }
    }

    /// Writes low-compressibility `input` as literal-only or stored
    /// meta-blocks. `last_byte` is the byte before it.
    fn write_low_compressibility_meta_blocks(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        last_byte: u8,
    ) -> Result<(), CompressError> {
        if input.len() < tune::LOW_COMPRESS_LITERAL_MIN_INPUT[usize::from(self.quality)] {
            crate::metablock::write_uncompressed_meta_block(writer, input)?;
        } else if input.len() >= tune::LOW_COMPRESS_CONTEXT_MIN_INPUT
            && tune::LOW_COMPRESS_CONTEXT_CODES[usize::from(self.quality)] > 1
        {
            let blocks = input.len().div_ceil(tune::LOW_COMPRESS_CONTEXT_BLOCK_SIZE);
            let mut previous = last_byte;
            for chunk in input.chunks(input.len().div_ceil(blocks)) {
                let mark = writer.mark();
                if !context_literals::write(
                    writer,
                    chunk,
                    previous,
                    tune::LOW_COMPRESS_CONTEXT_CODES[usize::from(self.quality)],
                    tune::LOW_COMPRESS_CONTEXT_ALL_PAIRS[usize::from(self.quality)],
                    tune::LOW_COMPRESS_CONTEXT_SAMPLE[usize::from(self.quality)],
                )? {
                    writer.rewind(mark);
                    crate::metablock::write_uncompressed_meta_block(writer, chunk)?;
                }
                previous = chunk[chunk.len() - 1];
            }
        } else {
            // Equal parts, so no short last part pays for its own code.
            let blocks = input.len().div_ceil(tune::LOW_COMPRESS_LITERAL_BLOCK_SIZE);
            for chunk in input.chunks(input.len().div_ceil(blocks)) {
                write_fast_compressed_literal_meta_block(writer, chunk)?;
            }
        }
        Ok(())
    }

    /// Writes the tokens `collect` pushes for `input[start..]` as in
    /// [`tokens::Writer`], and advances `ring` past their copies.
    #[allow(clippy::too_many_arguments)]
    fn write_tokens(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        start: usize,
        input_base: usize,
        symbol_limit: usize,
        max_static_commands: usize,
        ring: &mut DistanceRing,
        collect: impl FnOnce(&mut tokens::Writer<'_>),
    ) -> Result<Copies, CompressError> {
        let mut sink = tokens::Writer::new(
            writer,
            input,
            start,
            input_base,
            self.max_backward_distance,
            symbol_limit,
            max_static_commands,
        );
        collect(&mut sink);
        sink.finish(ring)?;
        Ok(Copies::Tracked)
    }

    fn write_sparse_binary_meta_block(
        self,
        writer: &mut BitWriter,
        input: &[u8],
        _input_base: usize,
        local_max_backward_distance: usize,
        _global_max_backward_distance: usize,
        workspace: &mut Workspace,
    ) -> Result<Option<Copies>, CompressError> {
        let sparse_decision = sparse::decision(input);
        if !sparse_decision.store_uncompressed {
            return Ok(None);
        }

        match self.path {
            EncoderPath::FastTwoPass => {
                write_split_q1_sparse_binary_meta_blocks(
                    writer,
                    input,
                    local_max_backward_distance,
                    &mut workspace.q1,
                    &mut workspace.distance_ring,
                    self.q1_fast_literal_prefix,
                )?;
                Ok(Some(Copies::Tracked))
            }
            EncoderPath::StaticEntropy => {
                let tokens = sparse::collect_tokens(
                    input,
                    local_max_backward_distance,
                    tune::Q2_LOW_COMPRESS_SPARSE_STRIDE,
                );
                if !tokens.iter().any(|token| token.is_copy()) {
                    write_compressed_literal_meta_block(writer, input)?;
                    return Ok(Some(Copies::None));
                }
                write_token_batches_with_symbol_limit(
                    writer,
                    input,
                    &tokens,
                    tune::MAX_DELAYED_SYMBOLS,
                )?;
                Ok(Some(Copies::Tokens(tokens)))
            }
            EncoderPath::RegularNoSplit => {
                let tokens = sparse::collect_tokens(
                    input,
                    local_max_backward_distance,
                    tune::Q3_LOW_COMPRESS_SPARSE_STRIDE,
                );
                if !tokens.iter().any(|token| token.is_copy()) {
                    write_compressed_literal_meta_block(writer, input)?;
                    return Ok(Some(Copies::None));
                }
                write_regular_token_batches_with_symbol_limit(
                    writer,
                    input,
                    &tokens,
                    tune::MAX_DELAYED_SYMBOLS,
                )?;
                Ok(Some(Copies::Tokens(tokens)))
            }
            EncoderPath::RegularSplit => {
                let tokens = sparse::collect_tokens(
                    input,
                    local_max_backward_distance,
                    tune::Q4_LOW_COMPRESS_SPARSE_STRIDE,
                );
                if !tokens.iter().any(|token| token.is_copy()) {
                    write_compressed_literal_meta_block(writer, input)?;
                    return Ok(Some(Copies::None));
                }
                write_regular_token_batches_with_symbol_limit(
                    writer,
                    input,
                    &tokens,
                    tune::LOW_COMPRESS_DELAYED_SYMBOLS,
                )?;
                Ok(Some(Copies::Tokens(tokens)))
            }
            EncoderPath::ContextModeled => {
                let tokens = sparse::collect_tokens(
                    input,
                    local_max_backward_distance,
                    tune::Q5_LOW_COMPRESS_SPARSE_STRIDE,
                );
                if !tokens.iter().any(|token| token.is_copy()) {
                    write_compressed_literal_meta_block(writer, input)?;
                    return Ok(Some(Copies::None));
                }
                write_regular_token_batches_with_symbol_limit(
                    writer,
                    input,
                    &tokens,
                    tune::LOW_COMPRESS_DELAYED_SYMBOLS,
                )?;
                Ok(Some(Copies::Tokens(tokens)))
            }
            EncoderPath::FastOnePass => unreachable!("q0 sparse path is handled separately"),
        }
    }
}

fn write_split_q1_sparse_binary_meta_blocks(
    writer: &mut BitWriter,
    input: &[u8],
    local_max_backward_distance: usize,
    workspace: &mut q1::Workspace,
    distance_ring: &mut DistanceRing,
    fast_literal_prefix: bool,
) -> Result<(), CompressError> {
    for (block_index, chunk) in input.chunks(tune::Q1_LOW_COMPRESS_BLOCK_SIZE).enumerate() {
        let block_in_group = block_index & tune::Q1_LOW_COMPRESS_STORE_BLOCK_MASK;
        if (tune::Q1_LOW_COMPRESS_STORE_BLOCKS & (1 << block_in_group)) != 0 {
            crate::metablock::write_uncompressed_meta_block(writer, chunk)?;
            continue;
        }

        let has_copy = {
            let batch = q1::collect_with_64k_sparse_stride(
                chunk,
                local_max_backward_distance.min(chunk.len()),
                workspace,
            );
            batch.has_copy()
        };
        if !has_copy {
            write_compressed_literal_meta_block(writer, chunk)?;
            continue;
        }
        q1::write(writer, chunk, chunk.len(), workspace, fast_literal_prefix)?;
        workspace.advance_distance_ring(distance_ring);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EncoderPath {
    FastOnePass,
    FastTwoPass,
    StaticEntropy,
    RegularNoSplit,
    RegularSplit,
    ContextModeled,
}

impl EncoderPath {
    const fn for_quality(quality: u8) -> Self {
        match quality {
            0 => Self::FastOnePass,
            1 => Self::FastTwoPass,
            2 => Self::StaticEntropy,
            3 => Self::RegularNoSplit,
            4 => Self::RegularSplit,
            _ => Self::ContextModeled,
        }
    }

    const fn min_match_len(self) -> usize {
        match self {
            Self::FastOnePass => 5,
            Self::FastTwoPass => 4,
            Self::StaticEntropy => min_match_len(2),
            Self::RegularNoSplit => min_match_len(3),
            Self::RegularSplit => min_match_len(4),
            Self::ContextModeled => min_match_len(5),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Token {
    insert_start: usize,
    insert_len: usize,
    copy_len: usize,
    copy_len_code: usize,
    distance: usize,
    distance_code: Option<u16>,
    use_last_distance: bool,
}

impl Token {
    const fn is_copy(self) -> bool {
        self.copy_len != 0
    }

    const fn block_len(self) -> usize {
        self.insert_len + self.copy_len
    }

    const fn copy_len_code(self) -> usize {
        if self.copy_len_code == 0 {
            self.copy_len
        } else {
            self.copy_len_code
        }
    }
}

const LITERAL_BYTE_SCORE: usize = 135;
const DISTANCE_BIT_PENALTY: usize = 30;
const SCORE_BASE: usize = DISTANCE_BIT_PENALTY * 8 * core::mem::size_of::<usize>();
const MIN_SCORE: usize = SCORE_BASE + 100;

#[inline]
fn literal_only(input_len: usize) -> Vec<Token> {
    if input_len == 0 {
        return Vec::new();
    }
    vec![Token {
        insert_start: 0,
        insert_len: input_len,
        copy_len: 0,
        copy_len_code: 0,
        distance: 0,
        distance_code: None,
        use_last_distance: false,
    }]
}

#[inline]
fn score_distance(len: usize, distance: usize) -> usize {
    SCORE_BASE + LITERAL_BYTE_SCORE * len
        - DISTANCE_BIT_PENALTY * (usize::BITS as usize - 1 - distance.leading_zeros() as usize)
}

#[inline]
fn score_last_distance(len: usize) -> usize {
    SCORE_BASE + LITERAL_BYTE_SCORE * len + 15
}

#[inline]
fn compute_distance_code(
    distance: usize,
    max_backward_distance: usize,
    dist_cache: [usize; 4],
) -> usize {
    if distance <= max_backward_distance {
        let distance_plus_3 = distance + 3;
        let offset0 = distance_plus_3.wrapping_sub(dist_cache[0]);
        let offset1 = distance_plus_3.wrapping_sub(dist_cache[1]);
        if distance == dist_cache[0] {
            return 0;
        }
        if distance == dist_cache[1] {
            return 1;
        }
        if offset0 < 7 {
            return (0x0975_0468_usize >> (4 * offset0)) & 0x0f;
        }
        if offset1 < 7 {
            return (0x0fdb_1ace_usize >> (4 * offset1)) & 0x0f;
        }
        if distance == dist_cache[2] {
            return 2;
        }
        if distance == dist_cache[3] {
            return 3;
        }
    }
    distance + 15
}

#[inline]
fn simple_dictionary_match_len(input: &[u8], pos: usize, word: &[u8], max_len: usize) -> usize {
    let Some(candidate) = input.get(pos..pos.saturating_add(max_len)) else {
        return 0;
    };
    candidate
        .iter()
        .zip(word)
        .take_while(|(left, right)| left == right)
        .count()
}

/// Whether a command symbol can repeat the last distance of `token`, which
/// takes an insert length code below 8 and a copy length code below 16.
fn token_supports_last_distance(token: Token) -> bool {
    token.insert_len < 10 && (2..70).contains(&token.copy_len)
}

/// Whether `distance` has a distance code without postfix bits or direct
/// codes, which reach 2^25 - 4.
const fn has_distance_code(distance: usize) -> bool {
    distance != 0 && distance <= (1 << 25) - 4
}

/// Meta-blocks of q2 tokens with at most this many commands get the static
/// command and distance codes.
const Q2_MAX_STATIC_COMMANDS: usize = 1024;

/// Writes q2 `tokens` in meta-blocks of about `symbol_limit` symbols.
fn write_token_batches_with_symbol_limit(
    writer: &mut BitWriter,
    input: &[u8],
    tokens: &[Token],
    symbol_limit: usize,
) -> Result<(), CompressError> {
    tokens::write(writer, input, tokens, symbol_limit, Q2_MAX_STATIC_COMMANDS)
}

/// Writes `tokens` in meta-blocks of about `symbol_limit` symbols.
fn write_regular_token_batches_with_symbol_limit(
    writer: &mut BitWriter,
    input: &[u8],
    tokens: &[Token],
    symbol_limit: usize,
) -> Result<(), CompressError> {
    tokens::write(writer, input, tokens, symbol_limit, 0)
}

fn push_unique(symbols: &mut Vec<u16>, symbol: u16) {
    if !symbols.contains(&symbol) {
        symbols.push(symbol);
    }
}

const fn min_match_len(quality: u8) -> usize {
    match quality {
        0 => 5,
        1 => 64,
        2 => 48,
        3 => 32,
        4 => 24,
        _ => 16,
    }
}

fn q2_tiny_balanced_literal_prefix_is_likely_safe(input: &[u8]) -> bool {
    let tiny_input =
        (tune::Q2_TINY_PREFIX_MIN_INPUT..=tune::Q2_TINY_PREFIX_MAX_INPUT).contains(&input.len());
    let tiny_comment = tiny_input && input.starts_with(b"/*!");
    let tiny_css = tiny_input && input.starts_with(b"@");
    tiny_comment || tiny_css
}

#[inline(always)]
fn hash_word_q0(word: u64, shift: usize) -> usize {
    (((word << 24).wrapping_mul(0x1e35_a7bd)) >> shift) as usize
}

#[inline(always)]
fn read_u64_le(input: &[u8], pos: usize) -> u64 {
    load::read_u64_le_trusted(input, pos)
}

#[inline(always)]
fn read_u32_le(input: &[u8], pos: usize) -> u32 {
    load::read_u32_le_trusted(input, pos)
}

#[inline(always)]
fn match_len(input: &[u8], previous: usize, pos: usize, max_len: usize) -> usize {
    let mut len = 0;
    if max_len >= 8 {
        let diff = read_u64_le(input, previous) ^ read_u64_le(input, pos);
        if diff != 0 {
            return diff.trailing_zeros() as usize / 8;
        }
        len = 8;
    }
    if max_len >= 16 {
        let diff = read_u64_le(input, previous + 8) ^ read_u64_le(input, pos + 8);
        if diff != 0 {
            return 8 + diff.trailing_zeros() as usize / 8;
        }
        len = 16;
    }
    let previous_bytes = &input[previous..previous + max_len];
    let pos_bytes = &input[pos..pos + max_len];
    while len + 8 <= max_len {
        let diff = read_u64_le(previous_bytes, len) ^ read_u64_le(pos_bytes, len);
        if diff != 0 {
            return len + diff.trailing_zeros() as usize / 8;
        }
        len += 8;
    }
    while len < max_len && previous_bytes[len] == pos_bytes[len] {
        len += 1;
    }
    len
}

fn write_compressed_literal_meta_block(
    writer: &mut BitWriter,
    input: &[u8],
) -> Result<(), CompressError> {
    if input.is_empty() || input.len() > MAX_META_BLOCK_SIZE {
        return Err(BurliError::Format("invalid compressed Brotli block size"));
    }

    let insert = insert_length_code(input.len())?;
    let command_symbol = command_symbol_for_insert(insert.code)?;

    write_meta_block_len(writer, input.len())?;
    write_block_and_context_header(writer)?;
    let mut literal_frequencies = vec![0_usize; LITERAL_ALPHABET_SIZE];
    for &literal in input {
        literal_frequencies[usize::from(literal)] += 1;
    }
    let literal_codes =
        write_prefix_code_from_frequencies(writer, LITERAL_ALPHABET_SIZE, &literal_frequencies)?;
    let literal_code_map = symbol_code_map(&literal_codes, LITERAL_ALPHABET_SIZE);
    write_simple_prefix_code_single(writer, COMMAND_ALPHABET_SIZE, command_symbol)?;
    write_simple_prefix_code_single(writer, 64, 0)?;
    writer.write_bits_trusted(insert.extra_bits, u64::from(insert.extra));
    for &literal in input {
        write_literal(writer, &literal_code_map, literal)?;
    }
    Ok(())
}

/// Literal-only meta-block with a literal code of at most `FAST_CODE_BITS`
/// bits, which lets four literals share one bit write.
fn write_fast_compressed_literal_meta_block(
    writer: &mut BitWriter,
    input: &[u8],
) -> Result<(), CompressError> {
    if input.is_empty() || input.len() > MAX_META_BLOCK_SIZE {
        return Err(BurliError::Format("invalid compressed Brotli block size"));
    }

    let insert = insert_length_code(input.len())?;
    let command_symbol = command_symbol_for_insert(insert.code)?;

    writer.reserve(input.len() + 512);
    write_meta_block_len(writer, input.len())?;
    write_block_and_context_header(writer)?;
    let literal_frequencies = literal_histogram(input);
    let mut prefix = PrefixCodeScratch::default();
    prefix.reserve_for(LITERAL_ALPHABET_SIZE, LITERAL_ALPHABET_SIZE);
    let literal_code_map =
        write_fast_literal_prefix_code(writer, &literal_frequencies, &mut prefix)?;
    write_simple_prefix_code_single(writer, COMMAND_ALPHABET_SIZE, command_symbol)?;
    write_simple_prefix_code_single(writer, 64, 0)?;
    writer.write_bits_trusted(insert.extra_bits, u64::from(insert.extra));
    let literal_bits = literal_frequencies
        .iter()
        .zip(&literal_code_map)
        .filter(|&(&count, _)| count != 0)
        .map(|(&count, code)| count * usize::from(code.len()))
        .sum();
    write_literals_in_fours(writer, input, &literal_code_map, literal_bits);
    Ok(())
}

const LITERAL_HISTOGRAM_SPLIT_MIN_INPUT: usize = 4096;

/// Byte counts of `input`. Eight tables, one per position modulo 8, keep
/// repeats of one byte value from waiting on the same counter. Byte
/// patterns with a period of 2 or 4, like 16-bit samples, would still
/// collide with four tables.
fn literal_histogram(input: &[u8]) -> [usize; LITERAL_ALPHABET_SIZE] {
    debug_assert!(input.len() <= MAX_META_BLOCK_SIZE);
    if input.len() < LITERAL_HISTOGRAM_SPLIT_MIN_INPUT {
        // Clearing and merging eight tables costs more than it saves here.
        let mut counts = [0_usize; LITERAL_ALPHABET_SIZE];
        for &byte in input {
            counts[usize::from(byte)] += 1;
        }
        return counts;
    }
    let mut tables = [[0_u32; LITERAL_ALPHABET_SIZE]; 8];
    let (chunks, remainder) = input.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        for (lane, table) in tables.iter_mut().enumerate() {
            table[((word >> (8 * lane)) & 0xff) as usize] += 1;
        }
    }
    for &byte in remainder {
        tables[0][usize::from(byte)] += 1;
    }
    let mut counts = [0_usize; LITERAL_ALPHABET_SIZE];
    for (symbol, count) in counts.iter_mut().enumerate() {
        *count = tables.iter().map(|table| table[symbol]).sum::<u32>() as usize;
    }
    counts
}

/// Writes a literal prefix code of at most `FAST_CODE_BITS` bits with the
/// static code-length code. When the Huffman code is too deep, raises the
/// smallest counts until it fits, as Google's encoder does.
fn write_fast_literal_prefix_code(
    writer: &mut BitWriter,
    frequencies: &[usize; LITERAL_ALPHABET_SIZE],
    scratch: &mut PrefixCodeScratch,
) -> Result<[DenseSymbolCode; LITERAL_ALPHABET_SIZE], CompressError> {
    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }

    let mut map = [MISSING_DENSE_SYMBOL_CODE; LITERAL_ALPHABET_SIZE];
    if scratch.used.len() <= MAX_SIMPLE_PREFIX_SYMBOLS {
        let mut symbols = [0_u16; MAX_SIMPLE_PREFIX_SYMBOLS];
        for (index, &(symbol, _)) in scratch.used.iter().enumerate() {
            symbols[index] = symbol;
        }
        write_simple_dense_prefix_code(writer, &symbols[..scratch.used.len()], &mut map)?;
        return Ok(map);
    }

    scratch.lengths.clear();
    scratch.lengths.resize(LITERAL_ALPHABET_SIZE, 0);
    raise_counts_until_huffman_fits(FAST_CODE_BITS, scratch);
    fill_dense_symbol_code_map_from_lengths(&scratch.lengths, &mut map);
    write_fast_complex_prefix_code_lengths_with_scratch(writer, scratch)?;
    Ok(map)
}

/// Writes every byte of `input` with `codes`, four per bit write. Every byte
/// needs a code of at most `FAST_CODE_BITS` bits, and `total_bits` must be
/// the length of the whole encoding.
fn write_literals_in_fours(
    writer: &mut BitWriter,
    input: &[u8],
    codes: &[DenseSymbolCode; LITERAL_ALPHABET_SIZE],
    total_bits: usize,
) {
    const _: () = assert!(4 * FAST_CODE_BITS <= MAX_BITS_PER_OP);
    let code = |byte: u8| {
        let code = codes[usize::from(byte)];
        debug_assert!(code.len() <= FAST_CODE_BITS);
        (u64::from(code.bits()), code.len())
    };
    let (chunks, remainder) = input.as_chunks::<4>();
    let remainder_bits = remainder
        .iter()
        .map(|&byte| usize::from(code(byte).1))
        .sum::<usize>();
    writer.write_bits_batch_trusted_fits(
        total_bits - remainder_bits,
        chunks.iter().map(|chunk| {
            let (mut bits, mut width) = code(chunk[0]);
            for &byte in &chunk[1..] {
                let (next_bits, next_width) = code(byte);
                bits |= next_bits << width;
                width += next_width;
            }
            (width, bits)
        }),
    );
    for &byte in remainder {
        let (bits, width) = code(byte);
        writer.write_bits_trusted_fits(width, bits);
    }
}

fn write_static_command_and_distance_prefix_codes(writer: &mut BitWriter) {
    writer.write_bits_trusted_fits(56, 0x0092_6244_1630_7003);
    writer.write_bits_trusted_fits(3, 0);
    write_static_distance_prefix_code(writer);
}

fn write_static_distance_prefix_code(writer: &mut BitWriter) {
    writer.write_bits_trusted_fits(28, 0x0369_dc03);
}

fn write_block_and_context_header(writer: &mut BitWriter) -> Result<(), CompressError> {
    write_var_len_u8(writer, 0)?;
    write_var_len_u8(writer, 0)?;
    write_var_len_u8(writer, 0)?;
    writer.write_bits(2, 0)?;
    writer.write_bits(4, 0)?;
    writer.write_bits(2, 0)?;
    write_var_len_u8(writer, 0)?;
    write_var_len_u8(writer, 0)
}

fn write_meta_block_len(writer: &mut BitWriter, len: usize) -> Result<(), CompressError> {
    if len == 0 || len > MAX_META_BLOCK_SIZE {
        return Err(BurliError::Format("invalid compressed Brotli block size"));
    }

    let len_minus_one = len - 1;
    let significant_bits = if len == 1 {
        1
    } else {
        usize::BITS - len_minus_one.leading_zeros()
    };
    let nibbles = if significant_bits < 16 {
        4
    } else {
        significant_bits.div_ceil(4) as usize
    };
    debug_assert!((4..=6).contains(&nibbles));

    writer.write_bits(1, 0)?;
    writer.write_bits(2, (nibbles - 4) as u64)?;
    writer.write_bits((nibbles * 4) as u8, len_minus_one as u64)?;
    writer.write_bits(1, 0)
}

fn write_var_len_u8(writer: &mut BitWriter, value: usize) -> Result<(), CompressError> {
    if value == 0 {
        return writer.write_bits(1, 0);
    }
    if value == 1 {
        writer.write_bits(1, 1)?;
        return writer.write_bits(3, 0);
    }

    // Values from `1 << width` take `width` extra bits.
    let width = value.ilog2();
    if width > 7 {
        return Err(BurliError::Format("Brotli varlen u8 value exceeds range"));
    }
    writer.write_bits(1, 1)?;
    writer.write_bits(3, u64::from(width))?;
    writer.write_bits(width as u8, (value - (1_usize << width)) as u64)
}

fn write_code_length_code_len(writer: &mut BitWriter, len: u8) -> Result<(), CompressError> {
    let (width, bits) = match len {
        0 => (2, 0),
        1 => (4, 7),
        2 => (3, 3),
        3 => (2, 2),
        4 => (2, 1),
        5 => (4, 15),
        _ => return Err(BurliError::Format("unsupported Brotli code length code")),
    };
    writer.write_bits_trusted_fits(width, bits);
    Ok(())
}

fn write_prefix_code_from_frequencies(
    writer: &mut BitWriter,
    alphabet_size: usize,
    frequencies: &[usize],
) -> Result<Vec<SymbolCode>, CompressError> {
    write_prefix_code_from_frequencies_with_max_bits(
        writer,
        alphabet_size,
        frequencies,
        MAX_CODE_BITS,
    )
}

fn write_prefix_code_from_frequencies_with_max_bits(
    writer: &mut BitWriter,
    alphabet_size: usize,
    frequencies: &[usize],
    max_bits: u8,
) -> Result<Vec<SymbolCode>, CompressError> {
    if frequencies.len() != alphabet_size {
        return Err(BurliError::Format("Brotli prefix alphabet size mismatch"));
    }

    let used = frequencies
        .iter()
        .enumerate()
        .filter_map(|(symbol, &frequency)| (frequency != 0).then_some((symbol as u16, frequency)))
        .collect::<Vec<_>>();
    if used.is_empty() {
        return write_simple_prefix_code_symbols(writer, alphabet_size, &[0]);
    }
    if used.len() <= MAX_SIMPLE_PREFIX_SYMBOLS {
        let symbols = used.iter().map(|&(symbol, _)| symbol).collect::<Vec<_>>();
        return write_simple_prefix_code_symbols(writer, alphabet_size, &symbols);
    }

    let lengths = limited_huffman_code_lengths(frequencies, max_bits);

    write_complex_prefix_code_lengths(writer, &lengths)?;
    Ok(symbol_codes_from_lengths(&lengths))
}

fn write_dense_prefix_code_array_from_frequencies_with_scratch_max_bits<const N: usize>(
    writer: &mut BitWriter,
    frequencies: &[usize; N],
    scratch: &mut PrefixCodeScratch,
    max_bits: u8,
) -> Result<[DenseSymbolCode; N], CompressError> {
    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }

    let mut map = [MISSING_DENSE_SYMBOL_CODE; N];
    if scratch.used.is_empty() {
        write_simple_dense_prefix_code(writer, &[0], &mut map)?;
        return Ok(map);
    }
    if scratch.used.len() <= MAX_SIMPLE_PREFIX_SYMBOLS {
        let mut symbols = [0_u16; MAX_SIMPLE_PREFIX_SYMBOLS];
        for (index, &(symbol, _)) in scratch.used.iter().enumerate() {
            symbols[index] = symbol;
        }
        write_simple_dense_prefix_code(writer, &symbols[..scratch.used.len()], &mut map)?;
        return Ok(map);
    }

    code_lengths_from_current_used_with_scratch(N, max_bits, scratch);

    fill_dense_symbol_code_map_from_lengths(&scratch.lengths, &mut map);
    write_complex_prefix_code_lengths_with_scratch(writer, scratch)?;
    Ok(map)
}

fn write_fast_dense_prefix_code_array_from_frequencies_with_scratch<const N: usize>(
    writer: &mut BitWriter,
    frequencies: &[usize; N],
    scratch: &mut PrefixCodeScratch,
) -> Result<[DenseSymbolCode; N], CompressError> {
    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }

    let mut map = [MISSING_DENSE_SYMBOL_CODE; N];
    if scratch.used.is_empty() {
        write_simple_dense_prefix_code(writer, &[0], &mut map)?;
        return Ok(map);
    }
    if scratch.used.len() <= MAX_SIMPLE_PREFIX_SYMBOLS {
        let mut symbols = [0_u16; MAX_SIMPLE_PREFIX_SYMBOLS];
        for (index, &(symbol, _)) in scratch.used.iter().enumerate() {
            symbols[index] = symbol;
        }
        write_simple_dense_prefix_code(writer, &symbols[..scratch.used.len()], &mut map)?;
        return Ok(map);
    }

    code_lengths_from_current_used_with_scratch(N, FAST_CODE_BITS, scratch);

    fill_dense_symbol_code_map_from_lengths(&scratch.lengths, &mut map);
    write_fast_complex_prefix_code_lengths_with_scratch(writer, scratch)?;
    Ok(map)
}

fn write_balanced_fast_dense_prefix_code_array_from_frequencies_with_scratch<const N: usize>(
    writer: &mut BitWriter,
    frequencies: &[usize; N],
    scratch: &mut PrefixCodeScratch,
) -> Result<[DenseSymbolCode; N], CompressError> {
    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }

    let mut map = [MISSING_DENSE_SYMBOL_CODE; N];
    if scratch.used.is_empty() {
        write_simple_dense_prefix_code(writer, &[0], &mut map)?;
        return Ok(map);
    }
    if scratch.used.len() <= MAX_SIMPLE_PREFIX_SYMBOLS {
        let mut symbols = [0_u16; MAX_SIMPLE_PREFIX_SYMBOLS];
        for (index, &(symbol, _)) in scratch.used.iter().enumerate() {
            symbols[index] = symbol;
        }
        write_simple_dense_prefix_code(writer, &symbols[..scratch.used.len()], &mut map)?;
        return Ok(map);
    }

    scratch.lengths.clear();
    scratch.lengths.resize(N, 0);
    balanced_code_lengths_into(N, &mut scratch.used, FAST_CODE_BITS, &mut scratch.lengths);

    fill_dense_symbol_code_map_from_lengths(&scratch.lengths, &mut map);
    write_fast_complex_prefix_code_lengths_with_scratch(writer, scratch)?;
    Ok(map)
}

fn code_lengths_from_current_used_with_scratch(
    alphabet_size: usize,
    max_bits: u8,
    scratch: &mut PrefixCodeScratch,
) {
    scratch.lengths.clear();
    scratch.lengths.resize(alphabet_size, 0);
    if scratch.used.is_empty() {
        scratch.lengths[0] = 1;
        return;
    }
    if scratch.used.len() == 1 {
        scratch.lengths[usize::from(scratch.used[0].0)] = 1;
        return;
    }

    raise_counts_until_huffman_fits(max_bits, scratch);
}

/// Builds Huffman lengths for `scratch.used`, doubling a floor under the
/// counts until no code is longer than `max_bits`, as Google's encoder does.
/// A balanced code instead would spend about eight bits on every literal.
fn raise_counts_until_huffman_fits(max_bits: u8, scratch: &mut PrefixCodeScratch) {
    let mut floor = 1;
    while !huffman_code_lengths_from_current_used_with_scratch(max_bits, scratch) {
        floor *= 2;
        for (_, frequency) in &mut scratch.used {
            *frequency = (*frequency).max(floor);
        }
    }
}

fn code_lengths_from_dense_frequencies_with_scratch<const N: usize>(
    frequencies: &[usize; N],
    max_bits: u8,
    scratch: &mut PrefixCodeScratch,
) {
    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }
    code_lengths_from_current_used_with_scratch(N, max_bits, scratch);
}

fn code_lengths_from_frequencies(
    alphabet_size: usize,
    frequencies: &[usize],
    max_bits: u8,
) -> Result<Vec<u8>, CompressError> {
    if frequencies.len() != alphabet_size {
        return Err(BurliError::Format("Brotli prefix alphabet size mismatch"));
    }

    let used = frequencies
        .iter()
        .enumerate()
        .filter_map(|(symbol, &frequency)| (frequency != 0).then_some((symbol as u16, frequency)))
        .collect::<Vec<_>>();
    if used.is_empty() {
        let mut lengths = vec![0_u8; alphabet_size];
        lengths[0] = 1;
        return Ok(lengths);
    }
    if used.len() == 1 {
        let mut lengths = vec![0_u8; alphabet_size];
        lengths[usize::from(used[0].0)] = 1;
        return Ok(lengths);
    }

    Ok(limited_huffman_code_lengths(frequencies, max_bits))
}

/// Huffman code lengths of at most `max_bits` for at least two used
/// symbols. Raises the smallest counts until the code fits, like
/// [`raise_counts_until_huffman_fits`].
fn limited_huffman_code_lengths(frequencies: &[usize], max_bits: u8) -> Vec<u8> {
    if let Some(lengths) = huffman_code_lengths(frequencies, max_bits) {
        return lengths;
    }
    debug_assert!(
        frequencies
            .iter()
            .filter(|&&frequency| frequency != 0)
            .count()
            >= 2
    );
    let mut raised = frequencies.to_vec();
    let mut floor = 1;
    loop {
        floor *= 2;
        for frequency in raised.iter_mut().filter(|frequency| **frequency != 0) {
            *frequency = (*frequency).max(floor);
        }
        if let Some(lengths) = huffman_code_lengths(&raised, max_bits) {
            return lengths;
        }
    }
}

fn balanced_code_lengths_into(
    alphabet_size: usize,
    used: &mut [(u16, usize)],
    max_bits: u8,
    lengths: &mut [u8],
) {
    debug_assert_eq!(lengths.len(), alphabet_size);
    used.sort_unstable_by(
        |&(left_symbol, left_frequency), &(right_symbol, right_frequency)| {
            right_frequency
                .cmp(&left_frequency)
                .then_with(|| left_symbol.cmp(&right_symbol))
        },
    );

    lengths.fill(0);
    let base_bits = ceil_log2(used.len()).unwrap().min(max_bits);
    let short_count = (1_usize << base_bits) - used.len();
    for (rank, &(symbol, _)) in used.iter().enumerate() {
        lengths[usize::from(symbol)] = if rank < short_count {
            base_bits - 1
        } else {
            base_bits
        };
    }
}

fn huffman_code_lengths(frequencies: &[usize], max_bits: u8) -> Option<Vec<u8>> {
    let mut keys = frequencies
        .iter()
        .enumerate()
        .filter(|&(_, &frequency)| frequency != 0)
        .map(|(symbol, &frequency)| huffman_key(frequency, symbol))
        .collect::<Vec<_>>();
    let mut lengths = vec![0_u8; frequencies.len()];
    huffman_lengths_from_keys(
        &mut keys,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut lengths,
        max_bits,
    )
    .then_some(lengths)
}

fn huffman_code_lengths_with_scratch(
    frequencies: &[usize],
    max_bits: u8,
    scratch: &mut PrefixCodeScratch,
) -> bool {
    scratch.keys.clear();
    scratch.keys.extend(
        frequencies
            .iter()
            .enumerate()
            .filter(|&(_, &frequency)| frequency != 0)
            .map(|(symbol, &frequency)| huffman_key(frequency, symbol)),
    );
    scratch.lengths.clear();
    scratch.lengths.resize(frequencies.len(), 0);
    huffman_lengths_from_keys(
        &mut scratch.keys,
        &mut scratch.sorted_keys,
        &mut scratch.parent_keys,
        &mut scratch.parents,
        &mut scratch.lengths,
        max_bits,
    )
}

fn huffman_code_lengths_from_current_used_with_scratch(
    max_bits: u8,
    scratch: &mut PrefixCodeScratch,
) -> bool {
    scratch.keys.clear();
    scratch.keys.extend(
        scratch
            .used
            .iter()
            .map(|&(symbol, frequency)| huffman_key(frequency, usize::from(symbol))),
    );
    huffman_lengths_from_keys(
        &mut scratch.keys,
        &mut scratch.sorted_keys,
        &mut scratch.parent_keys,
        &mut scratch.parents,
        &mut scratch.lengths,
        max_bits,
    )
}

/// Sort key of a Huffman node: its frequency, then its smallest symbol.
fn huffman_key(frequency: usize, symbol: usize) -> u64 {
    debug_assert!((frequency as u64) < 1 << 48);
    debug_assert!(u16::try_from(symbol).is_ok());
    ((frequency as u64) << 16) | symbol as u64
}

/// Writes Huffman code lengths into `lengths[symbol]` for the leaves in
/// `keys`, which [`huffman_key`] built in increasing symbol order. Returns
/// false for fewer than two leaves or when a code would be longer than
/// `max_bits`, without writing.
///
/// The two-queue construction merges the two smallest keys each step. A
/// leaf wins a tie with an internal node, which cannot happen for distinct
/// symbols anyway. An internal node's key is the sum of its children's
/// frequencies and their smallest symbol.
fn huffman_lengths_from_keys(
    keys: &mut Vec<u64>,
    sorted_keys: &mut Vec<u64>,
    parent_keys: &mut Vec<u64>,
    parents: &mut Vec<u16>,
    lengths: &mut [u8],
    max_bits: u8,
) -> bool {
    let leaves = keys.len();
    if leaves <= 1 {
        return false;
    }
    debug_assert!(u16::try_from(2 * leaves - 1).is_ok());
    sort_huffman_keys(keys, sorted_keys);
    // Sentinels let the merge read one past the end of either queue.
    keys.push(u64::MAX);
    parent_keys.clear();
    parent_keys.resize(leaves, u64::MAX);

    // Nodes `0..leaves` are the sorted leaves, and node `leaves + i` is the
    // `i`th internal node. Every parent index is larger than its children's.
    let nodes = 2 * leaves - 1;
    parents.clear();
    parents.resize(nodes, 0);
    let mut leaf = 0;
    let mut internal = 0;
    for parent in 0..leaves - 1 {
        let (first, first_key) =
            pop_huffman_node(keys, parent_keys, leaves, &mut leaf, &mut internal);
        let (second, second_key) =
            pop_huffman_node(keys, parent_keys, leaves, &mut leaf, &mut internal);
        parents[first] = (leaves + parent) as u16;
        parents[second] = (leaves + parent) as u16;
        let frequency = (first_key >> 16) + (second_key >> 16);
        let symbol = (first_key & 0xffff).min(second_key & 0xffff);
        parent_keys[parent] = (frequency << 16) | symbol;
    }
    keys.pop();

    // Replace each parent index with the node's depth, from the root down.
    // The root keeps zero.
    for node in (0..nodes - 1).rev() {
        parents[node] = parents[usize::from(parents[node])] + 1;
    }
    if parents[..leaves]
        .iter()
        .any(|&depth| depth > u16::from(max_bits))
    {
        return false;
    }
    for (&key, &depth) in keys.iter().zip(&parents[..leaves]) {
        lengths[(key & 0xffff) as usize] = depth as u8;
    }
    true
}

/// Takes the smaller head of the leaf and internal queues without a
/// data-dependent branch. Both queues end in a `u64::MAX` sentinel.
#[inline(always)]
fn pop_huffman_node(
    keys: &[u64],
    parent_keys: &[u64],
    leaves: usize,
    leaf: &mut usize,
    internal: &mut usize,
) -> (usize, u64) {
    let leaf_key = keys[*leaf];
    let internal_key = parent_keys[*internal];
    let take_leaf = leaf_key <= internal_key;
    let node = if take_leaf { *leaf } else { leaves + *internal };
    *leaf += usize::from(take_leaf);
    *internal += usize::from(!take_leaf);
    (node, leaf_key.min(internal_key))
}

/// Sorts Huffman keys that are in increasing symbol order. A stable radix
/// sort on the frequency bytes keeps that order among equal frequencies,
/// which sorts the whole keys.
fn sort_huffman_keys(keys: &mut Vec<u64>, buffer: &mut Vec<u64>) {
    debug_assert!(
        keys.windows(2)
            .all(|pair| (pair[0] & 0xffff) < (pair[1] & 0xffff))
    );
    let max_frequency = keys.iter().map(|&key| key >> 16).max().unwrap_or(0);
    let digits = (u64::BITS - max_frequency.leading_zeros()).div_ceil(8);
    buffer.clear();
    buffer.resize(keys.len(), 0);
    for digit in 0..digits {
        let shift = 16 + 8 * digit;
        let mut starts = [0_u16; 256];
        for &key in keys.iter() {
            starts[((key >> shift) & 0xff) as usize] += 1;
        }
        let mut next = 0_u16;
        for start in &mut starts {
            let count = *start;
            *start = next;
            next += count;
        }
        for &key in keys.iter() {
            let bucket = &mut starts[((key >> shift) & 0xff) as usize];
            buffer[usize::from(*bucket)] = key;
            *bucket += 1;
        }
        core::mem::swap(keys, buffer);
    }
}

fn write_complex_prefix_code_lengths(
    writer: &mut BitWriter,
    lengths: &[u8],
) -> Result<(), CompressError> {
    let tree = encode_code_length_tree(lengths)?;
    let mut tree_frequencies = [0_usize; CODE_LENGTH_ALPHABET_SIZE];
    for &entry in &tree {
        tree_frequencies[usize::from(code_length_tree_symbol(entry))] += 1;
    }

    let code_length_lengths =
        code_lengths_from_frequencies(CODE_LENGTH_ALPHABET_SIZE, &tree_frequencies, 5)?;
    write_code_length_code_lengths(writer, &code_length_lengths, &tree_frequencies)?;

    let single_code = single_non_zero_symbol(&tree_frequencies);
    let mut code_length_code_map = [MISSING_DENSE_SYMBOL_CODE; CODE_LENGTH_ALPHABET_SIZE];
    fill_dense_symbol_code_map_from_lengths(&code_length_lengths, &mut code_length_code_map);
    for &entry in &tree {
        let symbol = code_length_tree_symbol(entry);
        let extra_bits = code_length_tree_extra_bits(entry);
        let mut width = 0;
        let mut bits = 0;
        if single_code != Some(usize::from(symbol)) {
            let code = code_length_code_map[usize::from(symbol)];
            debug_assert!(code.len() != u8::MAX);
            width = code.len();
            bits = u64::from(code.bits());
        }
        match symbol {
            16 => {
                bits |= u64::from(extra_bits) << width;
                width += 2;
            }
            17 => {
                bits |= u64::from(extra_bits) << width;
                width += 3;
            }
            _ => {}
        }
        writer.write_bits_trusted_fits(width, bits);
    }
    Ok(())
}

fn write_fast_complex_prefix_code_lengths_with_scratch(
    writer: &mut BitWriter,
    scratch: &mut PrefixCodeScratch,
) -> Result<(), CompressError> {
    write_fast_complex_prefix_code_lengths(writer, &scratch.lengths)
}

/// Writes `lengths` with the static code-length code in one pass. Runs use
/// repeat codes 16 and 17 by the same rules as [`encode_code_length_tree_into`].
fn write_fast_complex_prefix_code_lengths(
    writer: &mut BitWriter,
    lengths: &[u8],
) -> Result<(), CompressError> {
    let trimmed_len = lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(0, |index| index + 1);
    if trimmed_len == 0 {
        return Err(BurliError::Format("empty Brotli Huffman code"));
    }
    if lengths[..trimmed_len]
        .iter()
        .any(|&len| len > FAST_CODE_BITS)
    {
        return Err(BurliError::Format("Brotli Huffman code length exceeds 14"));
    }

    writer.write_bits_trusted_fits(40, 0x00ff_5555_5554);
    let mut pending_bits = 0_u64;
    let mut pending_width = 0_u8;
    let mut emit = |symbol: u8, extra: u8| {
        let symbol = usize::from(symbol);
        let len = STATIC_CODE_LENGTH_DEPTH[symbol];
        let extra_bits = match symbol {
            16 => 2,
            17 => 3,
            _ => 0,
        };
        let bits = u64::from(STATIC_CODE_LENGTH_BITS[symbol]) | (u64::from(extra) << len);
        append_pending_bits(
            writer,
            &mut pending_bits,
            &mut pending_width,
            len + extra_bits,
            bits,
        );
    };

    let mut previous_value = 8_u8;
    let mut index = 0;
    while index < trimmed_len {
        let value = lengths[index];
        let run_end = lengths[index..trimmed_len]
            .iter()
            .position(|&len| len != value)
            .map_or(trimmed_len, |offset| index + offset);
        let mut repetitions = run_end - index;
        index = run_end;

        let (repeat_symbol, digit_bits) = if value == 0 {
            if repetitions == 11 {
                emit(0, 0);
                repetitions -= 1;
            }
            (17, 3)
        } else {
            if previous_value != value {
                emit(value, 0);
                repetitions -= 1;
            }
            if repetitions == 7 {
                emit(value, 0);
                repetitions -= 1;
            }
            previous_value = value;
            (16, 2)
        };
        if repetitions < 3 {
            for _ in 0..repetitions {
                emit(value, 0);
            }
            continue;
        }

        // Repeat codes carry the count in base 4 or 8, most significant
        // digit first.
        let mut digits = [0_u8; 8];
        let mut count = 0;
        repetitions -= 3;
        loop {
            digits[count] = (repetitions & ((1 << digit_bits) - 1)) as u8;
            count += 1;
            repetitions >>= digit_bits;
            if repetitions == 0 {
                break;
            }
            repetitions -= 1;
        }
        for &digit in digits[..count].iter().rev() {
            emit(repeat_symbol, digit);
        }
    }
    if pending_width != 0 {
        writer.write_bits_trusted_fits(pending_width, pending_bits);
    }
    Ok(())
}

fn write_complex_prefix_code_lengths_with_scratch(
    writer: &mut BitWriter,
    scratch: &mut PrefixCodeScratch,
) -> Result<(), CompressError> {
    encode_code_length_tree_into(&scratch.lengths, &mut scratch.tree)?;
    write_encoded_code_length_tree(writer, scratch)
}

fn write_complex_prefix_code_lengths_from_lengths_with_scratch(
    writer: &mut BitWriter,
    lengths: &[u8],
    scratch: &mut PrefixCodeScratch,
) -> Result<(), CompressError> {
    encode_code_length_tree_into(lengths, &mut scratch.tree)?;
    write_encoded_code_length_tree(writer, scratch)
}

fn write_encoded_code_length_tree(
    writer: &mut BitWriter,
    scratch: &mut PrefixCodeScratch,
) -> Result<(), CompressError> {
    let mut tree_frequencies = [0_usize; CODE_LENGTH_ALPHABET_SIZE];
    for &entry in &scratch.tree {
        tree_frequencies[usize::from(code_length_tree_symbol(entry))] += 1;
    }

    code_lengths_from_frequencies_with_scratch(
        CODE_LENGTH_ALPHABET_SIZE,
        &tree_frequencies,
        5,
        scratch,
    )?;
    write_code_length_code_lengths(writer, &scratch.lengths, &tree_frequencies)?;

    let single_code = single_non_zero_symbol(&tree_frequencies);
    let mut code_length_code_map = [MISSING_DENSE_SYMBOL_CODE; CODE_LENGTH_ALPHABET_SIZE];
    fill_dense_symbol_code_map_from_lengths(&scratch.lengths, &mut code_length_code_map);
    for &entry in &scratch.tree {
        let symbol = code_length_tree_symbol(entry);
        let extra_bits = code_length_tree_extra_bits(entry);
        let mut width = 0;
        let mut bits = 0;
        if single_code != Some(usize::from(symbol)) {
            let code = code_length_code_map[usize::from(symbol)];
            debug_assert!(code.len() != u8::MAX);
            width = code.len();
            bits = u64::from(code.bits());
        }
        match symbol {
            16 => {
                bits |= u64::from(extra_bits) << width;
                width += 2;
            }
            17 => {
                bits |= u64::from(extra_bits) << width;
                width += 3;
            }
            _ => {}
        }
        writer.write_bits_trusted_fits(width, bits);
    }
    Ok(())
}

fn write_q1_internal_command_prefix_codes(
    writer: &mut BitWriter,
    command_frequencies: &[usize; 128],
    scratch: &mut PrefixCodeScratch,
) -> Result<[DenseSymbolCode; 128], CompressError> {
    let mut internal_command_frequencies = [0_usize; 64];
    internal_command_frequencies.copy_from_slice(&command_frequencies[..64]);
    code_lengths_from_dense_frequencies_with_scratch(
        &internal_command_frequencies,
        MAX_CODE_BITS,
        scratch,
    );
    let mut internal_command_lengths = [0_u8; 64];
    internal_command_lengths.copy_from_slice(&scratch.lengths[..64]);

    let mut full_command_lengths = [0_u8; COMMAND_ALPHABET_SIZE];
    for (code, &len) in internal_command_lengths.iter().enumerate() {
        full_command_lengths[q1_internal_command_symbol(code)] = len;
    }

    let mut internal_map = q1_internal_command_code_map_from_lengths(&internal_command_lengths);
    write_complex_prefix_code_lengths_from_lengths_with_scratch(
        writer,
        &full_command_lengths,
        scratch,
    )?;

    let mut distance_frequencies = [0_usize; 64];
    distance_frequencies.copy_from_slice(&command_frequencies[64..]);
    let distance_map = write_dense_prefix_code_array_from_frequencies_with_scratch_max_bits(
        writer,
        &distance_frequencies,
        scratch,
        14,
    )?;

    internal_map[64..].copy_from_slice(&distance_map);

    Ok(internal_map)
}

fn q1_internal_command_code_map_from_lengths(
    internal_command_lengths: &[u8; 64],
) -> [DenseSymbolCode; 128] {
    let mut remapped_lengths = [0_u8; 64];
    remapped_lengths[..24].copy_from_slice(&internal_command_lengths[24..48]);
    remapped_lengths[24..32].copy_from_slice(&internal_command_lengths[..8]);
    remapped_lengths[32..40].copy_from_slice(&internal_command_lengths[48..56]);
    remapped_lengths[40..48].copy_from_slice(&internal_command_lengths[8..16]);
    remapped_lengths[48..56].copy_from_slice(&internal_command_lengths[56..64]);
    remapped_lengths[56..64].copy_from_slice(&internal_command_lengths[16..24]);

    let mut remapped_map = [MISSING_DENSE_SYMBOL_CODE; 64];
    fill_dense_symbol_code_map_from_lengths(&remapped_lengths, &mut remapped_map);

    let mut internal_map = [MISSING_DENSE_SYMBOL_CODE; 128];
    internal_map[..8].copy_from_slice(&remapped_map[24..32]);
    internal_map[8..16].copy_from_slice(&remapped_map[40..48]);
    internal_map[16..24].copy_from_slice(&remapped_map[56..64]);
    internal_map[24..48].copy_from_slice(&remapped_map[..24]);
    internal_map[48..56].copy_from_slice(&remapped_map[32..40]);
    internal_map[56..64].copy_from_slice(&remapped_map[48..56]);
    internal_map
}

fn q1_internal_command_symbol(code: usize) -> usize {
    match code {
        0..=7 => 128 + code * 8,
        8..=15 => 256 + (code - 8) * 8,
        16..=23 => 448 + (code - 16) * 8,
        24..=31 => code - 24,
        32..=39 => 64 + (code - 32),
        40..=47 => 128 + (code - 40),
        48..=55 => 192 + (code - 48),
        56..=63 => 384 + (code - 56),
        _ => unreachable!(),
    }
}

fn code_lengths_from_frequencies_with_scratch(
    alphabet_size: usize,
    frequencies: &[usize],
    max_bits: u8,
    scratch: &mut PrefixCodeScratch,
) -> Result<(), CompressError> {
    if frequencies.len() != alphabet_size {
        return Err(BurliError::Format("Brotli prefix alphabet size mismatch"));
    }

    scratch.used.clear();
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency != 0 {
            scratch.used.push((symbol as u16, frequency));
        }
    }

    scratch.lengths.clear();
    scratch.lengths.resize(alphabet_size, 0);
    if scratch.used.is_empty() {
        scratch.lengths[0] = 1;
        return Ok(());
    }
    if scratch.used.len() == 1 {
        scratch.lengths[usize::from(scratch.used[0].0)] = 1;
        return Ok(());
    }

    if huffman_code_lengths_with_scratch(frequencies, max_bits, scratch) {
        return Ok(());
    }

    scratch.lengths.clear();
    scratch.lengths.resize(alphabet_size, 0);
    raise_counts_until_huffman_fits(max_bits, scratch);
    Ok(())
}

fn encode_code_length_tree(lengths: &[u8]) -> Result<Vec<u16>, CompressError> {
    let mut tree = Vec::new();
    encode_code_length_tree_into(lengths, &mut tree)?;
    Ok(tree)
}

fn encode_code_length_tree_into(lengths: &[u8], tree: &mut Vec<u16>) -> Result<(), CompressError> {
    let trimmed_len = lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(0, |index| index + 1);
    if trimmed_len == 0 {
        return Err(BurliError::Format("empty Brotli Huffman code"));
    }

    let (use_rle_for_non_zero, use_rle_for_zero) = if trimmed_len > 50 {
        choose_code_length_rle(lengths, trimmed_len)
    } else {
        (false, false)
    };
    tree.clear();
    tree.reserve(trimmed_len);
    let mut previous_value = 8_u8;
    let mut index = 0;

    while index < trimmed_len {
        let value = lengths[index];
        if value > MAX_CODE_BITS {
            return Err(BurliError::Format("Brotli Huffman code length exceeds 15"));
        }
        let mut reps = 1;
        if (value == 0 && use_rle_for_zero) || (value != 0 && use_rle_for_non_zero) {
            while index + reps < trimmed_len && lengths[index + reps] == value {
                reps += 1;
            }
        }
        if value == 0 {
            push_zero_code_length_repetitions(reps, tree);
        } else {
            push_code_length_repetitions(previous_value, value, reps, tree);
            previous_value = value;
        }
        index += reps;
    }

    Ok(())
}

fn choose_code_length_rle(lengths: &[u8], len: usize) -> (bool, bool) {
    let mut total_reps_zero = 0_usize;
    let mut total_reps_non_zero = 0_usize;
    let mut count_reps_zero = 1_usize;
    let mut count_reps_non_zero = 1_usize;
    let mut index = 0;

    while index < len {
        let value = lengths[index];
        let mut reps = 1;
        while index + reps < len && lengths[index + reps] == value {
            reps += 1;
        }
        if reps >= 3 && value == 0 {
            total_reps_zero += reps;
            count_reps_zero += 1;
        }
        if reps >= 4 && value != 0 {
            total_reps_non_zero += reps;
            count_reps_non_zero += 1;
        }
        index += reps;
    }

    (
        total_reps_non_zero > count_reps_non_zero * 2,
        total_reps_zero > count_reps_zero * 2,
    )
}

fn push_code_length_repetitions(
    previous_value: u8,
    value: u8,
    mut repetitions: usize,
    tree: &mut Vec<u16>,
) {
    if previous_value != value {
        tree.push(pack_code_length_tree_entry(value, 0));
        repetitions -= 1;
    }
    if repetitions == 7 {
        tree.push(pack_code_length_tree_entry(value, 0));
        repetitions -= 1;
    }
    if repetitions < 3 {
        for _ in 0..repetitions {
            tree.push(pack_code_length_tree_entry(value, 0));
        }
        return;
    }

    let start = tree.len();
    repetitions -= 3;
    loop {
        tree.push(pack_code_length_tree_entry(16, (repetitions & 0x03) as u8));
        repetitions >>= 2;
        if repetitions == 0 {
            break;
        }
        repetitions -= 1;
    }
    tree[start..].reverse();
}

fn push_zero_code_length_repetitions(mut repetitions: usize, tree: &mut Vec<u16>) {
    if repetitions == 11 {
        tree.push(pack_code_length_tree_entry(0, 0));
        repetitions -= 1;
    }
    if repetitions < 3 {
        for _ in 0..repetitions {
            tree.push(pack_code_length_tree_entry(0, 0));
        }
        return;
    }

    let start = tree.len();
    repetitions -= 3;
    loop {
        tree.push(pack_code_length_tree_entry(17, (repetitions & 0x07) as u8));
        repetitions >>= 3;
        if repetitions == 0 {
            break;
        }
        repetitions -= 1;
    }
    tree[start..].reverse();
}

fn pack_code_length_tree_entry(symbol: u8, extra_bits: u8) -> u16 {
    u16::from(symbol) | (u16::from(extra_bits) << 8)
}

fn code_length_tree_symbol(entry: u16) -> u8 {
    (entry & 0xff) as u8
}

fn code_length_tree_extra_bits(entry: u16) -> u8 {
    (entry >> 8) as u8
}

fn write_code_length_code_lengths(
    writer: &mut BitWriter,
    code_length_lengths: &[u8],
    tree_frequencies: &[usize; CODE_LENGTH_ALPHABET_SIZE],
) -> Result<(), CompressError> {
    let num_codes = tree_frequencies
        .iter()
        .filter(|&&frequency| frequency != 0)
        .count();
    let mut codes_to_store = CODE_LENGTH_ORDER.len();
    if num_codes > 1 {
        while codes_to_store > 0
            && code_length_lengths[usize::from(CODE_LENGTH_ORDER[codes_to_store - 1])] == 0
        {
            codes_to_store -= 1;
        }
    }

    let mut skip = 0;
    if code_length_lengths[usize::from(CODE_LENGTH_ORDER[0])] == 0
        && code_length_lengths[usize::from(CODE_LENGTH_ORDER[1])] == 0
    {
        skip = 2;
        if code_length_lengths[usize::from(CODE_LENGTH_ORDER[2])] == 0 {
            skip = 3;
        }
    }

    writer.write_bits_trusted_fits(2, skip as u64);
    for &symbol in CODE_LENGTH_ORDER.iter().take(codes_to_store).skip(skip) {
        write_code_length_code_len(writer, code_length_lengths[usize::from(symbol)])?;
    }
    Ok(())
}

fn single_non_zero_symbol(frequencies: &[usize]) -> Option<usize> {
    let mut single = None;
    for (symbol, &frequency) in frequencies.iter().enumerate() {
        if frequency == 0 {
            continue;
        }
        if single.is_some() {
            return None;
        }
        single = Some(symbol);
    }
    single
}

fn ceil_log2(value: usize) -> Result<u8, CompressError> {
    if value == 0 {
        return Err(BurliError::Format("invalid Brotli prefix symbol count"));
    }
    if value == 1 {
        return Ok(0);
    }
    Ok((usize::BITS - (value - 1).leading_zeros()) as u8)
}

fn write_literal(
    writer: &mut BitWriter,
    codes: &[Option<SymbolCode>],
    literal: u8,
) -> Result<(), CompressError> {
    let code = symbol_code(codes, u16::from(literal))?;
    writer.write_bits_trusted(code.len, u64::from(code.bits));
    Ok(())
}

#[inline(always)]
fn append_pending_bits(
    writer: &mut BitWriter,
    pending_bits: &mut u64,
    pending_width: &mut u8,
    width: u8,
    bits: u64,
) {
    debug_assert!(width <= MAX_BITS_PER_OP);
    debug_assert!(width != 0 || bits == 0);
    debug_assert!(width == 0 || bits < (1_u64 << width));
    if *pending_width + width > MAX_BITS_PER_OP {
        writer.write_bits_trusted_nonzero_fits(*pending_width, *pending_bits);
        *pending_bits = 0;
        *pending_width = 0;
    }
    *pending_bits |= bits << *pending_width;
    *pending_width += width;
}

#[derive(Clone, Copy, Debug)]
struct InsertLengthCode {
    code: usize,
    extra_bits: u8,
    extra: u32,
}

fn insert_length_code(len: usize) -> Result<InsertLengthCode, CompressError> {
    let code = match len {
        0..=5 => len,
        6..=9 => 6 + (len - 6) / 2,
        10..=17 => 8 + (len - 10) / 4,
        18..=33 => 10 + (len - 18) / 8,
        34..=65 => 12 + (len - 34) / 16,
        66..=129 => 14 + (len - 66) / 32,
        130..=193 => 16,
        194..=321 => 17,
        322..=577 => 18,
        578..=1089 => 19,
        1090..=2113 => 20,
        2114..=6209 => 21,
        6210..=22593 => 22,
        22594..=MAX_META_BLOCK_SIZE => 23,
        _ => return Err(BurliError::Format("Brotli insert length exceeds range")),
    };
    let (base, extra_bits) = insert_length_prefix(code)?;
    Ok(InsertLengthCode {
        code,
        extra_bits,
        extra: (len - base) as u32,
    })
}

fn insert_length_prefix(code: usize) -> Result<(usize, u8), CompressError> {
    match code {
        0..=5 => Ok((code, 0)),
        6..=7 => Ok((6 + (code - 6) * 2, 1)),
        8..=9 => Ok((10 + (code - 8) * 4, 2)),
        10..=11 => Ok((18 + (code - 10) * 8, 3)),
        12..=13 => Ok((34 + (code - 12) * 16, 4)),
        14..=15 => Ok((66 + (code - 14) * 32, 5)),
        16 => Ok((130, 6)),
        17 => Ok((194, 7)),
        18 => Ok((322, 8)),
        19 => Ok((578, 9)),
        20 => Ok((1090, 10)),
        21 => Ok((2114, 12)),
        22 => Ok((6210, 14)),
        23 => Ok((22594, 24)),
        _ => Err(BurliError::Format("invalid Brotli insert length code")),
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct CopyLengthCode {
    code: usize,
    extra_bits: u8,
    extra: u32,
}

#[cfg(test)]
fn copy_length_code(len: usize) -> Result<CopyLengthCode, CompressError> {
    let code = match len {
        2..=9 => len - 2,
        10..=13 => 8 + (len - 10) / 2,
        14..=21 => 10 + (len - 14) / 4,
        22..=37 => 12 + (len - 22) / 8,
        38..=69 => 14 + (len - 38) / 16,
        70..=101 => 16,
        102..=133 => 17,
        134..=197 => 18,
        198..=325 => 19,
        326..=581 => 20,
        582..=1093 => 21,
        1094..=2117 => 22,
        2118..=MAX_META_BLOCK_SIZE => 23,
        _ => return Err(BurliError::Format("Brotli copy length exceeds range")),
    };
    let (base, extra_bits) = copy_length_prefix(code)?;
    Ok(CopyLengthCode {
        code,
        extra_bits,
        extra: (len - base) as u32,
    })
}

#[cfg(test)]
fn copy_length_prefix(code: usize) -> Result<(usize, u8), CompressError> {
    match code {
        0..=7 => Ok((code + 2, 0)),
        8..=9 => Ok((10 + (code - 8) * 2, 1)),
        10..=11 => Ok((14 + (code - 10) * 4, 2)),
        12..=13 => Ok((22 + (code - 12) * 8, 3)),
        14..=15 => Ok((38 + (code - 14) * 16, 4)),
        16 => Ok((70, 5)),
        17 => Ok((102, 5)),
        18 => Ok((134, 6)),
        19 => Ok((198, 7)),
        20 => Ok((326, 8)),
        21 => Ok((582, 9)),
        22 => Ok((1094, 10)),
        23 => Ok((2118, 24)),
        _ => Err(BurliError::Format("invalid Brotli copy length code")),
    }
}

fn command_symbol_for_insert(insert_code: usize) -> Result<u16, CompressError> {
    let symbol = match insert_code {
        0..=7 => insert_code * 8,
        8..=15 => 256 + (insert_code - 8) * 8,
        16..=23 => 448 + (insert_code - 16) * 8,
        _ => return Err(BurliError::Format("invalid Brotli insert length code")),
    };
    Ok(symbol as u16)
}

#[cfg(test)]
fn command_symbol_for_insert_copy(
    insert_code: usize,
    copy_code: usize,
    use_last_distance: bool,
) -> Result<u16, CompressError> {
    let insert_group = insert_code / 8;
    let copy_group = copy_code / 8;
    let insert_low = insert_code % 8;
    let copy_low = copy_code % 8;
    let cell = match (insert_group, copy_group) {
        (0, 0) => 2,
        (0, 1) => 3,
        (1, 0) => 4,
        (1, 1) => 5,
        (0, 2) => 6,
        (2, 0) => 7,
        (1, 2) => 8,
        (2, 1) => 9,
        (2, 2) => 10,
        _ => return Err(BurliError::Format("invalid Brotli command length code")),
    };
    let cell = if use_last_distance {
        match cell {
            2 => 0,
            3 => 1,
            _ => return Err(BurliError::Format("invalid Brotli last-distance command")),
        }
    } else {
        cell
    };
    Ok((cell * 64 + insert_low * 8 + copy_low) as u16)
}

#[cfg(test)]
fn static_command_code(symbol: u16) -> Result<DenseSymbolCode, CompressError> {
    let symbol = usize::from(symbol);
    if symbol < 448 {
        return Ok(DenseSymbolCode::new(9, reverse_bits_u16(symbol as u16, 9)));
    }
    if symbol < COMMAND_ALPHABET_SIZE {
        return Ok(DenseSymbolCode::new(
            11,
            reverse_bits_u16((1792 + symbol - 448) as u16, 11),
        ));
    }
    Err(BurliError::Format("Brotli command symbol exceeds alphabet"))
}

#[cfg(test)]
fn static_distance_code(symbol: u16) -> Result<DenseSymbolCode, CompressError> {
    if usize::from(symbol) >= 64 {
        return Err(BurliError::Format(
            "Brotli distance symbol exceeds alphabet",
        ));
    }
    Ok(DenseSymbolCode::new(6, reverse_bits_u16(symbol, 6)))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct DistanceCode {
    symbol: u16,
    extra_bits: u8,
    extra: u32,
}

#[cfg(test)]
fn distance_code(distance: usize) -> Result<DistanceCode, CompressError> {
    if distance == 0 {
        return Err(BurliError::Format("invalid Brotli zero distance"));
    }

    let d = distance + 3;
    let bits = (usize::BITS - d.leading_zeros() - 1) as usize;
    if bits == 0 || bits > 24 {
        return Err(BurliError::Format("Brotli distance exceeds range"));
    }
    let extra_bits = bits - 1;
    let parity = (d >> extra_bits) & 1;
    let base = (2 + parity) << extra_bits;
    Ok(DistanceCode {
        symbol: (16 + 2 * (extra_bits - 1) + parity) as u16,
        extra_bits: extra_bits as u8,
        extra: (d - base) as u32,
    })
}

#[cfg(kani)]
fn reverse_bits(value: u8, width: u8) -> u8 {
    let mut reversed = 0;
    for bit in 0..width {
        reversed <<= 1;
        reversed |= (value >> bit) & 1;
    }
    reversed
}

const fn reverse_bits_u16(value: u16, width: u8) -> u16 {
    if width == 0 {
        return 0;
    }
    value.reverse_bits() >> (16 - width)
}

fn write_simple_prefix_code_single(
    writer: &mut BitWriter,
    alphabet_size: usize,
    symbol: u16,
) -> Result<(), CompressError> {
    let alphabet_bits = alphabet_bits(alphabet_size);
    if usize::from(symbol) >= alphabet_size {
        return Err(BurliError::Format("Brotli prefix symbol exceeds alphabet"));
    }

    writer.write_bits(2, 1)?;
    writer.write_bits(2, 0)?;
    writer.write_bits(alphabet_bits, u64::from(symbol))
}

#[derive(Clone, Copy, Debug)]
struct SymbolCode {
    symbol: u16,
    len: u8,
    bits: u16,
}

/// A symbol's prefix code: its length from bit 16, and its bits below.
/// One `u32`, so a map of them fills with one `memset`. As a pair of
/// fields, each entry took two stores: the 704 of a command map took 15%
/// of the time of a 64-byte input.
#[derive(Clone, Copy, Debug)]
struct DenseSymbolCode(u32);

impl DenseSymbolCode {
    const fn new(len: u8, bits: u16) -> Self {
        Self((len as u32) << 16 | bits as u32)
    }

    /// Length of the code in bits, or `u8::MAX` for a missing symbol.
    const fn len(self) -> u8 {
        (self.0 >> 16) as u8
    }

    const fn bits(self) -> u16 {
        self.0 as u16
    }
}

/// All ones, so maps of it fill with a `memset`.
const MISSING_DENSE_SYMBOL_CODE: DenseSymbolCode = DenseSymbolCode(u32::MAX);

fn write_simple_prefix_code_symbols(
    writer: &mut BitWriter,
    alphabet_size: usize,
    symbols: &[u16],
) -> Result<Vec<SymbolCode>, CompressError> {
    let symbols = sorted_unique_symbols(symbols, alphabet_size)?;
    let alphabet_bits = alphabet_bits(alphabet_size);

    writer.write_bits(2, 1)?;
    writer.write_bits(2, (symbols.len() - 1) as u64)?;
    for &symbol in &symbols {
        writer.write_bits(alphabet_bits, u64::from(symbol))?;
    }
    if symbols.len() == 4 {
        writer.write_bits(1, 0)?;
    }

    Ok(simple_symbol_codes(&symbols))
}

fn write_simple_dense_prefix_code<const N: usize>(
    writer: &mut BitWriter,
    symbols: &[u16],
    map: &mut [DenseSymbolCode; N],
) -> Result<(), CompressError> {
    if symbols.is_empty() || symbols.len() > MAX_SIMPLE_PREFIX_SYMBOLS {
        return Err(BurliError::Format(
            "invalid Brotli simple prefix symbol count",
        ));
    }

    let alphabet_bits = alphabet_bits(N);
    writer.write_bits(2, 1)?;
    writer.write_bits(2, (symbols.len() - 1) as u64)?;
    for &symbol in symbols {
        if usize::from(symbol) >= N {
            return Err(BurliError::Format("Brotli prefix symbol exceeds alphabet"));
        }
        writer.write_bits(alphabet_bits, u64::from(symbol))?;
    }
    if symbols.len() == 4 {
        writer.write_bits(1, 0)?;
    }

    fill_dense_simple_symbol_code_map(symbols, map);
    Ok(())
}

fn fill_dense_simple_symbol_code_map<const N: usize>(
    symbols: &[u16],
    map: &mut [DenseSymbolCode; N],
) {
    match symbols.len() {
        1 => {
            map[usize::from(symbols[0])] = DenseSymbolCode::new(0, 0);
        }
        2 => {
            map[usize::from(symbols[0])] = DenseSymbolCode::new(1, 0);
            map[usize::from(symbols[1])] = DenseSymbolCode::new(1, 1);
        }
        3 => {
            map[usize::from(symbols[0])] = DenseSymbolCode::new(1, 0);
            map[usize::from(symbols[1])] = DenseSymbolCode::new(2, 1);
            map[usize::from(symbols[2])] = DenseSymbolCode::new(2, 3);
        }
        4 => {
            map[usize::from(symbols[0])] = DenseSymbolCode::new(2, 0);
            map[usize::from(symbols[1])] = DenseSymbolCode::new(2, 2);
            map[usize::from(symbols[2])] = DenseSymbolCode::new(2, 1);
            map[usize::from(symbols[3])] = DenseSymbolCode::new(2, 3);
        }
        _ => unreachable!(),
    }
}

fn sorted_unique_symbols(symbols: &[u16], alphabet_size: usize) -> Result<Vec<u16>, CompressError> {
    if symbols.is_empty() || symbols.len() > MAX_SIMPLE_PREFIX_SYMBOLS {
        return Err(BurliError::Format(
            "invalid Brotli simple prefix symbol count",
        ));
    }

    let mut unique = Vec::new();
    for &symbol in symbols {
        if usize::from(symbol) >= alphabet_size {
            return Err(BurliError::Format("Brotli prefix symbol exceeds alphabet"));
        }
        push_unique(&mut unique, symbol);
    }
    unique.sort_unstable();
    Ok(unique)
}

fn simple_symbol_codes(symbols: &[u16]) -> Vec<SymbolCode> {
    let lengths = match symbols.len() {
        1 => vec![0],
        2 => vec![1, 1],
        3 => vec![1, 2, 2],
        4 => vec![2, 2, 2, 2],
        _ => unreachable!(),
    };
    symbol_codes_from_lengths_and_symbols(&lengths, symbols)
}

fn symbol_codes_from_lengths(lengths: &[u8]) -> Vec<SymbolCode> {
    let symbols = lengths
        .iter()
        .enumerate()
        .filter_map(|(symbol, &len)| (len != 0).then_some(symbol as u16))
        .collect::<Vec<_>>();
    let lengths = symbols
        .iter()
        .map(|&symbol| lengths[usize::from(symbol)])
        .collect::<Vec<_>>();
    symbol_codes_from_lengths_and_symbols(&lengths, &symbols)
}

fn symbol_codes_from_lengths_and_symbols(lengths: &[u8], symbols: &[u16]) -> Vec<SymbolCode> {
    let mut counts = [0_u16; 16];
    for &len in lengths {
        if len != 0 {
            counts[usize::from(len)] += 1;
        }
    }

    let mut next_code = [0_u16; 16];
    let mut code = 0_u16;
    for bits in 1..=15 {
        code = (code + counts[bits - 1]) << 1;
        next_code[bits] = code;
    }

    let mut codes = Vec::with_capacity(symbols.len());
    for (&symbol, &len) in symbols.iter().zip(lengths) {
        let code = if len == 0 {
            0
        } else {
            let code = next_code[usize::from(len)];
            next_code[usize::from(len)] += 1;
            code
        };
        codes.push(SymbolCode {
            symbol,
            len,
            bits: reverse_bits_u16(code, len),
        });
    }
    codes
}

fn symbol_code_map(codes: &[SymbolCode], alphabet_size: usize) -> Vec<Option<SymbolCode>> {
    let mut map = vec![None; alphabet_size];
    for &code in codes {
        if usize::from(code.symbol) < alphabet_size {
            map[usize::from(code.symbol)] = Some(code);
        }
    }
    map
}

fn symbol_code(codes: &[Option<SymbolCode>], symbol: u16) -> Result<SymbolCode, CompressError> {
    codes
        .get(usize::from(symbol))
        .copied()
        .flatten()
        .ok_or(BurliError::Format("missing Brotli prefix symbol"))
}

/// Fills `map` with the canonical codes for `lengths`. Symbols with length
/// zero get `MISSING_DENSE_SYMBOL_CODE`. The loops have no data-dependent
/// branches, since unused symbols mix unpredictably with used ones.
fn fill_dense_symbol_code_map_from_lengths<const N: usize>(
    lengths: &[u8],
    map: &mut [DenseSymbolCode; N],
) {
    debug_assert_eq!(lengths.len(), N);
    let mut counts = [0_u16; 16];
    for &len in lengths {
        debug_assert!(len <= MAX_CODE_BITS);
        counts[usize::from(len & 15)] += 1;
    }
    counts[0] = 0;

    let mut next_code = [0_u16; 16];
    let mut code = 0_u16;
    for bits in 1..=15 {
        code = (code + counts[bits - 1]) << 1;
        next_code[bits] = code;
    }

    for (entry, &len) in map.iter_mut().zip(lengths) {
        // Unused symbols skip the counter update. Sending them through one
        // counter chained every update to the one before it.
        if len == 0 {
            *entry = MISSING_DENSE_SYMBOL_CODE;
            continue;
        }
        let slot = &mut next_code[usize::from(len & 15)];
        let code = *slot;
        *slot = code.wrapping_add(1);
        let bits = u32::from(code)
            .reverse_bits()
            .wrapping_shr(32 - u32::from(len)) as u16;
        *entry = DenseSymbolCode::new(len, bits);
    }
}

fn alphabet_bits(alphabet_size: usize) -> u8 {
    let value = alphabet_size.saturating_sub(1);
    (usize::BITS - value.leading_zeros()) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folded stream position compares alike with every threshold the
    /// meta-block writers use, and picks the same q0 blocks to store, at
    /// any position of the input after it.
    #[cfg(feature = "std")]
    #[test]
    fn folded_stream_positions_encode_alike() {
        let max_distance = (1 << burli_core::format::MAX_WINDOW_BITS) - 16;
        let thresholds = [
            max_distance,
            tune::Q2_USE_DICTIONARY_MAX_INPUT,
            tune::Q4_LARGE_INPUT_MIN,
            tune::Q5_LARGE_INPUT_MIN,
        ];
        for base in [
            0,
            FOLD_FROM - 1,
            FOLD_FROM,
            FOLD_FROM + FOLD_PERIOD - 1,
            FOLD_FROM + FOLD_PERIOD,
            3 * FOLD_FROM + 12_345,
            usize::MAX / 2,
            usize::MAX - (64 << 20),
        ] {
            let folded = fold_base(base);
            assert!(folded < FOLD_FROM + FOLD_PERIOD, "base {base}");
            for offset in [0, 1, (1 << 18) - 1, 1 << 18, 3 << 20, 40 << 20] {
                let (pos, folded_pos) = (base + offset, folded + offset);
                assert_eq!(
                    sparse::q0_store_block(pos, false),
                    sparse::q0_store_block(folded_pos, false),
                    "base {base}, offset {offset}"
                );
                for t in thresholds {
                    assert_eq!(pos > t, folded_pos > t, "base {base}, offset {offset}");
                    assert_eq!(pos >= t, folded_pos >= t, "base {base}, offset {offset}");
                    assert_eq!(
                        pos.min(t),
                        folded_pos.min(t),
                        "base {base}, offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn q1_emits_compressed_stream() {
        let input =
            b"abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789".repeat(64);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(1).unwrap()).unwrap();

        assert_ne!(
            encoded,
            crate::metablock::compress_uncompressed_with_options(
                &input,
                &Options::default().with_quality(0).unwrap()
            )
            .unwrap()
        );
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q0_emits_compressed_stream_for_repeated_payload() {
        let input = b"function demo(){return demo_value;} ".repeat(256);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(0).unwrap()).unwrap();
        let uncompressed = crate::metablock::compress_uncompressed_with_options(
            &input,
            &Options::default().with_quality(0).unwrap(),
        )
        .unwrap();

        assert!(encoded.len() < uncompressed.len());
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    /// Text with repeats, then bytes with few, so both codes and stored
    /// pieces show up.
    fn one_pass_input(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut input = Vec::with_capacity(len);
        while input.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            if input.len() < len / 2 {
                let word = (state % 97) as usize;
                let item = format!("<item id=\"{word}\">burli {}</item>\n", word * 7);
                input.extend_from_slice(item.as_bytes());
            } else {
                input.push(state as u8);
            }
        }
        input.truncate(len);
        input
    }

    #[test]
    fn q0_one_pass_matches_workspace_path() {
        let options = Options::default().with_quality(0).unwrap();
        let data = one_pass_input(70_000);
        for len in [
            5, 100, 257, 300, 1000, 2048, 4096, 4097, 8192, 16384, 16385, 40_000, 65_536, 65_537,
        ] {
            let input = &data[..len];
            let fast = compress_with_options(input, &options).unwrap();
            let slow = compress_with_options_workspace(input, &options, &mut Workspace::default())
                .unwrap();
            assert_eq!(fast, slow, "len {len}");
            assert_eq!(burli_decode::decompress(&fast).unwrap(), input, "len {len}");
        }
    }

    #[test]
    fn q0_one_pass_splits_inputs_longer_than_the_window() {
        let data = one_pass_input(65_536);
        for window_bits in [10, 12, 16] {
            let options = Options::default()
                .with_quality(0)
                .unwrap()
                .with_window_bits(window_bits)
                .unwrap();
            for len in [1000, 1008, 1009, 5000, 65_536] {
                let input = &data[..len];
                let encoded = compress_with_options(input, &options).unwrap();
                assert_eq!(
                    burli_decode::decompress(&encoded).unwrap(),
                    input,
                    "window {window_bits} len {len}"
                );
            }
        }
    }

    #[test]
    fn q0_long_inputs_round_trip() {
        let mut state = 0x9e37_79b9_u32;
        let mut random = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        // Text over several meta-blocks, random bytes that are stored,
        // then text again, which takes fresh codes.
        let text = one_pass_input(65_536);
        let mut input = Vec::new();
        for _ in 0..6 {
            input.extend_from_slice(&text);
        }
        input.extend((0..600_000).map(|_| random()));
        input.extend_from_slice(&text[..40_000]);
        // Copies of many lengths from up to 2^18 back, after literals.
        let far = input.len() - (1 << 18);
        for len in [5, 9, 70, 300, 2_200, 30_000, 70_000] {
            input.extend((0..len.min(3_000)).map(|_| random()));
            let copy = input[far..far + len].to_vec();
            input.extend_from_slice(&copy);
        }
        // 18 window bits are too few for the long reach.
        for window_bits in [18, 19, 22] {
            let options = Options::default()
                .with_quality(0)
                .unwrap()
                .with_window_bits(window_bits)
                .unwrap();
            let encoded = compress_with_options(&input, &options).unwrap();
            assert_eq!(
                burli_decode::decompress(&encoded).unwrap(),
                input,
                "window {window_bits}"
            );
            assert!(encoded.len() < input.len(), "window {window_bits}");
        }
    }

    #[test]
    fn low_compressibility_blocks_code_literals_by_context() {
        // Random 12-bit samples in 16 bits: the byte before says whether a
        // high byte follows. The first byte puts low bytes before meta-block
        // boundaries, which take another code than a zero byte.
        let mut state = 0x1234_5678_u32;
        let mut input = vec![0x55];
        for _ in 0..1 << 20 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let sample = 256 + (state >> 16) % 3840;
            input.extend_from_slice(&(sample as u16).to_le_bytes());
        }
        assert!(sparse::is_low_compressibility_block(&input));
        // Several meta-blocks per chunk, and with 16 window bits several
        // chunks, so literal contexts start from earlier meta-blocks.
        for window_bits in [22, 16] {
            for quality in 1..=5 {
                let options = Options::default()
                    .with_quality(quality)
                    .unwrap()
                    .with_window_bits(window_bits)
                    .unwrap();
                let encoded = compress_with_options(&input, &options).unwrap();
                assert_eq!(
                    burli_decode::decompress(&encoded).unwrap(),
                    input,
                    "window {window_bits} q{quality}"
                );
                // Order-0 codes take about 6.9 bits per byte, codes by
                // context about 6.
                assert!(
                    encoded.len() < input.len() * 13 / 16,
                    "window {window_bits} q{quality}"
                );
            }
        }

        // Uniform bytes get sampled codes at q1, which take more bytes than
        // storing, so their meta-block is stored. A first one of samples,
        // which codes well, keeps the whole input from being stored.
        let samples = &input[..1 << 20];
        let uniform: Vec<u8> = (0..1 << 20)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        let options = Options::default().with_quality(1).unwrap();
        let samples_len = compress_with_options(samples, &options).unwrap().len();
        let mixed = [samples, &uniform].concat();
        assert!(sparse::is_low_compressibility_block(&mixed));
        let encoded = compress_with_options(&mixed, &options).unwrap();
        assert!(encoded.len() <= samples_len + uniform.len() + 8);
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), mixed);
    }

    #[test]
    fn var_len_u8_reads_back() {
        for value in 0..=255 {
            let mut writer = BitWriter::new();
            write_var_len_u8(&mut writer, value).unwrap();
            let bytes = writer.into_bytes();
            let mut reader = burli_core::bits::BitReader::new(&bytes);
            let read = if reader.read_bit().unwrap() {
                let width = reader.read_bits(3).unwrap() as u8;
                (1 << width) + reader.read_bits(width).unwrap() as usize
            } else {
                0
            };
            assert_eq!(read, value);
        }
        assert!(write_var_len_u8(&mut BitWriter::new(), 256).is_err());
    }

    #[test]
    fn copies_stay_in_short_windows() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        };
        for window_bits in [10, 11] {
            let window = (1 << window_bits) - 16;
            // Random bytes that repeat `gap` bytes later.
            for gap in [window - 1, window, window + 4, window + 15] {
                let mut input: Vec<u8> = (0..gap + 200).map(|_| random()).collect();
                for i in gap..input.len() {
                    input[i] = input[i - gap];
                }
                for block_bits in [None, Some(16)] {
                    for quality in 0..=5 {
                        let options = Options::default()
                            .with_quality(quality)
                            .unwrap()
                            .with_window_bits(window_bits)
                            .unwrap()
                            .with_block_bits(block_bits)
                            .unwrap();
                        let encoded = compress_with_options(&input, &options).unwrap();
                        assert_eq!(
                            burli_decode::decompress(&encoded).unwrap(),
                            input,
                            "window {window_bits} gap {gap} block {block_bits:?} q{quality}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn q0_uses_uncompressed_for_tiny_payloads() {
        let input = b"<html><body>hello burli</body></html>".repeat(4);
        let options = Options::default().with_quality(0).unwrap();
        let encoded = compress_with_options(&input, &options).unwrap();
        let uncompressed =
            crate::metablock::compress_uncompressed_with_options(&input, &options).unwrap();

        assert_eq!(encoded, uncompressed);
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn routes_by_sparse_outcome() {
        let sparse_binary = sparse_binary_fixture(64 * 1024);
        let zero_heavy_sparse = {
            let mut input = sparse_binary_fixture(64 * 1024);
            for byte in input.iter_mut().step_by(8) {
                *byte = 0;
            }
            input
        };
        let repeated_binary = vec![42_u8; 64 * 1024];
        let printable_sparse = printable_sparse_fixture(64 * 1024);
        assert!(sparse::should_accelerate(&sparse_binary));
        assert!(!sparse::should_accelerate(&zero_heavy_sparse));
        assert!(!sparse::should_accelerate(&repeated_binary));
        assert!(!sparse::should_accelerate(&printable_sparse));
        let sao_like = {
            let mut input = sparse_binary_fixture(64 * 1024);
            for offset in (0..input.len().saturating_sub(72)).step_by(4096) {
                let copy: [u8; 8] = input[offset..offset + 8].try_into().unwrap();
                input[offset + 64..offset + 72].copy_from_slice(&copy);
            }
            input
        };
        assert_eq!(sparse::q1_skip(&sparse_binary), sparse::Q1Skip::Store);
        assert_eq!(sparse::q1_skip(&sao_like), sparse::Q1Skip::Moderate);
        assert_eq!(sparse::q1_skip(&printable_sparse), sparse::Q1Skip::None);
        assert!(sparse::should_accelerate(&sao_like));
        assert!(!sparse::should_accelerate(&printable_sparse));
        for block in 0..16 {
            assert_eq!(
                sparse::q0_store_block(block << 18, false),
                !matches!(block, 0 | 5 | 10)
            );
        }
        assert!(sparse::q0_store_block(8 << 18, true));
        assert!(!sparse::q1_store_block(0, false));
        assert!(!sparse::q1_store_block(1 << 18, false));
        assert!(!sparse::q1_store_block(6 << 18, false));
        assert!(!sparse::q1_store_block(8 << 18, false));
        assert!(!sparse::q1_store_block(9 << 18, false));
        assert!(!sparse::q1_store_block(8 << 18, true));
    }

    #[test]
    fn q0_compresses_long_repetitive_payload() {
        let input = br#"{"name":"burli","kind":"brotli","safe":true}"#.repeat(4096);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(0).unwrap()).unwrap();

        assert!(encoded.len() * 20 < input.len());
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q0_round_trips_non_power_input_lengths() {
        for len in [
            257_usize, 383, 384, 385, 511, 512, 513, 639, 640, 641, 717, 1023, 1024, 1025,
        ] {
            let mut input = Vec::with_capacity(len);
            while input.len() < len {
                input.extend_from_slice(
                    b"<section data-kind=\"bench\">alpha beta gamma</section>\n",
                );
                input.extend_from_slice(b"const render = value => value + 17;\n");
            }
            input.truncate(len);

            let encoded =
                compress_with_options(&input, &Options::default().with_quality(0).unwrap())
                    .unwrap();

            assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
        }
    }

    #[test]
    fn q1_round_trips_mixed_literals() {
        let input = b"function demo(){return 42;}";
        let encoded =
            compress_with_options(input, &Options::default().with_quality(1).unwrap()).unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q1_round_trips_non_power_input_lengths() {
        for len in [
            1_usize, 15, 16, 17, 223, 224, 255, 256, 257, 383, 384, 385, 511, 512, 513, 717, 1023,
            1024, 1025, 4095, 4096, 4097,
        ] {
            let mut input = Vec::with_capacity(len);
            while input.len() < len {
                input.extend_from_slice(b"<div class=\"item\">alpha beta gamma</div>\n");
                input.extend_from_slice(b"function render(value){return value + 17;}\n");
            }
            input.truncate(len);

            let encoded =
                compress_with_options(&input, &Options::default().with_quality(1).unwrap())
                    .unwrap();

            assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
        }
    }

    #[test]
    fn q5_round_trips_long_literal_run() {
        let input = vec![b'a'; 3000];
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(5).unwrap()).unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q5_round_trips_literal_run_above_64k() {
        let input = vec![b'x'; 70_000];
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(5).unwrap()).unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q5_compresses_repeated_payload() {
        let input = b"0123456789abcdef".repeat(128);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(5).unwrap()).unwrap();

        assert!(encoded.len() < input.len());
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q1_compresses_long_repeated_payload() {
        let input =
            b"abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789".repeat(64);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(1).unwrap()).unwrap();

        assert!(encoded.len() < input.len());
        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q1_sparse_binary_round_trips() {
        let mut input = sparse_binary_fixture(320 * 1024 + 17);
        for offset in (0..input.len().saturating_sub(72)).step_by(4096) {
            let copy: [u8; 8] = input[offset..offset + 8].try_into().unwrap();
            input[offset + 64..offset + 72].copy_from_slice(&copy);
        }
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(1).unwrap()).unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q1_collects_four_byte_matches_for_small_tables() {
        let input = b"abcd----abcd----abcd----abcd----abcd----abcd----abcd----abcd----";
        let mut workspace = q1::Workspace::default();
        let mut batch = q1::Batch::default();
        q1::collect_short(input, (1 << 22) - 16, &mut workspace, &mut batch);

        assert!(batch.has_copy());
    }

    #[test]
    fn q0_stores_small_low_compressibility_input() {
        let options = Options::default().with_quality(0).unwrap();
        for len in [257, 512, 4096, 64 * 1024 - 1] {
            let input = sparse_binary_fixture(len);
            assert!(sparse::small_store(&input), "{len}");
            let encoded = compress_with_options(&input, &options).unwrap();
            let stored =
                crate::metablock::compress_uncompressed_with_options(&input, &options).unwrap();
            assert_eq!(encoded, stored, "{len}");
            assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
        }

        let zero_heavy = {
            let mut input = sparse_binary_fixture(4096);
            for byte in input.iter_mut().step_by(8) {
                *byte = 0;
            }
            input
        };
        let mut text_then_binary = printable_sparse_fixture(512);
        text_then_binary.extend(sparse_binary_fixture(512));
        assert!(!sparse::small_store(&printable_sparse_fixture(4096)));
        assert!(!sparse::small_store(&zero_heavy));
        assert!(!sparse::small_store(&vec![42_u8; 4096]));
        assert!(!sparse::small_store(&text_then_binary));
        assert!(!sparse::small_store(&sparse_binary_fixture(7)));
    }

    #[test]
    fn low_compressibility_blocks_skip_matching_above_q0() {
        let mut mixed = sparse_binary_fixture(64 * 1024);
        mixed.extend(printable_sparse_fixture(1024 * 1024));
        assert!(sparse::is_low_compressibility_block(
            &sparse_binary_fixture(1024 * 1024)
        ));
        assert!(!sparse::is_low_compressibility_block(&mixed));

        let skewed = {
            let mut input = sparse_binary_fixture(600 * 1024);
            for byte in input.iter_mut().step_by(3) {
                *byte = 0x80 | (*byte & 0x0f);
            }
            input
        };
        assert!(sparse::is_low_compressibility_block(&skewed));
        for quality in 1..=5 {
            let options = Options::default().with_quality(quality).unwrap();
            let literal_min = tune::LOW_COMPRESS_LITERAL_MIN_INPUT[usize::from(quality)];
            let small = sparse_binary_fixture(literal_min - 1);
            let encoded = compress_with_options(&small, &options).unwrap();
            let stored =
                crate::metablock::compress_uncompressed_with_options(&small, &options).unwrap();
            assert_eq!(encoded, stored, "q{quality}");

            let encoded = compress_with_options(&skewed, &options).unwrap();
            assert!(encoded.len() < skewed.len(), "q{quality}");
            assert_eq!(burli_decode::decompress(&encoded).unwrap(), skewed);
        }
    }

    #[test]
    fn q0_sparse_binary_round_trips() {
        let input = sparse_binary_fixture(128 * 1024 + 17);
        let encoded =
            compress_with_options(&input, &Options::default().with_quality(0).unwrap()).unwrap();

        assert_eq!(burli_decode::decompress(&encoded).unwrap(), input);
    }

    #[test]
    fn q0_store_stats_report_sparse_skip_work() {
        let options = Options::default().with_quality(0).unwrap();
        let input = sparse_binary_fixture(128 * 1024 + 17);
        let stats = q0_store_stats(&input, &options).unwrap();

        assert_eq!(stats.blocks, 1);
        assert_eq!(stats.sampled_blocks, 1);
        assert_eq!(stats.stored_blocks, 1);
        assert_eq!(stats.stored_bytes, input.len());
        assert_eq!(stats.sampled_positions, 1024);
        assert!(stats.skipped_probe_positions > input.len() * 9 / 10);

        let printable = printable_sparse_fixture(128 * 1024 + 17);
        let stats = q0_store_stats(&printable, &options).unwrap();

        assert_eq!(stats.stored_blocks, 0);
        assert_eq!(stats.stored_bytes, 0);
    }

    fn sparse_binary_fixture(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9abc_def0_u64;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 7;
            state ^= state >> 9;
            state ^= state << 8;
            out.push((state as u8).wrapping_add(1));
        }
        out
    }

    fn printable_sparse_fixture(len: usize) -> Vec<u8> {
        let mut state = 0x0fed_cba9_8765_4321_u64;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 7;
            state ^= state >> 9;
            state ^= state << 8;
            out.push(32 + (state as u8 % 95));
        }
        out
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(9)]
    fn reverse_bits_width_8_is_involution() {
        let value = kani::any::<u8>();

        assert_eq!(reverse_bits(reverse_bits(value, 8), 8), value);
    }

    #[kani::proof]
    #[kani::unwind(25)]
    fn insert_length_code_covers_meta_block_range() {
        let raw_len = kani::any::<u32>();
        kani::assume(raw_len > 0);
        kani::assume(raw_len <= MAX_META_BLOCK_SIZE as u32);

        let len = raw_len as usize;
        let insert = insert_length_code(len).unwrap();
        let (base, extra_bits) = insert_length_prefix(insert.code).unwrap();
        let command_symbol = command_symbol_for_insert(insert.code).unwrap();

        assert_eq!(base + insert.extra as usize, len);
        assert!(u64::from(insert.extra) < (1_u64 << extra_bits));
        assert!(usize::from(command_symbol) < 704);
        assert_eq!(decode_insert_code(command_symbol), insert.code);
    }

    fn decode_insert_code(symbol: u16) -> usize {
        let code = usize::from(symbol);
        let high = (code >> 3) & 0b111;
        match code >> 6 {
            0 => high,
            4 => 8 + high,
            7 => 16 + high,
            _ => usize::MAX,
        }
    }
}
