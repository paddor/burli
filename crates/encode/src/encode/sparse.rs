use super::{read_u64_le, tune};

#[derive(Clone, Copy, Debug)]
pub(super) struct Decision {
    pub(super) sample: Option<Sample>,
    pub(super) store_uncompressed: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub(super) duplicate_6_count: usize,
    pub(super) zero_count: usize,
    pub(super) printable_count: usize,
    pub(super) max_miss_streak: usize,
    pub(super) len: usize,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Q1Skip {
    None,
    Store,
    Moderate,
}

#[cfg(test)]
pub(super) fn should_accelerate(input: &[u8]) -> bool {
    decision(input).store_uncompressed
}

pub(super) fn decision(input: &[u8]) -> Decision {
    if input.len() < tune::LOW_COMPRESS_SAMPLE_MIN_INPUT {
        return Decision {
            sample: None,
            store_uncompressed: false,
        };
    }
    let sample = sample(input);
    Decision {
        sample: Some(sample),
        store_uncompressed: is_low_compressibility(sample),
    }
}

/// Whether q1 to q5 skip matching for `input`: bytes that look like
/// low-compressibility data, and few repeats that matching would find.
///
/// [`samples_as_low_compressibility`] alone also takes protobuf messages,
/// such as vector map tiles, and tables of binary records. Their repeats
/// start anywhere, and samples at a fixed step only meet those whose
/// distance is a multiple of the step. Blocks below `stored_below` bytes
/// are stored for speed, so those samples decide alone.
pub(super) fn is_low_compressibility_block(input: &[u8], stored_below: usize) -> bool {
    if !samples_as_low_compressibility(input) {
        return false;
    }
    if input.len() < stored_below {
        return true;
    }
    let pairs = equal_pairs(input);
    pairs <= tune::EVEN_MAX_EQUAL_PAIRS
        || (pairs >= tune::SKEWED_MIN_EQUAL_PAIRS && input.len() < tune::SKEWED_SCAN_MIN_INPUT)
        || !has_repeats(input)
}

/// Whether samples of the whole block, so that its start does not decide a
/// long block alone, look like low-compressibility binary data.
pub(super) fn samples_as_low_compressibility(input: &[u8]) -> bool {
    if input.len() < tune::LOW_COMPRESS_SAMPLE_MIN_INPUT {
        return small_store(input);
    }
    let step = input.len() / tune::LOW_COMPRESS_SAMPLE_COUNT;
    !starts_as_text(input, step) && is_low_compressibility(sample_with::<{ 1 << 12 }>(input, step))
}

/// How uneven the bytes of `input` are: the ordered pairs of equal bytes
/// among `EVENNESS_SAMPLES` samples. Of evenly spread bytes, as in compressed
/// or encrypted data, one pair in 256 is equal.
pub(super) fn equal_pairs(input: &[u8]) -> usize {
    let mut counts = [0_u16; 256];
    for &byte in sample_positions(input.len(), tune::EVENNESS_SAMPLES)
        .filter_map(|position| input.get(position))
    {
        counts[usize::from(byte)] += 1;
    }
    counts
        .iter()
        .map(|&count| usize::from(count) * usize::from(count).saturating_sub(1))
        .sum()
}

/// One position in each of `samples` equal parts of `len` bytes, at a
/// different place in each. At a fixed step, samples of records whose length
/// shares a factor with the step would only meet some of their bytes.
fn sample_positions(len: usize, samples: usize) -> impl Iterator<Item = usize> {
    let step = len / samples;
    (0..samples).map(move |index| {
        let place = u64::from((index as u32).wrapping_mul(0x9e37_79b9));
        index * step + ((place * step as u64) >> 32) as usize
    })
}

/// Whether no literal code would shrink `input` by more than about half a
/// percent, so q1 to q5 store it at once instead of trying one.
///
/// Counts equal pairs as [`equal_pairs`] does, but among more samples, and
/// also among the high halves of two neighboring bytes: bytes spread evenly
/// may still depend on the byte before, as in smooth images, and literal
/// codes by context make use of that.
pub(super) fn is_random(input: &[u8]) -> bool {
    if input.len() < tune::STORE_RANDOM_MIN_INPUT || equal_pairs(input) > tune::EVEN_MAX_EQUAL_PAIRS
    {
        return false;
    }
    let mut bytes = [0_u16; 256];
    let mut pairs = [0_u16; 256];
    for position in sample_positions(input.len() - 1, tune::STORE_RANDOM_SAMPLES) {
        if let Some(&[before, byte]) = input.get(position..position + 2) {
            bytes[usize::from(byte)] += 1;
            pairs[usize::from(before & 0xf0 | byte >> 4)] += 1;
        }
    }
    let is_even = |counts: &[u16; 256]| {
        let equal_pairs: usize = counts
            .iter()
            .map(|&count| usize::from(count) * usize::from(count).saturating_sub(1))
            .sum();
        equal_pairs <= tune::STORE_RANDOM_MAX_EQUAL_PAIRS
    };
    is_even(&bytes) && is_even(&pairs)
}

/// Whether enough 6-byte strings of `input` occur earlier in it.
///
/// Looks at up to `REPEAT_WINDOWS` windows across `input`, at the strings
/// whose hash falls in one part of `1 << REPEAT_SAMPLE_BITS`. A string and
/// its repeat hash the same, so both or neither are looked at, whatever
/// their distance. Stops after five eighths if there are hardly any repeats.
fn has_repeats(input: &[u8]) -> bool {
    let Some(positions) = input.len().checked_sub(7) else {
        return false;
    };
    let min_percent = if input.len() < tune::LOW_COMPRESS_CONTEXT_MIN_INPUT {
        tune::REPEAT_MIN_PERCENT
    } else {
        tune::REPEAT_MIN_PERCENT_CONTEXT
    };
    let windows = positions
        .div_ceil(tune::REPEAT_WINDOW_LEN)
        .min(tune::REPEAT_WINDOWS);

    // Slots hold a position plus one. Zero marks an empty slot.
    let mut table = [0_u32; tune::REPEAT_TABLE_SIZE];
    let mut sampled = [0_u16; tune::REPEAT_WINDOW_LEN];
    let mut samples = 0_usize;
    let mut repeats = 0_usize;
    for index in 0..windows {
        if index != 0 && index == windows * 5 / 8 && repeats * 800 < samples * min_percent {
            return false;
        }
        let start = positions * index / windows;
        let len = (positions * (index + 1) / windows - start).min(tune::REPEAT_WINDOW_LEN);
        let window = &input[start..start + len + 7];
        // Picks the strings first. A branch on each hash would mispredict
        // about once per pick.
        let mut picked = 0_usize;
        for (offset, bytes) in window.windows(8).enumerate() {
            sampled[picked % tune::REPEAT_WINDOW_LEN] = offset as u16;
            let hash = repeat_hash(read_u64_le(bytes, 0));
            picked += usize::from(hash >> (64 - tune::REPEAT_SAMPLE_BITS) == 0);
        }
        samples += picked;
        for &offset in &sampled[..picked] {
            let word = read_u64_le(window, usize::from(offset));
            let slot = (repeat_hash(word) >> 40) as usize % tune::REPEAT_TABLE_SIZE;
            let previous = table[slot] as usize;
            table[slot] = (start + usize::from(offset)) as u32 + 1;
            repeats +=
                usize::from(previous != 0 && (read_u64_le(input, previous - 1) ^ word) << 16 == 0);
        }
    }
    repeats >= tune::REPEAT_MIN_COUNT && repeats * 100 >= samples * min_percent
}

/// Hash of the low six bytes of `word`.
#[inline(always)]
const fn repeat_hash(word: u64) -> u64 {
    (word << 16).wrapping_mul(REPEAT_HASH_MUL)
}

const REPEAT_HASH_MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// Whether an input shorter than `LOW_COMPRESS_SAMPLE_MIN_INPUT` looks like
/// low-compressibility binary data, by the same limits as [`decision`].
///
/// Takes about `LOW_COMPRESS_SMALL_SAMPLES` samples, but samples at least
/// every `LOW_COMPRESS_SMALL_MIN_STEP` bytes. More samples did not change
/// which corpus slices get stored.
pub(super) fn small_store(input: &[u8]) -> bool {
    debug_assert!(input.len() < tune::LOW_COMPRESS_SAMPLE_MIN_INPUT);
    let step =
        (input.len() / tune::LOW_COMPRESS_SMALL_SAMPLES).max(tune::LOW_COMPRESS_SMALL_MIN_STEP);
    if starts_as_text(input, step) {
        return false;
    }
    let sample = sample_with::<{ tune::LOW_COMPRESS_SMALL_TABLE_SIZE }>(input, step);
    sample.len != 0 && is_low_compressibility(sample)
}

/// Whether nearly all of the first samples are text bytes. Text is most
/// input, and this rejects it without setting up the hash table. On the
/// benchmark corpus it never rejected an input that the full sample stores.
fn starts_as_text(input: &[u8], step: usize) -> bool {
    let mut text = 0_usize;
    let mut samples = 0_usize;
    let mut pos = 0_usize;
    while samples < tune::LOW_COMPRESS_TEXT_PREFIX_SAMPLES && pos + 8 <= input.len() {
        text += usize::from(BYTE_CLASS[usize::from(input[pos])] >> 1);
        samples += 1;
        pos += step;
    }
    text >= tune::LOW_COMPRESS_TEXT_PREFIX_MIN
}

/// Few repeated 6-byte strings, few zero bytes, and mostly non-text bytes.
/// The repeat limit is `LOW_COMPRESS_DUP6_STORE_MAX` per
/// `LOW_COMPRESS_SAMPLE_COUNT` samples.
fn is_low_compressibility(sample: Sample) -> bool {
    sample.duplicate_6_count * tune::LOW_COMPRESS_SAMPLE_COUNT
        <= tune::LOW_COMPRESS_DUP6_STORE_MAX * sample.len
        && sample.zero_count * tune::LOW_COMPRESS_ZERO_RATIO_DEN
            <= sample.len * tune::LOW_COMPRESS_ZERO_RATIO_NUM
        && sample.printable_count * tune::LOW_COMPRESS_PRINTABLE_RATIO_DEN
            <= sample.len * tune::LOW_COMPRESS_PRINTABLE_RATIO_NUM
}

pub(super) fn q0_store_block(input_base: usize, allow_cross_collector_shortcuts: bool) -> bool {
    let block_in_group = (input_base >> tune::Q0_LOW_COMPRESS_STORE_BLOCK_BITS)
        & tune::Q0_LOW_COMPRESS_STORE_BLOCK_MASK;
    allow_cross_collector_shortcuts
        || (tune::Q0_LOW_COMPRESS_STORE_BLOCKS & (1 << block_in_group)) != 0
}

#[cfg(test)]
pub(super) fn q1_skip(input: &[u8]) -> Q1Skip {
    let decision = decision(input);
    if !decision.store_uncompressed {
        return Q1Skip::None;
    }
    let Some(sample) = decision.sample else {
        return Q1Skip::None;
    };
    if sample.duplicate_6_count > 2 {
        Q1Skip::Moderate
    } else {
        Q1Skip::Store
    }
}

#[cfg(test)]
pub(super) const fn q1_store_block(
    _input_base: usize,
    _allow_cross_collector_shortcuts: bool,
) -> bool {
    false
}

fn sample(input: &[u8]) -> Sample {
    debug_assert!(input.len() >= tune::LOW_COMPRESS_SAMPLE_BYTES);
    let sample_len = input.len().min(tune::LOW_COMPRESS_SAMPLE_BYTES);
    sample_with::<{ 1 << 12 }>(&input[..sample_len], tune::LOW_COMPRESS_SAMPLE_STEP)
}

/// Samples every `step` bytes of `input`. Takes fewer than `u16::MAX`
/// samples.
///
/// The loop has no data-dependent branches. Sampled bytes of binary input
/// made the old zero, text, and match branches mispredict about once per
/// sample.
fn sample_with<const TABLE_SIZE: usize>(input: &[u8], step: usize) -> Sample {
    let table_mask = TABLE_SIZE - 1;
    let table_bits = TABLE_SIZE.trailing_zeros() as usize;

    debug_assert!(TABLE_SIZE.is_power_of_two());
    debug_assert!(input.len() / step < usize::from(u16::MAX));
    // Slots hold the sample index plus one. Zero marks an empty slot.
    let mut table = [0_u16; TABLE_SIZE];
    let mut matches = 0_usize;
    let mut zeros = 0_usize;
    let mut printable = 0_usize;
    let mut miss_streak = 0_usize;
    let mut max_miss_streak = 0_usize;
    let mut samples = 0_usize;
    let mut pos = 0_usize;

    // The word read is the loop test, so it needs no bounds check of its own,
    // and it shows LLVM `pos + 8 <= sample_len` for the read below.
    while let Some(bytes) = input.get(pos..).and_then(<[u8]>::first_chunk::<8>) {
        let word = u64::from_le_bytes(*bytes);
        let class = BYTE_CLASS[usize::from(word as u8)];
        zeros += usize::from(class & ZERO_BYTE);
        printable += usize::from(class >> 1);
        samples += 1;
        let key = sample_hash6(word, table_bits) & table_mask;
        let slot = usize::from(table[key]);
        // An earlier sample, so the clamp to `pos` changes nothing.
        let previous = read_u64_le(input, (slot.saturating_sub(1) * step).min(pos));
        let matched = (slot != 0) & ((previous ^ word) << 16 == 0);
        matches += usize::from(matched);
        miss_streak = if matched { 0 } else { miss_streak + 1 };
        max_miss_streak = max_miss_streak.max(miss_streak);
        table[key] = samples as u16;
        pos += step;
    }

    Sample {
        duplicate_6_count: matches,
        zero_count: zeros,
        printable_count: printable,
        max_miss_streak,
        len: samples,
    }
}

const ZERO_BYTE: u8 = 1;
const TEXT_BYTE: u8 = 2;

/// `ZERO_BYTE` or `TEXT_BYTE` for each byte value. Text bytes are ASCII
/// graphic characters, tab, line feed, carriage return, and space.
const BYTE_CLASS: [u8; 256] = byte_classes();

const fn byte_classes() -> [u8; 256] {
    let mut classes = [0_u8; 256];
    classes[0] = ZERO_BYTE;
    let mut byte = 0;
    while byte < 256 {
        let value = byte as u8;
        if value.is_ascii_graphic() || matches!(value, b'\t' | b'\n' | b'\r' | b' ') {
            classes[byte] = TEXT_BYTE;
        }
        byte += 1;
    }
    classes
}

#[inline(always)]
fn sample_hash6(word: u64, table_bits: usize) -> usize {
    ((word << 16).wrapping_mul(0x1e35_a7bd) >> (64 - table_bits)) as usize
}
