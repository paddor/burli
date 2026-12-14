use alloc::vec::Vec;

use super::{
    INITIAL_LAST_DISTANCE, MIN_MATCH_BYTES, Token, compute_distance_code, match_len, read_u64_le,
    reset_table, score_distance, score_last_distance, token_supports_last_distance, tokens::Sink,
    tune,
};

const HASH_LEN: usize = 5;
const HASH_TYPE_LEN: usize = 8;
const STORE_LOOKAHEAD: usize = 8;
const HASH_MUL: u64 = 0x1e35_a7bd_1e35_a7bd;
use super::MIN_SCORE;

const LAZY_SCORE_DIFF: usize = 175;
const SPARSE_SEARCH_WINDOW: usize = 64;
const LONG_MATCH_STORE_THRESHOLD: usize = 64;
#[derive(Clone, Copy, Debug)]
struct Match {
    len: usize,
    distance: usize,
    score: usize,
}

#[derive(Clone, Copy, Debug)]
struct SearchParams {
    max_backward_distance: usize,
    last_distance: usize,
    best_len_in: usize,
    min_score: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Workspace {
    dist_cache: [usize; 4],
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
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input.len() <= tune::Q3_TINY_INPUT_MAX {
        collect_with_stack_table_10::<4, 2>(input, max_backward_distance, workspace, sink);
    } else if input.len() <= tune::Q3_SMALL_TABLE_MAX_INPUT {
        collect_with_params::<{ tune::Q3_SMALL_TABLE_BITS }, 1, 2>(
            input,
            max_backward_distance,
            workspace,
            sink,
        );
    } else if input.len() <= tune::Q3_SMALL_MEDIUM_INPUT_MAX {
        collect_with_params::<15, 1, 2>(input, max_backward_distance, workspace, sink);
    } else {
        collect_with_params::<16, 4, 2>(input, max_backward_distance, workspace, sink);
    }
}

pub(super) fn collect_fast_sweep(
    input: &[u8],
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input.len() <= tune::Q3_TINY_INPUT_MAX {
        collect_with_stack_table_10::<4, 2>(input, max_backward_distance, workspace, sink);
    } else if input.len() <= tune::Q3_SMALL_TABLE_MAX_INPUT {
        collect_with_params::<{ tune::Q3_SMALL_TABLE_BITS }, 1, 1>(
            input,
            max_backward_distance,
            workspace,
            sink,
        );
    } else {
        collect_with_params::<15, 1, 1>(input, max_backward_distance, workspace, sink);
    }
}

pub(super) fn collect_fast_sweep_no_lazy(
    input: &[u8],
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    if input.len() <= tune::Q3_TINY_INPUT_MAX {
        collect_with_stack_table_10::<4, 2>(input, max_backward_distance, workspace, sink);
    } else if input.len() <= tune::Q3_SMALL_TABLE_MAX_INPUT {
        collect_with_params::<{ tune::Q3_SMALL_TABLE_BITS }, 0, 1>(
            input,
            max_backward_distance,
            workspace,
            sink,
        );
    } else {
        collect_with_params::<15, 0, 1>(input, max_backward_distance, workspace, sink);
    }
}

/// Table bits of [`collect_history`], as [`collect`] takes for long inputs.
#[cfg(feature = "std")]
const HISTORY_TABLE_BITS: usize = 16;

/// Collects `input[start..]` with copies that may reach back into
/// `input[..start]`. The table carries the positions of the calls before,
/// unless `reset`, so the stream encoder calls this for each block of its
/// window.
#[cfg(feature = "std")]
pub(super) fn collect_history(
    input: &[u8],
    start: usize,
    reset: bool,
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    let Workspace { dist_cache, table } = workspace;
    if reset || table.len() != 1 << HISTORY_TABLE_BITS {
        reset_table(table, 1 << HISTORY_TABLE_BITS, 0);
    }
    collect_with_table::<HISTORY_TABLE_BITS, 4, 2>(
        input,
        start,
        max_backward_distance,
        dist_cache,
        table,
        sink,
    );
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
    const MAX_LAZY_MATCHES: usize,
    const BUCKET_SWEEP: usize,
>(
    input: &[u8],
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    let Workspace { dist_cache, table } = workspace;
    collect_with_table::<TABLE_BITS, MAX_LAZY_MATCHES, BUCKET_SWEEP>(
        input,
        0,
        max_backward_distance,
        dist_cache,
        reset_table(table, 1 << TABLE_BITS, 0),
        sink,
    );
}

#[inline(never)]
fn collect_with_stack_table_10<const MAX_LAZY_MATCHES: usize, const BUCKET_SWEEP: usize>(
    input: &[u8],
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut impl Sink,
) {
    let mut table = [0_u32; 1 << 10];
    collect_with_table::<10, MAX_LAZY_MATCHES, BUCKET_SWEEP>(
        input,
        0,
        max_backward_distance,
        &mut workspace.dist_cache,
        &mut table,
        sink,
    );
}

#[inline(always)]
fn collect_with_table<
    const TABLE_BITS: usize,
    const MAX_LAZY_MATCHES: usize,
    const BUCKET_SWEEP: usize,
>(
    input: &[u8],
    start: usize,
    max_backward_distance: usize,
    saved_dist_cache: &mut [usize; 4],
    table: &mut [u32],
    sink: &mut impl Sink,
) {
    debug_assert_eq!(table.len(), 1_usize << TABLE_BITS);
    // A constant length lets keys index the table without bounds checks.
    let table = &mut table[..1 << TABLE_BITS];
    if input.len() - start < HASH_TYPE_LEN {
        sink.push_tail(start, input.len());
        return;
    }

    let mut pos = start;
    let mut insert_start = start;
    let mut dist_cache = *saved_dist_cache;
    let pos_end = input.len();
    let store_end = input.len().saturating_sub(STORE_LOOKAHEAD - 1);
    let mut apply_sparse_search = start + SPARSE_SEARCH_WINDOW;

    while pos + HASH_TYPE_LEN < pos_end {
        let max_len = pos_end - pos;
        let Some(mut found) = find_match::<TABLE_BITS, BUCKET_SWEEP>(
            input,
            table,
            pos,
            max_len,
            SearchParams {
                max_backward_distance,
                last_distance: dist_cache[0],
                best_len_in: 0,
                min_score: MIN_SCORE,
            },
        ) else {
            pos += 1;
            if pos > apply_sparse_search {
                pos = skip_sparse::<TABLE_BITS, BUCKET_SWEEP>(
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
        while delayed < MAX_LAZY_MATCHES && pos + 1 + HASH_TYPE_LEN < pos_end {
            let lazy_pos = pos + 1;
            let lazy_max_len = pos_end - lazy_pos;
            let best_len_in = found.len.saturating_sub(1).min(lazy_max_len);
            if let Some(next) = find_match::<TABLE_BITS, BUCKET_SWEEP>(
                input,
                table,
                lazy_pos,
                lazy_max_len,
                SearchParams {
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
        let max_backward_at_pos = pos.min(max_backward_distance);
        let distance_code = compute_distance_code(found.distance, max_backward_at_pos, dist_cache);
        let mut token = Token {
            insert_start,
            insert_len: pos - insert_start,
            copy_len: found.len,
            copy_len_code: 0,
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
        store_range::<TABLE_BITS, BUCKET_SWEEP>(
            input,
            table,
            pos + 2,
            (pos + found.len).min(store_end),
        );
        pos += found.len;
        insert_start = pos;
    }

    sink.push_tail(insert_start, input.len());

    *saved_dist_cache = dist_cache;
}

#[inline(always)]
fn find_match<const TABLE_BITS: usize, const BUCKET_SWEEP: usize>(
    input: &[u8],
    table: &mut [u32],
    pos: usize,
    max_len: usize,
    params: SearchParams,
) -> Option<Match> {
    let table_mask = (1 << TABLE_BITS) - 1;
    let word = read_u64_le(input, pos);
    let key = hash_word::<TABLE_BITS>(word);
    let sweep_mask = (BUCKET_SWEEP - 1) << 3;
    let key_out = (key + (pos & sweep_mask)) & table_mask;
    let best_check = params.best_len_in.min(max_len.saturating_sub(1));
    let mut compare_char = if best_check < HASH_TYPE_LEN {
        (word >> (8 * best_check)) as u8
    } else {
        input[pos + best_check]
    };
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
                distance,
                score,
            });
        }
    }

    table[key_out] = (pos + 1) as u32;
    out
}

fn skip_sparse<const TABLE_BITS: usize, const BUCKET_SWEEP: usize>(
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
            store::<TABLE_BITS, BUCKET_SWEEP>(input, table, pos);
            pos += 4;
        }
    } else {
        let pos_jump = (pos + 8).min(pos_end.saturating_sub(margin));
        while pos < pos_jump {
            store::<TABLE_BITS, BUCKET_SWEEP>(input, table, pos);
            pos += 2;
        }
    }
    pos
}

fn store_range<const TABLE_BITS: usize, const BUCKET_SWEEP: usize>(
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
        store::<TABLE_BITS, BUCKET_SWEEP>(input, table, pos);
    }
}

fn store<const TABLE_BITS: usize, const BUCKET_SWEEP: usize>(
    input: &[u8],
    table: &mut [u32],
    pos: usize,
) {
    let table_mask = (1 << TABLE_BITS) - 1;
    let sweep_mask = (BUCKET_SWEEP - 1) << 3;
    let key = (hash::<TABLE_BITS>(input, pos) + (pos & sweep_mask)) & table_mask;
    table[key] = (pos + 1) as u32;
}

#[inline(always)]
fn hash<const TABLE_BITS: usize>(input: &[u8], pos: usize) -> usize {
    hash_word::<TABLE_BITS>(read_u64_le(input, pos))
}

#[inline(always)]
fn hash_word<const TABLE_BITS: usize>(word: u64) -> usize {
    let word = word << (64 - 8 * HASH_LEN);
    (word.wrapping_mul(HASH_MUL) >> (64 - TABLE_BITS)) as usize
}
