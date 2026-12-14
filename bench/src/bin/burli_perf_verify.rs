//! Local performance gate for burli's encode and decode paths.
//!
//! Floors come from `.perf_hw` in the repository root, which is ignored:
//! each machine keeps its own, per build. Without it, loose smoke floors
//! apply. See "Performance gate" in `DEVELOPMENT.md`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// burli's API, compiled in a library crate as in applications.
use burli_bench_app as app;

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// Inputs per case, so small cases cycle through distinct data.
const CASE_BYTES: usize = MIB;
const MAX_INPUTS: usize = 256;

/// Stream cases write or read their input this many bytes at a time.
const STREAM_CHUNK: usize = 16 * KIB;

/// The output buffer of `PushDecoder` cases.
const PUSH_ROOM: usize = 64 * KIB;

/// The lowest share of the median a suggested floor keeps, however widely
/// a case's runs spread.
const MIN_KEEP: f64 = 0.85;

/// One timed batch runs at least this long, so reading the clock costs well
/// under 1% of it.
const MIN_BATCH_NS: u64 = 100_000;

/// Workers run with this `argv[0]`. `std::env::args` copies it to the heap,
/// so the length of the binary's path there would move every later buffer,
/// and small cases with them, with where the binary lies.
const WORKER_ARG0: &str = "burli_perf_verify";

/// The capacity of corpus paths, so where the corpus lies does not move a
/// worker's later buffers either.
const PATH_CAPACITY: usize = 4096;

/// The Silesia corpus. The `silesia` cases run only when all are present.
const SILESIA: &[&str] = &[
    "dickens", "mozilla", "mr", "nci", "ooffice", "osdb", "reymont", "samba", "sao", "webster",
    "x-ray", "xml",
];

/// A way to build the gate. Builds differ in code generation, so each keeps
/// its own floors.
struct Build {
    name: &'static str,
    about: &'static str,
    /// `CARGO_ENCODED_RUSTFLAGS`, or `None` for the repository's config.
    rustflags: Option<&'static str>,
    lto: bool,
}

/// Starts every function on a 64-byte line. Without the JCC erratum flag, a
/// hot loop's speed on Skylake-family CPUs depends on its address mod 32,
/// which any code placed before it moves. Pinned, the portable builds
/// compare code, not where the linker put it.
const PINNED: &str = "-Cllvm-args=-align-all-functions=6";

/// The repository's config sets the JCC erratum flag on x86_64 Linux. Other
/// targets get only `target-cpu=native` and loop alignment there, so the
/// `repo` build pins functions as well.
const REPO_FLAGS: Option<&str> = if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
    None
} else {
    Some(
        "-Ctarget-cpu=native\x1f-Cllvm-args=--align-loops=32\x1f-Cllvm-args=-align-all-functions=6",
    )
};

const BUILDS: &[Build] = &[
    Build {
        name: "repo",
        about: "the repository's `.cargo/config.toml`: native CPU, loop alignment, JCC erratum flag on x86_64 Linux",
        rustflags: REPO_FLAGS,
        lto: false,
    },
    Build {
        name: "portable",
        about: "as dependent crates build, with functions on 64-byte lines",
        rustflags: Some(PINNED),
        lto: false,
    },
    Build {
        name: "portable-lto",
        about: "portable with fat LTO and one codegen unit",
        rustflags: Some(PINNED),
        lto: true,
    },
];

/// The build this binary is, as `--builds` names it at compile time. A
/// plain `cargo run` from the repository root builds `repo`.
fn build_name() -> &'static str {
    option_env!("BURLI_PERF_BUILD").unwrap_or("repo")
}

#[derive(Clone, Copy)]
enum Data {
    /// JSON log lines.
    Text,
    /// Little-endian sensor records: timestamp, id, `f32` value, flags.
    Binary,
    /// Random bytes, which burli stores.
    Random,
    /// Slices spread over every Silesia file, when the corpus is present.
    Silesia,
}

/// Who wrote the streams that decode cases read.
#[derive(Clone, Copy)]
enum Source {
    /// burli at this quality.
    Burli(u8),
    /// Google Brotli C at this quality, with a 4 MiB window. Quality 11
    /// streams use block splits and context modeling, which burli does not
    /// write.
    C(u8),
}

#[derive(Clone, Copy)]
enum Op {
    /// `burli::compress`, one call per input.
    Compress(u8),
    /// One kept `Compressor`, `compress_into` a reused `Vec`.
    Compressor(u8),
    /// `burli::compress_into` a reused `Vec`.
    CompressInto(u8),
    /// A new `StreamEncoder` per input into a `Vec`, fed 16 KiB at a time.
    StreamEncoder(u8),
    /// One kept `StreamEncoder`, a stream per input ended with `reset`, fed
    /// 16 KiB at a time.
    StreamReset(u8),
    /// `burli::decompress`, one call per stream.
    Decompress(Source),
    /// `burli::decompress_into` a reused `Vec`.
    DecompressInto(Source),
    /// `burli::decompress_into_slice` a reused buffer.
    DecompressIntoSlice(Source),
    /// One kept `Decompressor`, `decompress_into` a reused `Vec`.
    Decompressor(Source),
    /// One kept `Decompressor`, `decompress_into_slice` a reused buffer.
    DecompressorSlice(Source),
    /// A new `PushDecoder` per stream, fed 16 KiB at a time, writing through
    /// a 64 KiB buffer into a reused `Vec`.
    PushDecoder(Source),
    /// A new `StreamDecoder` per stream, `read_to_end` a reused `Vec`.
    StreamDecoder(Source),
}

impl Op {
    const fn quality(self) -> Option<u8> {
        match self {
            Op::Compress(q)
            | Op::Compressor(q)
            | Op::CompressInto(q)
            | Op::StreamEncoder(q)
            | Op::StreamReset(q) => Some(q),
            _ => None,
        }
    }
}

struct Case {
    section: &'static str,
    key: &'static str,
    op: Op,
    data: Data,
    len: usize,
}

const fn case(section: &'static str, key: &'static str, op: Op, data: Data, len: usize) -> Case {
    Case {
        section,
        key,
        op,
        data,
        len,
    }
}

/// Every case, named `section.key`. The shapes follow how burli is used:
/// one-shot calls per message or response, contexts kept across messages,
/// `std::io` streams and `PushDecoder` for network bodies, and decoders on
/// both burli's and Google C's streams. Sizes run from 64 B messages to
/// 1 MiB bodies.
#[rustfmt::skip]
fn cases() -> Vec<Case> {
    use Data::{Binary, Random, Silesia, Text};
    use Op::*;
    use Source::{Burli, C};
    vec![
        case("compress_q0", "1k", Compress(0), Text, KIB),
        case("compress_q0", "64k", Compress(0), Text, 64 * KIB),
        case("compress_q0", "1m", Compress(0), Text, MIB),
        case("compress_q1", "64b", Compress(1), Text, 64),
        case("compress_q1", "1k", Compress(1), Text, KIB),
        case("compress_q1", "16k", Compress(1), Text, 16 * KIB),
        case("compress_q1", "1m", Compress(1), Text, MIB),
        case("compress_q2", "4k", Compress(2), Text, 4 * KIB),
        case("compress_q2", "1m", Compress(2), Text, MIB),
        case("compress_q3", "4k", Compress(3), Text, 4 * KIB),
        case("compress_q3", "1m", Compress(3), Text, MIB),
        case("compress_q4", "4k", Compress(4), Text, 4 * KIB),
        case("compress_q4", "1m", Compress(4), Text, MIB),
        case("compress_q5", "64b", Compress(5), Text, 64),
        case("compress_q5", "1k", Compress(5), Text, KIB),
        case("compress_q5", "16k", Compress(5), Text, 16 * KIB),
        case("compress_q5", "1m", Compress(5), Text, MIB),
        case("compress_into", "q1_4k", CompressInto(1), Text, 4 * KIB),
        case("compress_into", "q5_4k", CompressInto(5), Text, 4 * KIB),
        case("compressor", "q1_256b", Compressor(1), Text, 256),
        case("compressor", "q1_4k", Compressor(1), Text, 4 * KIB),
        case("compressor", "q1_64k", Compressor(1), Text, 64 * KIB),
        case("compressor", "q1_64k_bin", Compressor(1), Binary, 64 * KIB),
        case("compressor", "q3_4k", Compressor(3), Text, 4 * KIB),
        case("compressor", "q4_4k", Compressor(4), Text, 4 * KIB),
        case("compressor", "q5_256b", Compressor(5), Text, 256),
        case("compressor", "q5_4k", Compressor(5), Text, 4 * KIB),
        case("compressor", "q5_64k", Compressor(5), Text, 64 * KIB),
        case("stream_encoder", "q1_1k", StreamEncoder(1), Text, KIB),
        case("stream_encoder", "q1_1m", StreamEncoder(1), Text, MIB),
        case("stream_encoder", "q5_1k", StreamEncoder(5), Text, KIB),
        case("stream_encoder", "q5_1m", StreamEncoder(5), Text, MIB),
        case("stream_encoder", "reset_q1_1k", StreamReset(1), Text, KIB),
        case("stream_encoder", "reset_q5_1k", StreamReset(5), Text, KIB),
        case("stream_encoder", "reset_q1_1m", StreamReset(1), Text, MIB),
        case("stream_encoder", "reset_q5_1m", StreamReset(5), Text, MIB),
        case("incompressible", "compress_q0_64k", Compress(0), Random, 64 * KIB),
        case("incompressible", "compress_q1_4k", Compress(1), Random, 4 * KIB),
        case("incompressible", "compress_q5_64k", Compress(5), Random, 64 * KIB),
        case("incompressible", "decompressor_q5_64k", Decompressor(Burli(5)), Random, 64 * KIB),
        case("decompress", "q1_64b", Decompress(Burli(1)), Text, 64),
        case("decompress", "q1_1k", Decompress(Burli(1)), Text, KIB),
        case("decompress", "q1_16k", Decompress(Burli(1)), Text, 16 * KIB),
        case("decompress", "q1_1m", Decompress(Burli(1)), Text, MIB),
        case("decompress", "q5_64b", Decompress(Burli(5)), Text, 64),
        case("decompress", "q5_1k", Decompress(Burli(5)), Text, KIB),
        case("decompress", "q5_16k", Decompress(Burli(5)), Text, 16 * KIB),
        case("decompress", "q5_1m", Decompress(Burli(5)), Text, MIB),
        case("decompress_into", "q5_1k", DecompressInto(Burli(5)), Text, KIB),
        case("decompress_into", "q5_64k", DecompressInto(Burli(5)), Text, 64 * KIB),
        case("decompress_into_slice", "q5_1k", DecompressIntoSlice(Burli(5)), Text, KIB),
        case("decompress_into_slice", "q5_64k", DecompressIntoSlice(Burli(5)), Text, 64 * KIB),
        case("decompressor", "q1_256b", Decompressor(Burli(1)), Text, 256),
        case("decompressor", "q1_4k", Decompressor(Burli(1)), Text, 4 * KIB),
        case("decompressor", "q5_256b", Decompressor(Burli(5)), Text, 256),
        case("decompressor", "q5_4k", Decompressor(Burli(5)), Text, 4 * KIB),
        case("decompressor", "q5_64k", Decompressor(Burli(5)), Text, 64 * KIB),
        case("decompressor", "q5_64k_bin", Decompressor(Burli(5)), Binary, 64 * KIB),
        case("decompressor_slice", "q5_4k", DecompressorSlice(Burli(5)), Text, 4 * KIB),
        case("c_decode", "q5_1k", Decompressor(C(5)), Text, KIB),
        case("c_decode", "q5_64k", Decompressor(C(5)), Text, 64 * KIB),
        case("c_decode", "q11_256b", Decompressor(C(11)), Text, 256),
        case("c_decode", "q11_4k", Decompressor(C(11)), Text, 4 * KIB),
        case("c_decode", "q11_64k", Decompressor(C(11)), Text, 64 * KIB),
        case("c_decode", "q11_1m", Decompressor(C(11)), Text, MIB),
        case("push_decoder", "q5_64k", PushDecoder(Burli(5)), Text, 64 * KIB),
        case("push_decoder", "c_q11_1m", PushDecoder(C(11)), Text, MIB),
        case("stream_decoder", "q1_1m", StreamDecoder(Burli(1)), Text, MIB),
        case("stream_decoder", "c_q11_1m", StreamDecoder(C(11)), Text, MIB),
        case("silesia", "compress_q1_4k", Compress(1), Silesia, 4 * KIB),
        case("silesia", "compress_q1_64k", Compress(1), Silesia, 64 * KIB),
        case("silesia", "compress_q3_64k", Compress(3), Silesia, 64 * KIB),
        case("silesia", "compress_q5_4k", Compress(5), Silesia, 4 * KIB),
        case("silesia", "compress_q5_64k", Compress(5), Silesia, 64 * KIB),
        case("silesia", "decompressor_q1_64k", Decompressor(Burli(1)), Silesia, 64 * KIB),
        case("silesia", "decompressor_q5_64k", Decompressor(Burli(5)), Silesia, 64 * KIB),
        case("silesia", "c_q11_4k", Decompressor(C(11)), Silesia, 4 * KIB),
        case("silesia", "c_q11_64k", Decompressor(C(11)), Silesia, 64 * KIB),
        case("silesia", "c_q11_1m", Decompressor(C(11)), Silesia, MIB),
    ]
}

/// Loose floors for machines without `.perf_hw`. They catch collapses,
/// such as tables cleared per call, not percent-level regressions.
const SMOKE: &[(&str, f64)] = &[
    ("compress_q1.16k_mb_s", 20.0),
    ("compress_q5.16k_mb_s", 5.0),
    ("compressor.q1_4k_mb_s", 20.0),
    ("decompress.q5_16k_mb_s", 50.0),
    ("decompressor.q5_64k_mb_s", 50.0),
    ("c_decode.q11_1m_mb_s", 50.0),
    ("push_decoder.c_q11_1m_mb_s", 50.0),
];

/// SplitMix64: small, seeded, and the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn text(len: usize, seed: u64) -> Vec<u8> {
    const LEVELS: &[&str] = &["info", "info", "info", "debug", "warn", "error"];
    const PATHS: &[&str] = &["items", "users", "orders", "sessions", "metrics"];
    const WORDS: &[&str] = &[
        "request", "served", "from", "cache", "miss", "hit", "user", "session", "timeout", "retry",
        "upstream", "payload", "accepted", "rejected", "queue", "flush", "commit", "batch", "of",
        "records", "after", "the", "slow", "path",
    ];
    let mut rng = Rng(seed);
    let mut ts = 1_731_900_000_000 + seed * 7_919;
    let mut out = String::with_capacity(len + 256);
    while out.len() < len {
        ts += rng.below(40);
        let level = LEVELS[rng.below(LEVELS.len() as u64) as usize];
        let path = PATHS[rng.below(PATHS.len() as u64) as usize];
        let status = [200, 200, 200, 201, 204, 304, 404, 500][rng.below(8) as usize];
        let _ = write!(
            out,
            "{{\"ts\":{ts},\"host\":\"node-{}\",\"level\":\"{level}\",\"path\":\"/api/v1/{path}/{}\",\"status\":{status},\"bytes\":{},\"ms\":{}.{},\"msg\":\"",
            rng.below(24),
            rng.below(100_000),
            rng.below(65_536),
            rng.below(300),
            rng.below(10),
        );
        for i in 0..2 + rng.below(7) {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(WORDS[rng.below(WORDS.len() as u64) as usize]);
        }
        out.push_str("\"}\n");
    }
    let mut out = out.into_bytes();
    out.truncate(len);
    out
}

fn binary(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed);
    let mut ts = 1_731_900_000_000u64 + seed * 7_919;
    let mut value = 20.0f32;
    let mut out = Vec::with_capacity(len + 32);
    while out.len() < len {
        ts += 1_000 + rng.below(16);
        value += (rng.below(201) as f32 - 100.0) / 400.0;
        out.extend_from_slice(&ts.to_le_bytes());
        out.extend_from_slice(&(rng.below(64) as u32).to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
        out.extend_from_slice(&(rng.below(4) as u16).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn random(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed ^ 0x7261_6e64);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        out.extend_from_slice(&rng.next().to_le_bytes());
    }
    out.truncate(len);
    out
}

fn inputs(case: &Case) -> Vec<Vec<u8>> {
    if let Data::Silesia = case.data {
        return silesia(case.len);
    }
    let count = (CASE_BYTES / case.len).clamp(1, MAX_INPUTS);
    (0..count as u64)
        .map(|seed| match case.data {
            Data::Text => text(case.len, seed),
            Data::Binary => binary(case.len, seed),
            Data::Random => random(case.len, seed),
            Data::Silesia => unreachable!(),
        })
        .collect()
}

/// `BURLI_PERF_CORPUS`, or `bench/corpus/silesia`, where `burli_bench`
/// downloads it.
fn corpus_dir() -> PathBuf {
    let mut dir = PathBuf::with_capacity(PATH_CAPACITY);
    match std::env::var_os("BURLI_PERF_CORPUS") {
        Some(path) => dir.push(path),
        None => dir.push(concat!(env!("CARGO_MANIFEST_DIR"), "/corpus/silesia")),
    }
    dir
}

/// The Silesia files missing from the corpus directory.
fn corpus_missing() -> Vec<&'static str> {
    let dir = corpus_dir();
    SILESIA
        .iter()
        .copied()
        .filter(|name| !dir.join(name).is_file())
        .collect()
}

/// The same share of every Silesia file, as `len`-byte slices centered in
/// evenly spaced parts of it. Reads only the slices.
fn silesia(len: usize) -> Vec<Vec<u8>> {
    let dir = corpus_dir();
    let per_file = (CASE_BYTES / SILESIA.len() / len).max(1);
    let read = |path: &Path, inputs: &mut Vec<Vec<u8>>| -> std::io::Result<()> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len() as usize;
        assert!(size >= len, "{} is under {len} bytes", path.display());
        let room = size - len;
        for j in 0..per_file {
            let offset = room * (2 * j + 1) / (2 * per_file);
            let mut slice = vec![0; len];
            file.seek(SeekFrom::Start(offset as u64))?;
            file.read_exact(&mut slice)?;
            inputs.push(slice);
        }
        Ok(())
    };
    let mut inputs = Vec::new();
    for name in SILESIA {
        let mut path = PathBuf::with_capacity(PATH_CAPACITY);
        path.push(&dir);
        path.push(name);
        read(&path, &mut inputs).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    }
    inputs
}

/// Google Brotli C one-shot compression with a 4 MiB window.
fn c_compress(input: &[u8], quality: u8) -> Vec<u8> {
    // SAFETY: plain size arithmetic, no pointers.
    let mut size = unsafe { brotlic_sys::BrotliEncoderMaxCompressedSize(input.len()) };
    let mut out = vec![0u8; size];
    // SAFETY: `input` is readable for `input.len()` bytes and `out` is
    // writable for `size` bytes, which `size` tells the encoder.
    let ok = unsafe {
        brotlic_sys::BrotliEncoderCompress(
            i32::from(quality),
            22,
            brotlic_sys::BrotliEncoderMode_BROTLI_MODE_GENERIC,
            input.len(),
            input.as_ptr(),
            &mut size,
            out.as_mut_ptr(),
        )
    };
    assert_eq!(ok, 1, "Google Brotli C failed");
    out.truncate(size);
    out
}

fn streams(source: Source, inputs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    inputs
        .iter()
        .map(|i| match source {
            Source::Burli(q) => app::compress(i, q),
            Source::C(q) => c_compress(i, q),
        })
        .collect()
}

fn cpu_nanos() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

struct Settings {
    rounds: usize,
    round_ns: u64,
    repeat: usize,
}

/// The fastest of `rounds` rounds, in nanoseconds per call of `f`. Process
/// CPU time leaves out time the VM spent elsewhere.
fn time<F: FnMut()>(settings: &Settings, mut f: F) -> f64 {
    for _ in 0..2 {
        f();
    }
    let mut batch = 1u64;
    loop {
        let start = cpu_nanos();
        for _ in 0..batch {
            f();
        }
        if cpu_nanos() - start >= MIN_BATCH_NS || batch >= 1 << 20 {
            break;
        }
        batch *= 2;
    }
    let mut best = f64::MAX;
    for _ in 0..settings.rounds {
        let mut calls = 0u64;
        let start = cpu_nanos();
        while cpu_nanos() - start < settings.round_ns {
            for _ in 0..batch {
                f();
            }
            calls += batch;
        }
        best = best.min((cpu_nanos() - start) as f64 / calls as f64);
    }
    best
}

struct Measured {
    mb_s: f64,
    /// Input over output bytes, for encode cases.
    ratio: Option<f64>,
}

fn max_len(inputs: &[Vec<u8>]) -> usize {
    inputs.iter().map(Vec::len).max().unwrap_or(0)
}

/// Times `enc`, which returns a new `Vec` per input. Returns nanoseconds
/// per pass and the output bytes of one pass.
fn encode_vec(
    settings: &Settings,
    inputs: &[Vec<u8>],
    mut enc: impl FnMut(&[u8]) -> Vec<u8>,
) -> (f64, usize) {
    use std::hint::black_box;
    let out_bytes = inputs.iter().map(|i| enc(i).len()).sum();
    let ns = time(settings, || {
        for i in inputs {
            black_box(enc(black_box(i)));
        }
    });
    (ns, out_bytes)
}

/// Times `enc` into a reused `Vec`, cleared per input.
fn encode_into(
    settings: &Settings,
    inputs: &[Vec<u8>],
    mut enc: impl FnMut(&[u8], &mut Vec<u8>) -> usize,
) -> (f64, usize) {
    use std::hint::black_box;
    let mut out = Vec::new();
    let out_bytes = inputs
        .iter()
        .map(|i| {
            out.clear();
            enc(i, &mut out)
        })
        .sum();
    let ns = time(settings, || {
        for i in inputs {
            out.clear();
            black_box(enc(black_box(i), &mut out));
        }
    });
    (ns, out_bytes)
}

/// Checks that `dec` restores every input from its stream into a reused
/// `Vec`, cleared per stream, then times it.
fn decode_vec(
    name: &str,
    settings: &Settings,
    inputs: &[Vec<u8>],
    streams: &[Vec<u8>],
    mut dec: impl FnMut(&[u8], &mut Vec<u8>) -> usize,
) -> f64 {
    use std::hint::black_box;
    let mut out = Vec::new();
    for (s, i) in streams.iter().zip(inputs) {
        out.clear();
        let n = dec(s, &mut out);
        assert_eq!(n, i.len(), "{name}");
        assert_eq!(&out, i, "{name}");
    }
    time(settings, || {
        for s in streams {
            out.clear();
            black_box(dec(black_box(s), &mut out));
        }
    })
}

/// As [`decode_vec`], into a reused buffer of the largest input's size.
fn decode_slice(
    name: &str,
    settings: &Settings,
    inputs: &[Vec<u8>],
    streams: &[Vec<u8>],
    mut dec: impl FnMut(&[u8], &mut [u8]) -> usize,
) -> f64 {
    use std::hint::black_box;
    let mut out = vec![0u8; max_len(inputs)];
    for (s, i) in streams.iter().zip(inputs) {
        let n = dec(s, &mut out);
        assert_eq!(&out[..n], i.as_slice(), "{name}");
    }
    time(settings, || {
        for s in streams {
            black_box(dec(black_box(s), &mut out));
        }
    })
}

/// Times one pass over all inputs and returns throughput in MB/s of
/// uncompressed bytes.
fn measure(case: &Case, inputs: &[Vec<u8>], settings: &Settings) -> Measured {
    use std::hint::black_box;
    let name = format!("{}.{}", case.section, case.key);
    let bytes: usize = inputs.iter().map(Vec::len).sum();
    let (ns, out_bytes) = match case.op {
        Op::Compress(q) => encode_vec(settings, inputs, |i| app::compress(i, q)),
        Op::StreamEncoder(q) => encode_vec(settings, inputs, |i| {
            app::stream_compress(i, q, STREAM_CHUNK)
        }),
        Op::StreamReset(q) => {
            let mut enc = app::StreamCompressor::new(q);
            encode_vec(settings, inputs, |i| enc.compress(i, STREAM_CHUNK))
        }
        Op::CompressInto(q) => encode_into(settings, inputs, |i, o| app::compress_into(i, q, o)),
        Op::Compressor(q) => {
            let mut enc = app::Compressor::new(q);
            encode_into(settings, inputs, |i, o| enc.compress_into(i, o))
        }
        Op::Decompress(source) => {
            let streams = streams(source, inputs);
            for (s, i) in streams.iter().zip(inputs) {
                assert_eq!(&app::decompress(s).unwrap(), i, "{name}");
            }
            let ns = time(settings, || {
                for s in &streams {
                    black_box(app::decompress(black_box(s)).unwrap());
                }
            });
            (ns, 0)
        }
        Op::DecompressInto(source) => {
            let streams = streams(source, inputs);
            let ns = decode_vec(&name, settings, inputs, &streams, |s, o| {
                app::decompress_into(s, o).unwrap()
            });
            (ns, 0)
        }
        Op::DecompressIntoSlice(source) => {
            let streams = streams(source, inputs);
            let ns = decode_slice(&name, settings, inputs, &streams, |s, o| {
                app::decompress_into_slice(s, o).unwrap()
            });
            (ns, 0)
        }
        Op::Decompressor(source) => {
            let streams = streams(source, inputs);
            let mut dec = app::Decompressor::new();
            let ns = decode_vec(&name, settings, inputs, &streams, |s, o| {
                dec.decompress_into(s, o).unwrap()
            });
            (ns, 0)
        }
        Op::DecompressorSlice(source) => {
            let streams = streams(source, inputs);
            let mut dec = app::Decompressor::new();
            let ns = decode_slice(&name, settings, inputs, &streams, |s, o| {
                dec.decompress_into_slice(s, o).unwrap()
            });
            (ns, 0)
        }
        Op::PushDecoder(source) => {
            let streams = streams(source, inputs);
            let mut room = vec![0u8; PUSH_ROOM];
            let ns = decode_vec(&name, settings, inputs, &streams, |s, o| {
                app::push_decompress(s, STREAM_CHUNK, &mut room, o).unwrap()
            });
            (ns, 0)
        }
        Op::StreamDecoder(source) => {
            let streams = streams(source, inputs);
            let ns = decode_vec(&name, settings, inputs, &streams, |s, o| {
                app::stream_decompress(s, o).unwrap()
            });
            (ns, 0)
        }
    };
    Measured {
        mb_s: bytes as f64 / ns * 1e3,
        ratio: case.op.quality().map(|_| bytes as f64 / out_bytes as f64),
    }
}

/// `.perf_hw`: `[build.section]` headers and `key=value` lines, `#`
/// comments. Keys come back as `build.section.key`.
fn parse_floors(contents: &str) -> BTreeMap<String, f64> {
    let mut section = String::new();
    let mut floors = BTreeMap::new();
    for line in contents.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name.trim().to_string();
        } else if let Some((key, value)) = line.split_once('=') {
            let value = value
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("bad value in .perf_hw: {line}"));
            floors.insert(format!("{section}.{}", key.trim()), value);
        }
    }
    floors
}

fn hw_path() -> PathBuf {
    std::env::var_os("BURLI_PERF_HW").map_or_else(
        || PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.perf_hw")),
        PathBuf::from,
    )
}

/// Pins the process to `BURLI_PERF_CPU`, by default the last CPU it may
/// run on. `BURLI_PERF_CPU=none` leaves it unpinned.
fn pin() -> String {
    let wanted = std::env::var("BURLI_PERF_CPU").ok();
    if wanted.as_deref() == Some("none") {
        return "unpinned".into();
    }
    // SAFETY: `set` is a plain bitmask that the calls below only read and
    // write within its size.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let size = std::mem::size_of::<libc::cpu_set_t>();
        if libc::sched_getaffinity(0, size, &mut set) != 0 {
            return "unpinned (sched_getaffinity failed)".into();
        }
        let cpu = match wanted {
            Some(cpu) => cpu
                .parse()
                .expect("BURLI_PERF_CPU must be a CPU number or none"),
            None => match (0..libc::CPU_SETSIZE as usize)
                .rev()
                .find(|&c| libc::CPU_ISSET(c, &set))
            {
                Some(cpu) => cpu,
                None => return "unpinned".into(),
            },
        };
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        assert_eq!(
            libc::sched_setaffinity(0, size, &set),
            0,
            "cannot pin to CPU {cpu}"
        );
        format!("cpu {cpu}")
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| {
        v.parse()
            .unwrap_or_else(|_| panic!("{name} must be a number"))
    })
}

struct Options {
    cases: Vec<String>,
    builds: Vec<&'static Build>,
    measure_only: bool,
    list: bool,
    /// Measure one case and print the result for the parent.
    worker: Option<String>,
    suggest: Option<f64>,
    repeat: usize,
    /// The arguments to hand each build's gate.
    passthrough: Vec<String>,
}

fn parse_args() -> Options {
    let mut options = Options {
        cases: Vec::new(),
        builds: Vec::new(),
        measure_only: false,
        list: false,
        worker: None,
        suggest: None,
        repeat: 1,
        passthrough: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().unwrap_or_else(|| panic!("{arg} needs {what}"));
        match arg.as_str() {
            "--builds" => {
                let names = value("build names, such as repo,portable");
                for name in names.split(',') {
                    if name == "all" {
                        options.builds.extend(BUILDS.iter());
                        continue;
                    }
                    let build = BUILDS.iter().find(|b| b.name == name).unwrap_or_else(|| {
                        panic!(
                            "unknown build {name}; builds: all, {}",
                            BUILDS.iter().map(|b| b.name).collect::<Vec<_>>().join(", ")
                        )
                    });
                    options.builds.push(build);
                }
                continue;
            }
            "--case" => {
                let name = value("a name");
                options.passthrough.extend([arg.clone(), name.clone()]);
                options.cases.push(name);
                continue;
            }
            "--repeat" => {
                let n = value("a count");
                options.repeat = n.parse().expect("--repeat needs a count");
                assert!(options.repeat > 0, "--repeat must be positive");
                options.passthrough.extend([arg.clone(), n]);
                continue;
            }
            "--suggest" => {
                let f = value("a fraction, such as 0.95");
                let fraction: f64 = f.parse().expect("--suggest needs a fraction");
                assert!(
                    fraction > 0.0 && fraction <= 1.0,
                    "--suggest takes a fraction in (0, 1]"
                );
                options.suggest = Some(fraction);
                options.passthrough.extend([arg.clone(), f]);
                continue;
            }
            "--worker" => {
                options.worker = Some(value("a case name"));
                continue;
            }
            "--measure-only" => options.measure_only = true,
            "--list" => options.list = true,
            _ => panic!("unknown option: {arg} (see DEVELOPMENT.md, \"Performance gate\")"),
        }
        options.passthrough.push(arg);
    }
    options
}

/// Builds the gate as `build` next to this binary's target directory and
/// returns the binary.
fn build_gate(build: &Build) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // `<target>/release/burli_perf_verify`
    let target = exe
        .parent()
        .and_then(Path::parent)
        .expect("binary under <target>/release");
    let dir = target.join(format!("perf-{}", build.name));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    // From the repository root, so its `.cargo/config.toml` applies.
    cmd.current_dir(&root)
        .args([
            "build",
            "--release",
            "--quiet",
            "--bin",
            "burli_perf_verify",
        ])
        .arg("--manifest-path")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .env("CARGO_TARGET_DIR", &dir)
        .env("BURLI_PERF_BUILD", build.name)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    if let Some(flags) = build.rustflags {
        cmd.env("CARGO_ENCODED_RUSTFLAGS", flags);
    }
    if build.lto {
        cmd.env("CARGO_PROFILE_RELEASE_LTO", "fat")
            .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1");
    }
    eprintln!("building {}: {}", build.name, build.about);
    let status = cmd.status().expect("cannot run cargo");
    assert!(status.success(), "building {} failed", build.name);
    dir.join("release").join("burli_perf_verify")
}

/// Builds and runs the gate once per build, serially. Returns whether every
/// build passed.
fn run_builds(options: &Options) -> bool {
    let bins: Vec<(&Build, PathBuf)> = options.builds.iter().map(|&b| (b, build_gate(b))).collect();
    let mut floors = String::new();
    let mut failed = Vec::new();
    for (build, bin) in bins {
        eprintln!("\n== {}", build.name);
        let mut cmd = Command::new(&bin);
        cmd.args(&options.passthrough)
            .env("BURLI_PERF_CHILD", "1")
            .stderr(Stdio::inherit())
            .stdout(if options.suggest.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        let output = cmd.output().expect("cannot run the gate");
        floors.push_str(&String::from_utf8(output.stdout).unwrap());
        if !output.status.success() {
            failed.push(build.name);
        }
    }
    if let Some(fraction) = options.suggest {
        print!("{}{floors}", floors_header(fraction));
    }
    if !failed.is_empty() {
        eprintln!("\nFAIL in builds: {}", failed.join(", "));
    }
    failed.is_empty()
}

fn floors_header(fraction: f64) -> String {
    format!(
        "# burli perf gate floors for this machine. This file is ignored.\n\
         # {:.0}% of the median throughput, less where runs spread more\n\
         # (down to {:.0}%); ratios as measured.\n",
        fraction * 100.0,
        MIN_KEEP * 100.0
    )
}

/// Worker mode: measures one case once and prints `mb_s ratio` (`-` for
/// decode cases) on stdout.
fn worker(name: &str, settings: &Settings) {
    let all = cases();
    let case = all
        .iter()
        .find(|c| format!("{}.{}", c.section, c.key) == name)
        .unwrap_or_else(|| panic!("no case {name}"));
    pin();
    let inputs = inputs(case);
    let m = measure(case, &inputs, settings);
    match m.ratio {
        Some(r) => println!("{} {r}", m.mb_s),
        None => println!("{} -", m.mb_s),
    }
}

/// Measures `case` in `--repeat` fresh worker processes and returns the
/// median and the spread of their throughputs, `(max - min) / median`.
/// A new process per run leaves no heap from earlier cases and puts the
/// spread across processes, as the checks see it.
fn run_case(case: &Case, settings: &Settings) -> (Measured, f64) {
    let exe = std::env::current_exe().expect("current_exe");
    let name = format!("{}.{}", case.section, case.key);
    let mut runs: Vec<Measured> = (0..settings.repeat)
        .map(|_| {
            let output = Command::new(&exe)
                .arg0(WORKER_ARG0)
                .args(["--worker", &name])
                .stderr(Stdio::inherit())
                .output()
                .expect("cannot run a worker");
            assert!(output.status.success(), "worker failed: {name}");
            let text = String::from_utf8(output.stdout).unwrap();
            let mut fields = text.split_whitespace();
            let mut next = || fields.next().expect("worker output");
            let mb_s = next().parse().unwrap();
            let ratio = match next() {
                "-" => None,
                r => Some(r.parse().unwrap()),
            };
            Measured { mb_s, ratio }
        })
        .collect();
    runs.sort_by(|a, b| a.mb_s.total_cmp(&b.mb_s));
    let spread = (runs[runs.len() - 1].mb_s - runs[0].mb_s) / runs[runs.len() / 2].mb_s;
    (runs.swap_remove(runs.len() / 2), spread)
}

fn main() {
    let options = parse_args();
    let settings = Settings {
        rounds: env_number("BURLI_PERF_ROUNDS", 7) as usize,
        round_ns: env_number("BURLI_PERF_ROUND_MS", 50) * 1_000_000,
        repeat: options.repeat,
    };
    if let Some(name) = &options.worker {
        worker(name, &settings);
        return;
    }
    if !options.builds.is_empty() && !options.list {
        let passed = run_builds(&options);
        std::process::exit(i32::from(!passed));
    }
    let all = cases();
    if options.list {
        for case in &all {
            println!("{}.{}", case.section, case.key);
        }
        return;
    }
    // `--case` takes a section (`compressor`) or one case (`compressor.q1_4k`).
    let missing = corpus_missing();
    let have_corpus = missing.is_empty();
    let selected: Vec<&Case> = all
        .iter()
        .filter(|c| !matches!(c.data, Data::Silesia) || have_corpus)
        .filter(|c| {
            options.cases.is_empty()
                || options
                    .cases
                    .iter()
                    .any(|n| *n == c.section || *n == format!("{}.{}", c.section, c.key))
        })
        .collect();
    assert!(!selected.is_empty(), "no case matches {:?}", options.cases);

    let build = build_name();
    let path = hw_path();
    let (floors, source) = match std::fs::read_to_string(&path) {
        Ok(contents) => (parse_floors(&contents), path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            SMOKE
                .iter()
                .map(|&(k, v)| (format!("{build}.{k}"), v))
                .collect(),
            "smoke floors (no .perf_hw)".to_string(),
        ),
        Err(e) => panic!("cannot read {}: {e}", path.display()),
    };
    let check = !options.measure_only && options.suggest.is_none();
    let placement = pin();
    eprintln!(
        "build {build}; {placement}; {} rounds of {} ms, best of each, median of {} processes; floors: {}",
        settings.rounds,
        settings.round_ns / 1_000_000,
        settings.repeat,
        if check {
            source.as_str()
        } else {
            "not checked"
        },
    );
    if !have_corpus {
        eprintln!(
            "Silesia corpus incomplete in {} (missing {}): skipping silesia cases",
            corpus_dir().display(),
            missing.join(", ")
        );
    }
    if check {
        let unknown: Vec<&String> = floors
            .keys()
            .filter(|k| {
                let known_build = BUILDS
                    .iter()
                    .any(|b| k.starts_with(&format!("{}.", b.name)));
                let known_case = all.iter().any(|c| {
                    BUILDS
                        .iter()
                        .any(|b| k.starts_with(&format!("{}.{}.{}_", b.name, c.section, c.key)))
                });
                !known_build || !known_case
            })
            .collect();
        assert!(unknown.is_empty(), "unknown keys in floors: {unknown:?}");
        if !floors.keys().any(|k| k.starts_with(&format!("{build}."))) {
            eprintln!("no floors for build {build} in {source}");
        }
    }

    let mut failed = Vec::new();
    let mut suggested: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for case in selected {
        let name = format!("{}.{}", case.section, case.key);
        let speed_key = format!("{build}.{name}_mb_s");
        let ratio_key = format!("{build}.{name}_ratio");
        let (mut m, spread) = run_case(case, &settings);
        let below = |m: &Measured| {
            check
                && (floors.get(&speed_key).is_some_and(|&f| m.mb_s < f)
                    || floors
                        .get(&ratio_key)
                        .is_some_and(|&f| m.ratio.is_some_and(|r| r < f)))
        };
        // A miss is measured once more in a new process, keeping the faster
        // run, so one disturbed run does not fail the gate.
        if below(&m) {
            let (again, _) = run_case(case, &settings);
            if again.mb_s > m.mb_s {
                m = again;
            }
        }
        let mut line = format!("{name:<40} {:>10.1} MB/s", m.mb_s);
        if let Some(floor) = floors.get(&speed_key).filter(|_| check) {
            let _ = write!(
                line,
                " (floor {floor:.1}, {:+.1}%)",
                (m.mb_s / floor - 1.0) * 100.0
            );
        }
        if settings.repeat > 1 {
            let _ = write!(line, " spread {:.1}%", spread * 100.0);
        }
        if let Some(ratio) = m.ratio {
            let _ = write!(line, "  ratio {ratio:.3}");
            if let Some(floor) = floors.get(&ratio_key).filter(|_| check) {
                let _ = write!(line, " (floor {floor:.3})");
            }
        }
        if below(&m) {
            line.push_str("  FAIL");
            failed.push(name.clone());
        }
        // With `--suggest`, stdout carries only the floors file.
        if options.suggest.is_some() {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
        if let Some(fraction) = options.suggest {
            // A case whose runs spread widely gets three spreads of room,
            // but keeps at least `MIN_KEEP`.
            let keep = fraction.min(1.0 - 3.0 * spread).max(MIN_KEEP);
            let keys = suggested.entry(case.section).or_default();
            keys.push(format!("{}_mb_s={:.1}", case.key, m.mb_s * keep));
            if let Some(ratio) = m.ratio {
                // Output sizes are deterministic, so ratios need no margin.
                keys.push(format!(
                    "{}_ratio={:.3}",
                    case.key,
                    (ratio * 1000.0).floor() / 1000.0
                ));
            }
        }
    }

    if let Some(fraction) = options.suggest {
        if std::env::var_os("BURLI_PERF_CHILD").is_none() {
            print!("{}", floors_header(fraction));
        }
        for (section, keys) in suggested {
            println!("\n[{build}.{section}]");
            for key in keys {
                println!("{key}");
            }
        }
    }
    if !failed.is_empty() {
        eprintln!("FAIL: {} below floor: {}", failed.len(), failed.join(", "));
        std::process::exit(1);
    }
}
