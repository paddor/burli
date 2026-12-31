use alloc::vec::Vec;

use super::{MAX_META_BLOCK_SIZE, match_len, read_u64_le, reset_table, tune};

const MAX_TABLE_SIZE: usize = 1 << 17;
const MIN_TABLE_SIZE: usize = 256;
const MAX_DISTANCE: usize = (1 << 18) - 16;
/// Matchers stop this many bytes before the end of their input.
pub(super) const INPUT_MARGIN_BYTES: usize = 16;
const HASH_MUL: u64 = 0x1e35_a7bd;
const HASH_MUL_32: u32 = 0x1e35_a7bd;
const NO_POSITION_16: u16 = 0;
const NO_LAST_DISTANCE: usize = usize::MAX;

#[derive(Clone, Debug, Default)]
pub(super) struct Workspace {
    pub(super) table: Vec<u32>,
    short_table: Vec<u16>,
}

impl Workspace {
    pub(super) fn heap_size(&self) -> usize {
        super::vec_bytes(&self.table) + super::vec_bytes(&self.short_table)
    }
}

/// Where a q1 collector puts the commands it finds.
pub(super) trait Sink {
    /// Takes the literals after the last copy.
    fn push_literals(&mut self, input: &[u8], insert_start: usize, insert_len: usize);

    /// Takes `insert_len` literals from `insert_start`, then a copy of
    /// `copy_len` bytes from `distance` back. `last_distance` is the
    /// distance of the copy before, if any.
    fn push_copy(
        &mut self,
        input: &[u8],
        insert_start: usize,
        insert_len: usize,
        copy_len: usize,
        distance: usize,
        last_distance: usize,
    );
}

/// Collects the commands of `input`, of at most 64 KiB, into `sink`, with
/// a hash table by its size. Copies reach back at most
/// `max_backward_distance`, or `input.len()` less [`INPUT_MARGIN_BYTES`].
pub(super) fn collect_short<S: Sink>(
    input: &[u8],
    max_backward_distance: usize,
    workspace: &mut Workspace,
    sink: &mut S,
) {
    debug_assert!(input.len() <= 1 << 16);
    if input.len() < INPUT_MARGIN_BYTES {
        push_literals_to_batch(sink, input, 0, input.len());
        return;
    }
    const SKIP_START: usize = tune::Q1_TWO_PASS_SKIP_START;
    match table_size(input.len()) {
        256 => collect_with_stack_u16_table::<8, 256, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        512 => collect_with_stack_u16_table::<9, 512, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        1024 => collect_with_stack_u16_table::<10, 1024, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        2048 => collect_with_stack_u16_table::<11, 2048, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        4096 => collect_with_stack_u16_table::<12, 4096, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        8192 => collect_with_stack_u16_table::<13, 8192, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
        ),
        16384 => collect_with_heap_u16_table::<14, 16384, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
            &mut workspace.short_table,
        ),
        32768 => collect_with_heap_u16_table::<15, 32768, SKIP_START, true, S>(
            sink,
            input,
            max_backward_distance,
            &mut workspace.short_table,
        ),
        _ => {
            let table = &mut workspace.table;
            table.clear();
            table.resize(1 << 16, 0);
            collect_with_u32_table_m6::<16, { tune::Q1_DEFAULT_U32_SKIP_START }, true, true, S>(
                sink,
                input,
                max_backward_distance,
                table,
            );
        }
    }
}

impl Workspace {}

#[allow(clippy::large_stack_arrays)]
#[inline(never)]
fn collect_with_stack_u16_table<
    const TABLE_BITS: usize,
    const TABLE_LEN: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
    S: Sink,
>(
    batch: &mut S,
    input: &[u8],
    max_backward_distance: usize,
) {
    let mut table = [NO_POSITION_16; TABLE_LEN];
    collect_with_u16_table_m4::<TABLE_BITS, TABLE_LEN, SKIP_START, USE_LAST_DISTANCE, _>(
        batch,
        input,
        max_backward_distance,
        &mut table,
    );
}

#[inline(never)]
fn collect_with_heap_u16_table<
    const TABLE_BITS: usize,
    const TABLE_LEN: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
    S: Sink,
>(
    batch: &mut S,
    input: &[u8],
    max_backward_distance: usize,
    table: &mut Vec<u16>,
) {
    let table = reset_table(table, TABLE_LEN, NO_POSITION_16)
        .try_into()
        .expect("table of TABLE_LEN entries");
    collect_with_u16_table_m4::<TABLE_BITS, TABLE_LEN, SKIP_START, USE_LAST_DISTANCE, _>(
        batch,
        input,
        max_backward_distance,
        table,
    );
}

fn collect_with_u32_table_m6<
    const TABLE_BITS: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
    const STORE_TAIL_HASHES: bool,
    S: Sink,
>(
    batch: &mut S,
    input: &[u8],
    max_backward_distance: usize,
    table: &mut [u32],
) {
    debug_assert_eq!(table.len(), 1_usize << TABLE_BITS);
    let max_distance = max_backward_distance.min(MAX_DISTANCE);
    let len_limit = input
        .len()
        .saturating_sub(6)
        .min(input.len().saturating_sub(INPUT_MARGIN_BYTES));
    if len_limit <= 1 {
        push_literals_to_batch(batch, input, 0, input.len());
        return;
    }

    let mut pos = 1;
    let mut insert_start = 0;
    let mut next_hash = hash6_at_const::<TABLE_BITS>(input, pos);
    let mut last_distance = NO_LAST_DISTANCE;

    while let Some(mut candidate) =
        scan_to_match_in_u32_table_m6::<TABLE_BITS, SKIP_START, USE_LAST_DISTANCE>(
            table,
            input,
            &mut pos,
            &mut next_hash,
            len_limit,
            max_distance,
            last_distance,
        )
    {
        loop {
            let distance = pos - candidate;
            let max_copy_len = (MAX_META_BLOCK_SIZE - (pos - insert_start)).min(input.len() - pos);
            if max_copy_len < 6 {
                break;
            }
            let copy_len = 6 + match_len(input, candidate + 6, pos + 6, max_copy_len - 6);

            batch.push_copy(
                input,
                insert_start,
                pos - insert_start,
                copy_len,
                distance,
                last_distance,
            );
            pos += copy_len;
            insert_start = pos;
            last_distance = distance;

            if pos > len_limit {
                break;
            }

            if STORE_TAIL_HASHES {
                store_tail_hashes_in_u32_table_m6::<TABLE_BITS>(table, input, pos);
            }

            let key = hash6_at_const::<TABLE_BITS>(input, pos);
            candidate = table[key] as usize;
            table[key] = pos as u32;
            if candidate >= pos
                || pos - candidate > max_distance
                || !is_match6(input, candidate, pos)
            {
                break;
            }
        }

        pos += 1;
        if pos > len_limit {
            break;
        }
        next_hash = hash6_at_const::<TABLE_BITS>(input, pos);
    }

    if insert_start < input.len() {
        push_literals_to_batch(batch, input, insert_start, input.len() - insert_start);
    }
}

fn collect_with_u16_table_m4<
    const TABLE_BITS: usize,
    const TABLE_LEN: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
    S: Sink,
>(
    batch: &mut S,
    input: &[u8],
    _max_backward_distance: usize,
    table: &mut [u16; TABLE_LEN],
) {
    debug_assert_eq!(TABLE_LEN, 1_usize << TABLE_BITS);
    // `checked_sub` keeps `len_limit + INPUT_MARGIN_BYTES == input.len()`
    // visible to the compiler, so reads up to `len_limit` need no checks.
    let len_limit = match input.len().checked_sub(INPUT_MARGIN_BYTES) {
        Some(limit) if limit > 1 => limit,
        _ => {
            push_literals_to_batch(batch, input, 0, input.len());
            return;
        }
    };

    let mut pos = 1;
    let mut insert_start = 0;
    let mut next_word = read_u32_le_upto(input, pos, len_limit);
    let mut next_hash = hash4_const::<TABLE_BITS>(next_word);
    let mut last_distance = NO_LAST_DISTANCE;

    while let Some(mut candidate) =
        scan_to_match_in_u16_table_m4::<TABLE_BITS, TABLE_LEN, SKIP_START, USE_LAST_DISTANCE>(
            table,
            input,
            &mut pos,
            &mut next_word,
            &mut next_hash,
            len_limit,
            last_distance,
        )
    {
        loop {
            let distance = pos - candidate;
            let max_copy_len = (MAX_META_BLOCK_SIZE - (pos - insert_start)).min(input.len() - pos);
            if max_copy_len < 4 {
                break;
            }
            let copy_len = 4 + match_len(input, candidate + 4, pos + 4, max_copy_len - 4);

            batch.push_copy(
                input,
                insert_start,
                pos - insert_start,
                copy_len,
                distance,
                last_distance,
            );
            pos += copy_len;
            insert_start = pos;
            last_distance = distance;

            if pos > len_limit {
                break;
            }

            let current_key =
                store_tail_hashes_in_u16_table_m4::<TABLE_BITS, TABLE_LEN>(table, input, pos);
            let current_word = read_u32_le_upto(input, pos, len_limit);
            let key = current_key.unwrap_or_else(|| hash4_const::<TABLE_BITS>(current_word));
            let entry = table[key];
            table[key] = position_to_u16_entry(pos);
            let next_candidate = usize::from(entry);
            debug_assert!(next_candidate < pos);
            if read_u32_le_upto(input, next_candidate, len_limit) != current_word {
                break;
            }
            candidate = next_candidate;
        }

        pos += 1;
        if pos > len_limit {
            break;
        }
        next_word = read_u32_le_upto(input, pos, len_limit);
        next_hash = hash4_const::<TABLE_BITS>(next_word);
    }

    if insert_start < input.len() {
        push_literals_to_batch(batch, input, insert_start, input.len() - insert_start);
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn scan_to_match_in_u32_table_m6<
    const TABLE_BITS: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
>(
    table: &mut [u32],
    input: &[u8],
    pos: &mut usize,
    next_hash: &mut usize,
    len_limit: usize,
    max_distance: usize,
    last_distance: usize,
) -> Option<usize> {
    let mut skip = SKIP_START;
    let mut next_pos = *pos;

    if !USE_LAST_DISTANCE || last_distance == NO_LAST_DISTANCE {
        loop {
            let key = *next_hash;
            let step = skip >> 5;
            skip += 1;
            *pos = next_pos;
            if step > len_limit - *pos {
                return None;
            }
            next_pos = *pos + step;
            *next_hash = hash6_at_const::<TABLE_BITS>(input, next_pos);

            let candidate = table[key] as usize;
            table[key] = *pos as u32;
            if candidate < *pos
                && *pos - candidate <= max_distance
                && is_match6(input, candidate, *pos)
            {
                return Some(candidate);
            }
        }
    }

    loop {
        let key = *next_hash;
        let step = skip >> 5;
        skip += 1;
        *pos = next_pos;
        if step > len_limit - *pos {
            return None;
        }
        next_pos = *pos + step;
        *next_hash = hash6_at_const::<TABLE_BITS>(input, next_pos);

        if *pos >= last_distance {
            let candidate = *pos - last_distance;
            if is_match6(input, candidate, *pos) {
                table[key] = *pos as u32;
                return Some(candidate);
            }
        }

        let candidate = table[key] as usize;
        table[key] = *pos as u32;
        if candidate < *pos && *pos - candidate <= max_distance && is_match6(input, candidate, *pos)
        {
            return Some(candidate);
        }
    }
}

#[inline(always)]
fn store_tail_hashes_in_u32_table_m6<const TABLE_BITS: usize>(
    table: &mut [u32],
    input: &[u8],
    copy_end: usize,
) {
    if copy_end >= 5 && copy_end + 6 <= input.len() {
        let word = read_u64_le(input, copy_end - 5);
        for offset in 0..3 {
            let key = hash6_word_at_offset_const::<TABLE_BITS>(word, offset);
            table[key] = (copy_end - 5 + offset) as u32;
        }
        let word = read_u64_le(input, copy_end - 2);
        for offset in 0..2 {
            let key = hash6_word_at_offset_const::<TABLE_BITS>(word, offset);
            table[key] = (copy_end - 2 + offset) as u32;
        }
        return;
    }

    let start = copy_end.saturating_sub(5);
    for pos in start..copy_end {
        if pos + 8 > input.len() {
            break;
        }
        let key = hash6_at_const::<TABLE_BITS>(input, pos);
        table[key] = pos as u32;
    }
}

#[inline(always)]
fn push_literals_to_batch<S: Sink>(
    batch: &mut S,
    input: &[u8],
    insert_start: usize,
    insert_len: usize,
) {
    if insert_len == 0 {
        return;
    }
    batch.push_literals(input, insert_start, insert_len);
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn scan_to_match_in_u16_table_m4<
    const TABLE_BITS: usize,
    const TABLE_LEN: usize,
    const SKIP_START: usize,
    const USE_LAST_DISTANCE: bool,
>(
    table: &mut [u16; TABLE_LEN],
    input: &[u8],
    pos: &mut usize,
    next_word: &mut u32,
    next_hash: &mut usize,
    len_limit: usize,
    last_distance: usize,
) -> Option<usize> {
    let mut skip = SKIP_START;
    let mut next_pos = *pos;

    if !USE_LAST_DISTANCE || last_distance == NO_LAST_DISTANCE {
        loop {
            let key = *next_hash;
            let step = skip >> 5;
            skip += 1;
            *pos = next_pos;
            if step > len_limit - *pos {
                return None;
            }
            next_pos = *pos + step;
            let current_word = *next_word;
            *next_word = read_u32_le_upto(input, next_pos, len_limit);
            *next_hash = hash4_const::<TABLE_BITS>(*next_word);

            let entry = table[key];
            table[key] = position_to_u16_entry(*pos);
            let candidate = usize::from(entry);
            debug_assert!(candidate < *pos);
            if read_u32_le_upto(input, candidate, len_limit) == current_word {
                return Some(candidate);
            }
        }
    }

    loop {
        let key = *next_hash;
        let step = skip >> 5;
        skip += 1;
        *pos = next_pos;
        if step > len_limit - *pos {
            return None;
        }
        next_pos = *pos + step;
        let current_word = *next_word;
        *next_word = read_u32_le_upto(input, next_pos, len_limit);
        *next_hash = hash4_const::<TABLE_BITS>(*next_word);

        if *pos >= last_distance {
            let candidate = *pos - last_distance;
            if read_u32_le_upto(input, candidate, len_limit) == current_word {
                table[key] = position_to_u16_entry(*pos);
                return Some(candidate);
            }
        }

        let entry = table[key];
        table[key] = position_to_u16_entry(*pos);
        let candidate = usize::from(entry);
        debug_assert!(candidate < *pos);
        if read_u32_le_upto(input, candidate, len_limit) == current_word {
            return Some(candidate);
        }
    }
}

#[inline(always)]
fn store_tail_hashes_in_u16_table_m4<const TABLE_BITS: usize, const TABLE_LEN: usize>(
    table: &mut [u16; TABLE_LEN],
    input: &[u8],
    copy_end: usize,
) -> Option<usize> {
    if copy_end >= 3 && copy_end + 5 <= input.len() {
        let word = read_u64_le(input, copy_end - 3);
        for offset in 0..3 {
            let key = hash4_const::<TABLE_BITS>((word >> (8 * offset)) as u32);
            table[key] = position_to_u16_entry(copy_end - 3 + offset);
        }
        return Some(hash4_const::<TABLE_BITS>((word >> 24) as u32));
    }

    let start = copy_end.saturating_sub(3);
    for pos in start..copy_end {
        if pos + 4 > input.len() {
            break;
        }
        let key = hash4_at_const::<TABLE_BITS>(input, pos);
        table[key] = position_to_u16_entry(pos);
    }
    None
}

#[inline(always)]
fn position_to_u16_entry(pos: usize) -> u16 {
    debug_assert!(u16::try_from(pos).is_ok());
    pos as u16
}

fn table_size(input_len: usize) -> usize {
    let mut size = MIN_TABLE_SIZE;
    while size < MAX_TABLE_SIZE && size < input_len {
        size <<= 1;
    }
    size
}

#[inline(always)]
fn hash4_const<const TABLE_BITS: usize>(word: u32) -> usize {
    (word.wrapping_mul(HASH_MUL_32) >> (32 - TABLE_BITS)) as usize
}

#[inline(always)]
fn hash4_at_const<const TABLE_BITS: usize>(input: &[u8], pos: usize) -> usize {
    hash4_const::<TABLE_BITS>(read_u32_le(input, pos))
}

#[inline(always)]
fn hash6_const<const TABLE_BITS: usize>(word: u64) -> usize {
    ((word << 16).wrapping_mul(HASH_MUL) >> (64 - TABLE_BITS)) as usize
}

#[inline(always)]
fn hash6_at_const<const TABLE_BITS: usize>(input: &[u8], pos: usize) -> usize {
    hash6_const::<TABLE_BITS>(read_u64_le(input, pos))
}

#[inline(always)]
fn hash6_word_at_offset_const<const TABLE_BITS: usize>(word: u64, offset: usize) -> usize {
    hash6_const::<TABLE_BITS>(word >> (8 * offset))
}

#[inline(always)]
fn read_u32_le(input: &[u8], pos: usize) -> u32 {
    debug_assert!(pos.checked_add(4).is_some_and(|end| end <= input.len()));
    read_u32_le_trusted(input, pos)
}

/// `read_u32_le(input, pos)` for a `pos` at or below `limit`, where the
/// compiler sees `limit + 4 <= input.len()`. Reading at `pos.min(limit)`
/// turns both bounds checks into one conditional move.
#[inline(always)]
fn read_u32_le_upto(input: &[u8], pos: usize, limit: usize) -> u32 {
    debug_assert!(pos <= limit);
    read_u32_le(input, pos.min(limit))
}

#[inline(always)]
fn read_u32_le_trusted(input: &[u8], pos: usize) -> u32 {
    super::load::read_u32_le_trusted(input, pos)
}

#[inline(always)]
fn is_match6(input: &[u8], candidate: usize, pos: usize) -> bool {
    const LOW_48_BITS: u64 = 0x0000_ffff_ffff_ffff;
    let diff = read_u64_le(input, candidate) ^ read_u64_le(input, pos);
    diff & LOW_48_BITS == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_u32_load_matches_safe_little_endian_chunks() {
        let input: Vec<u8> = (0..=255).cycle().take(512).collect();
        for pos in 0..=input.len() - 4 {
            let expected = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());

            assert_eq!(read_u32_le(&input, pos), expected);
        }
    }
}
