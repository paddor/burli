use alloc::vec::Vec;

use burli_core::dictionary::{
    kBrotliDictionary, kBrotliDictionaryOffsetsByLength, kBrotliDictionarySizeBitsByLength,
    kBrotliMaxDictionaryWordLength, kBrotliMinDictionaryWordLength,
};

use super::{
    INITIAL_LAST_DISTANCE, MIN_MATCH_BYTES, Token, compute_distance_code, has_distance_code,
    match_len, read_u32_le, read_u64_le, reset_table, score_distance, score_last_distance,
    simple_dictionary_match_len, static_dictionary_hash::kStaticDictionaryHash,
    token_supports_last_distance, tokens::Sink, tune,
};

const HASH_TYPE_LEN: usize = 8;
const STORE_LOOKAHEAD: usize = 8;
const HASH_MUL: u64 = 0x1e35_a7bd_1e35_a7bd;
use super::MIN_SCORE;

const LAZY_SCORE_DIFF: usize = 175;
const SPARSE_SEARCH_WINDOW: usize = 64;
const BUCKET_SWEEP: usize = 2;
const BUCKET_SWEEP_MASK: usize = (BUCKET_SWEEP - 1) << 3;
const LONG_MATCH_STORE_THRESHOLD: usize = 64;
const CUTOFF_TRANSFORMS_COUNT: usize = 10;
const CUTOFF_TRANSFORMS: u64 = 0x071b_520a_da2d_3200;

#[derive(Clone, Copy, Debug)]
struct Match {
    len: usize,
    len_code: usize,
    distance: usize,
    score: usize,
}

#[derive(Clone, Copy, Debug)]
struct SearchParams {
    input_base: usize,
    max_backward_distance: usize,
    last_distance: usize,
    best_len_in: usize,
    min_score: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Workspace {
    dist_cache: [usize; 4],
    /// The hash table, kept so a reused encoder neither allocates nor faults
    /// in fresh pages per call.
    table: Vec<u32>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            dist_cache: [INITIAL_LAST_DISTANCE, 11, 15, 16],
            table: Vec::new(),
        }
    }
}

impl Workspace {
    pub(super) fn heap_size(&self) -> usize {
        super::vec_bytes(&self.table)
    }
}

impl Workspace {
    pub(super) const fn set_dist_cache(&mut self, dist_cache: [usize; 4]) {
        self.dist_cache = dist_cache;
    }
}

pub(super) fn collect(
    input: &[u8],
    input_base: usize,
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input.len() <= tune::Q4_TINY_INPUT_MAX {
        collect_with_params::<12, 5, true>(
            input,
            0,
            true,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    } else if input.len() <= tune::Q4_SMALL_TABLE_MAX_INPUT {
        collect_with_params::<{ tune::Q4_SMALL_TABLE_BITS }, 5, true>(
            input,
            0,
            true,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    } else if input.len() <= tune::Q4_SMALL_MEDIUM_INPUT_MAX {
        collect_with_params::<16, 5, true>(
            input,
            0,
            true,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    } else if input.len() >= tune::Q4_LARGE_INPUT_MIN {
        collect_with_params::<20, 7, true>(
            input,
            0,
            true,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    } else {
        collect_with_params::<17, 5, false>(
            input,
            0,
            true,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    }
}

/// Collects `input[start..]` as [`collect`] does for inputs of a few
/// hundred KiB, and as for large inputs once the stream before the block
/// holds [`tune::Q4_LARGE_INPUT_MIN`] bytes. Copies may reach back into
/// `input[..start]`, which starts `input_base` bytes into the stream.
/// The table carries the positions of the calls before, unless `reset`
/// or its size changes, so the stream encoder calls this for each block
/// of its window.
#[cfg(feature = "std")]
pub(super) fn collect_history(
    input: &[u8],
    start: usize,
    reset: bool,
    input_base: usize,
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input_base + start >= tune::Q4_LARGE_INPUT_MIN {
        collect_with_params::<20, 7, true>(
            input,
            start,
            reset,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    } else {
        collect_with_params::<17, 5, false>(
            input,
            start,
            reset,
            input_base,
            max_backward_distance,
            workspace,
            sink,
        );
    }
}

#[cfg(feature = "std")]
impl Workspace {
    /// Moves the positions in the table `shift` bytes toward the start,
    /// as the stream encoder drops that many bytes of its window. Entries
    /// of dropped positions go empty.
    pub(super) fn rebase(&mut self, shift: u32) {
        // Entries hold the position plus 1, and 0 when empty.
        for entry in &mut self.table {
            *entry = entry.saturating_sub(shift);
        }
    }
}

fn collect_with_params<
    const TABLE_BITS: usize,
    const HASH_LEN: usize,
    const SKIP_DICT_AFTER_MATCH: bool,
>(
    input: &[u8],
    start: usize,
    reset: bool,
    input_base: usize,
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input.len() - start < HASH_TYPE_LEN {
        if reset {
            // The table goes unused, but must not carry stale positions into
            // the next call: a size mismatch resets it there.
            workspace.table.clear();
        }
        sink.push_tail(start, input.len());
        return;
    }

    let table = if reset || workspace.table.len() != 1 << TABLE_BITS {
        reset_table(&mut workspace.table, 1 << TABLE_BITS, 0)
    } else {
        workspace.table.as_mut_slice()
    };
    let mut pos = start;
    let mut insert_start = start;
    let mut dist_cache = workspace.dist_cache;
    let pos_end = input.len();
    let store_end = input.len().saturating_sub(STORE_LOOKAHEAD - 1);
    let mut apply_sparse_search = start + SPARSE_SEARCH_WINDOW;

    while pos + HASH_TYPE_LEN < pos_end {
        let max_len = pos_end - pos;
        let Some(mut found) = find_match::<TABLE_BITS, HASH_LEN, SKIP_DICT_AFTER_MATCH>(
            input,
            table,
            pos,
            max_len,
            SearchParams {
                input_base,
                max_backward_distance,
                last_distance: dist_cache[0],
                best_len_in: 0,
                min_score: MIN_SCORE,
            },
        ) else {
            pos += 1;
            if pos > apply_sparse_search {
                pos = skip_sparse::<TABLE_BITS, HASH_LEN>(
                    input,
                    table,
                    pos,
                    pos_end,
                    apply_sparse_search,
                );
            }
            continue;
        };

        let mut delayed = 0;
        while delayed < 4 && pos + 1 + HASH_TYPE_LEN < pos_end {
            let lazy_pos = pos + 1;
            let lazy_max_len = pos_end - lazy_pos;
            let best_len_in = found.len.saturating_sub(1).min(lazy_max_len);
            if let Some(next) = find_match::<TABLE_BITS, HASH_LEN, SKIP_DICT_AFTER_MATCH>(
                input,
                table,
                lazy_pos,
                lazy_max_len,
                SearchParams {
                    input_base,
                    max_backward_distance,
                    last_distance: dist_cache[0],
                    best_len_in,
                    min_score: MIN_SCORE,
                },
            ) && next.score >= found.score + LAZY_SCORE_DIFF
            {
                pos += 1;
                found = next;
                delayed += 1;
                continue;
            }
            break;
        }

        apply_sparse_search = pos + 2 * found.len + SPARSE_SEARCH_WINDOW;
        let max_backward_at_pos = input_base.saturating_add(pos).min(max_backward_distance);
        let distance_code = compute_distance_code(found.distance, max_backward_at_pos, dist_cache);
        let mut token = Token {
            insert_start,
            insert_len: pos - insert_start,
            copy_len: found.len,
            copy_len_code: found.len_code,
            distance: found.distance,
            distance_code: (distance_code < 16).then_some(distance_code as u16),
            use_last_distance: false,
        };
        if distance_code == 0 && token_supports_last_distance(token) {
            token.use_last_distance = true;
        }
        sink.push(token);
        if found.distance <= max_backward_at_pos && distance_code > 0 {
            dist_cache[3] = dist_cache[2];
            dist_cache[2] = dist_cache[1];
            dist_cache[1] = dist_cache[0];
            dist_cache[0] = found.distance;
        }
        store_range::<TABLE_BITS, HASH_LEN>(
            input,
            table,
            pos + 2,
            (pos + found.len).min(store_end),
        );
        pos += found.len;
        insert_start = pos;
    }

    sink.push_tail(insert_start, input.len());

    workspace.dist_cache = dist_cache;
}

#[inline(always)]
fn find_match<const TABLE_BITS: usize, const HASH_LEN: usize, const SKIP_DICT_AFTER_MATCH: bool>(
    input: &[u8],
    table: &mut [u32],
    pos: usize,
    max_len: usize,
    params: SearchParams,
) -> Option<Match> {
    let table_mask = (1 << TABLE_BITS) - 1;
    let key = hash::<TABLE_BITS, HASH_LEN>(input, pos);
    let key_out = (key + (pos & BUCKET_SWEEP_MASK)) & table_mask;
    let best_check = params.best_len_in.min(max_len.saturating_sub(1));
    let mut compare_char = input[pos + best_check];
    let mut best_score = params.min_score;
    let mut best_len = best_check;
    let mut out = None;

    if pos >= params.last_distance {
        let previous = pos - params.last_distance;
        if input[previous + best_check] == compare_char {
            let len = match_len(input, previous, pos, max_len);
            if len >= MIN_MATCH_BYTES {
                let score = score_last_distance(len);
                if score > best_score {
                    best_len = len;
                    best_score = score;
                    if len < max_len {
                        compare_char = input[pos + len];
                    }
                    out = Some(Match {
                        len,
                        len_code: len,
                        distance: params.last_distance,
                        score,
                    });
                }
            }
        }
    }

    for slot in 0..BUCKET_SWEEP {
        if best_len >= max_len {
            break;
        }
        let entry = table[(key + (slot << 3)) & table_mask] as usize;
        if entry == 0 {
            continue;
        }
        let previous = entry - 1;
        if previous >= pos || pos - previous > params.max_backward_distance {
            continue;
        }
        if input[previous + best_len] != compare_char {
            continue;
        }

        let len = match_len(input, previous, pos, max_len);
        if len < MIN_MATCH_BYTES {
            continue;
        }
        let distance = pos - previous;
        let score = score_distance(len, distance);
        if score > best_score {
            best_len = len;
            best_score = score;
            if len < max_len {
                compare_char = input[pos + len];
            }
            out = Some(Match {
                len,
                len_code: len,
                distance,
                score,
            });
        }
    }

    table[key_out] = (pos + 1) as u32;
    if SKIP_DICT_AFTER_MATCH && out.is_some() {
        out
    } else {
        let dictionary_base = params
            .input_base
            .saturating_add(pos)
            .min(params.max_backward_distance);
        find_static_dictionary_identity(input, pos, max_len, dictionary_base, best_score).or(out)
    }
}

fn find_static_dictionary_identity(
    input: &[u8],
    pos: usize,
    max_len: usize,
    dictionary_base: usize,
    min_score: usize,
) -> Option<Match> {
    let key = (hash14(input, pos) << 1) as usize;
    let item = usize::from(kStaticDictionaryHash[key]);
    if item == 0 {
        return None;
    }

    let len = item & 0x1f;
    let min_len = usize::from(kBrotliMinDictionaryWordLength);
    let max_dict_len = usize::from(kBrotliMaxDictionaryWordLength);
    if len < min_len || len > max_dict_len || len > max_len {
        return None;
    }

    let dist = item >> 5;
    let offset = usize::try_from(kBrotliDictionaryOffsetsByLength[len])
        .ok()?
        .checked_add(len.checked_mul(dist)?)?;
    let word = kBrotliDictionary.get(offset..offset.checked_add(len)?)?;
    let match_len = simple_dictionary_match_len(input, pos, word, len);
    if match_len == 0 || match_len + CUTOFF_TRANSFORMS_COUNT <= len {
        return None;
    }

    let size_bits = usize::from(kBrotliDictionarySizeBitsByLength[len]);
    if dist >= (1_usize << size_bits) {
        return None;
    }
    let cut = len - match_len;
    let transform_id = (cut << 2) + ((CUTOFF_TRANSFORMS >> (cut * 6)) & 0x3f) as usize;
    let distance = dictionary_base
        .checked_add(dist)?
        .checked_add(transform_id.checked_shl(size_bits as u32)?)?
        .checked_add(1)?;
    if !has_distance_code(distance) {
        return None;
    }
    let score = score_distance(match_len, distance);
    (score >= min_score).then_some(Match {
        len: match_len,
        len_code: len,
        distance,
        score,
    })
}

fn skip_sparse<const TABLE_BITS: usize, const HASH_LEN: usize>(
    input: &[u8],
    table: &mut [u32],
    mut pos: usize,
    pos_end: usize,
    start: usize,
) -> usize {
    let margin = STORE_LOOKAHEAD - 1;
    if pos > start + 4 * SPARSE_SEARCH_WINDOW {
        let pos_jump = (pos + 16).min(pos_end.saturating_sub(margin));
        while pos < pos_jump {
            store::<TABLE_BITS, HASH_LEN>(input, table, pos);
            pos += 4;
        }
    } else {
        let pos_jump = (pos + 8).min(pos_end.saturating_sub(margin));
        while pos < pos_jump {
            store::<TABLE_BITS, HASH_LEN>(input, table, pos);
            pos += 2;
        }
    }
    pos
}

fn store_range<const TABLE_BITS: usize, const HASH_LEN: usize>(
    input: &[u8],
    table: &mut [u32],
    start: usize,
    end: usize,
) {
    let step = if end.saturating_sub(start) >= LONG_MATCH_STORE_THRESHOLD {
        4
    } else {
        2
    };
    for pos in (start..end).step_by(step) {
        store::<TABLE_BITS, HASH_LEN>(input, table, pos);
    }
}

fn store<const TABLE_BITS: usize, const HASH_LEN: usize>(
    input: &[u8],
    table: &mut [u32],
    pos: usize,
) {
    let table_mask = (1 << TABLE_BITS) - 1;
    let key = (hash::<TABLE_BITS, HASH_LEN>(input, pos) + (pos & BUCKET_SWEEP_MASK)) & table_mask;
    table[key] = (pos + 1) as u32;
}

#[inline(always)]
fn hash<const TABLE_BITS: usize, const HASH_LEN: usize>(input: &[u8], pos: usize) -> usize {
    let word = read_u64_le(input, pos) << (64 - 8 * HASH_LEN);
    (word.wrapping_mul(HASH_MUL) >> (64 - TABLE_BITS)) as usize
}

fn hash14(input: &[u8], pos: usize) -> u32 {
    read_u32_le(input, pos).wrapping_mul(0x1e35_a7bd) >> (32 - 14)
}
