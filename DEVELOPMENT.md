# Development

Contributor workflow lives here so README can stay user-facing. Use this file
for build, test, release, fuzz, benchmark, and chart-generation commands.

## Build

```bash
cargo build --workspace
cargo build -p burli --no-default-features --features alloc
```

## Test

```bash
cargo nextest run --workspace
cargo test -p burli --no-default-features --features alloc
cargo clippy --workspace --all-targets -- -D warnings
```

Long decoder conformance tests are ignored by default:

```bash
cargo nextest run --profile conformance --release --test burli-google-conformance \
  --run-ignored ignored-only
cargo nextest run --profile conformance --release --test burli-c-brotli \
  --run-ignored ignored-only
```

Focused upstream case:

```bash
BURLI_GOOGLE_BROTLI_CASE=alice29.txt.compressed \
  cargo nextest run --profile conformance --release --test burli-google-conformance \
  --run-ignored ignored-only
```

Exhaustive byte-fragmented upstream stream soak:

```bash
BURLI_GOOGLE_BROTLI_FRAGMENTED_EXHAUSTIVE=1 \
  cargo nextest run --profile soak --release --test burli-google-conformance \
  --run-ignored ignored-only
```

## Releasing

`release-plz` runs on every push to `main`
(`.github/workflows/release.yml`). It opens or updates a release PR,
creates annotated tags after merge, publishes to crates.io, and creates
GitHub releases. Configuration lives in `release-plz.toml`.

Publishing uses crates.io trusted publishing through GitHub Actions OIDC.
Do not add a crates.io token secret.

### Steps

1. **Review the release-plz PR.** Verify semver bumps and dependency versions
   for every affected crate.

2. **Curate changelogs.** Insert a new `## [x.y.z]` section immediately below
   `## [Unreleased]` for each bumped crate and place its release notes there.
   Never rename or modify an existing versioned section.

3. **Bump the WASM package.** Update `jsr/deno.json` and
   `jsr/wasm/Cargo.toml`.

4. **Build and verify.** Run the JSR commands below and any additional release
   audit warranted by the changes.

5. **Merge the release PR after CI passes.** Monitor `release-plz` for crate
   publication and `.github/workflows/jsr.yml` for JSR publication.
   JSR rejects duplicate versions.

6. **Confirm publication.** Verify every intended crate version on crates.io
   and the new package version on each JavaScript registry. Run roundtrips
   against the published packages, including a bundled JSR roundtrip.

```bash
cd jsr
bash build.sh
deno task test
```

Use Deno 2.8.3 or newer for the bundled tests. They cover standalone bundles,
synchronous bytes, and initialization races. Bundled default initialization
runs without file or network permissions.

## Kani

Requires Kani:

```bash
cargo kani -p burli-core --output-format terse
cargo kani -p burli-encode --output-format terse
```

Proofs are per-primitive with targeted bounds. Current harness covers
LSB-first bit extraction, peek/drop reader invariants, and literal encoder
insert command mapping.

## Fuzz

Requires cargo-fuzz:

```bash
cargo fuzz run burli-decode
cargo fuzz run burli-decode-reuse
cargo fuzz run burli-roundtrip
cargo fuzz run burli-push
cargo fuzz run burli-stream
cargo fuzz run burli-differential
```

`burli-stream` drives `StreamEncoder` with options, writes, flushes, and
resets from the input, and checks after each flush that the stream so far
decodes to the input so far.

`burli-differential` decodes each input with burli and with Google's C
decoder from `libbrotli-dev`. Burli must accept what C accepts, with the
same output and stream end, and refuse what C refuses. C refuses a raw
dictionary copy that runs past the dictionary end, which RFC 9841 allows,
so the target skips that input.

The code has no `unsafe`, so targets can build with `--sanitizer none`.
`scripts/overnight_fuzz.sh` does that by default.

## Python Binding

`bindings/python` builds the `burli` Python package with PyO3 and maturin.
It is its own Cargo workspace, outside the root one.

```bash
cd bindings/python
uv venv && uv pip install maturin pytest brotli urllib3
.venv/bin/maturin develop --release
.venv/bin/pytest
cargo clippy --all-targets -- -D warnings
```

The tests compare against Google's `brotli` package and run urllib3 with
burli in its place. `release-python.yml` builds wheels and an sdist on a
`burli-python-v*` tag and publishes them to PyPI through trusted publishing.

## Ruby Binding

`bindings/ruby` builds the `burli` gem with rb-sys, as the zrip and lz4rip
gems do. It is its own Cargo workspace, which patches `burli` to the repo
code; the source gem builds against `burli` from crates.io.

```bash
cd bindings/ruby
bundle install
bundle exec rake
cargo clippy --all-targets -- -D warnings
```

The tests compare against the `brotli` gem. `release-ruby.yml` builds the
source gem and precompiled gems on a `burli-ruby-v*` tag and publishes them to
RubyGems through trusted publishing.

## Node Binding

`bindings/node` builds the `@paddor/burli` npm package with napi-rs.

```bash
cd bindings/node
npm install
npm run build
npm test
cargo clippy --all-targets -- -D warnings
```

The tests compare against `node:zlib`. `release-node.yml` builds the native
modules on a `burli-node-v*` tag, packs each as `@paddor/burli-<platform>`,
and publishes those and `@paddor/burli` to npm through trusted publishing,
with provenance.

## .NET Binding

`bindings/dotnet` builds the `Burli` NuGet package. `native/` is a private
`extern "C"` library that only `src/Native.cs` calls; it is no public C API.

```bash
cd bindings/dotnet
cargo build --manifest-path native/Cargo.toml --release
dotnet run --project tests/Burli.Tests.csproj -p:BurliNativeDir=TARGET_DIR/release
```

`BurliNativeDir` defaults to `native/target/release`. The tests compare
against `System.IO.Compression`. `release-dotnet.yml` builds the native
libraries on a `burli-dotnet-v*` tag, packs them into one package, and
publishes it to NuGet through trusted publishing.

## Performance Gate

`burli_perf_verify` measures throughput and ratio for the ways Bürli is
used: one-shot `compress` at every quality, `compress_into`, a kept
`Compressor`, a new or reset `StreamEncoder` per body, one-shot `decompress`,
`decompress_into`, `decompress_into_slice`, a kept `Decompressor`, a new
`PushDecoder` or `StreamDecoder` per body, and decoding Google Brotli C
streams at qualities 5 and 11, whose block splits and context modeling
Bürli's encoder does not write. Inputs run from 64 B messages to 1 MiB
bodies: generated JSON logs, binary sensor records, random bytes, and slices
of every Silesia file. Each case runs in a fresh worker process pinned to
one CPU and reports the best of 7 rounds; a pass over the 79 cases takes
about 70 s per build. The gate calls Bürli through a library crate
(`bench/app`), so Bürli's generic and `#[inline]` code compiles as it does
in applications. Workers run with a fixed `argv[0]` and fixed-size corpus
paths, so where the binary and the corpus lie does not move their heap.

```bash
cargo run --release --manifest-path bench/Cargo.toml --bin burli_perf_verify -- \
  --builds all
```

Code generation differs between builds, so `--builds` builds the gate several
ways and runs each, serially:

| Build | Flags |
|-------|-------|
| `repo` | the repository's `.cargo/config.toml`: native CPU, 32-byte loop alignment, and the JCC erratum flag on x86-64 Linux; elsewhere also every function on a 64-byte line |
| `portable` | as dependent crates build, but every function on a 64-byte line (`-Cllvm-args=-align-all-functions=6`) |
| `portable-lto` | portable with fat LTO and one codegen unit |

Without the JCC erratum flag, a hot loop's speed on Skylake-family CPUs
depends on its address mod 32, and any code placed before it moves that
address. The portable builds pin every function to a 64-byte line, so a
change elsewhere in the binary cannot move them below their floors.

Without `--builds`, the gate runs as built: from the repository root that
is `repo`.

Floors are per machine and per build, in the ignored `.perf_hw` at the
repository root:

```text
[portable.compressor]
q1_4k_mb_s=153.2
q1_4k_ratio=3.569
```

Keys are `<case>_mb_s` and, for encode cases, `<case>_ratio`. Without the
file, loose smoke floors catch only collapses. To set floors, run a
known-good build on an idle machine and review the file:

```bash
cargo run --release --manifest-path bench/Cargo.toml --bin burli_perf_verify -- \
  --builds all --repeat 5 --suggest 0.95 > .perf_hw
```

`--suggest F` keeps `F` of each case's median throughput, or less for a case
whose `--repeat` runs spread widely: three spreads below the median, but no
less than 85%. Floors only hold for the machine and toolchain they were
measured on; reset them from a known-good build after a toolchain update.

Options: `--builds LIST` (comma-separated, or `all`), `--list`, `--case NAME`
(a section or one case, repeatable), `--repeat N` (median of N worker
processes), and `--measure-only`. `BURLI_PERF_CPU` picks the pinned CPU
(`none` to leave it unpinned), `BURLI_PERF_ROUNDS` and `BURLI_PERF_ROUND_MS`
set the timing, `BURLI_PERF_HW` names another floors file, and
`BURLI_PERF_CORPUS` another Silesia directory. Without all 12 Silesia files
(`burli_bench` downloads them to `bench/corpus/silesia/`), the `silesia`
cases are skipped. Each build goes to `perf-<build>` next to the gate's own
target directory.

Run the gate with `--builds all` before merging encoder or decoder changes
and before each release. A case below its floor is measured once more,
keeping the faster run. To compare two commits more finely than the floors
allow, build the gate for each and run the two binaries alternately with
`--case` and `--repeat`.

## Benchmarks And Charts

Benchmarks are deliberate measurement work, not routine verification. The bench
crate is excluded from the workspace. Use `cargo run --manifest-path
bench/Cargo.toml`; `cargo bench` is not the supported path.

Before publishing new numbers or regenerating checked-in charts:

- run format, tests, and clippy first
- do not run two benchmarks or profilers at the same time
- stop on warnings, timeouts, or suspicious output
- record CPU, compiler flags, target features, corpus list, command, and ratio
- keep benchmark cache files append-only

### Smoke Check

Use short runs only to verify the harness and chart input path:

```bash
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl burli --qualities 0,1,2,3,4,5 --chart-small-only --quick
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --corpus silesia --impl burli --qualities 0,3,5 --quick
```

### Refresh Burli Chart Inputs

Routine chart refresh after Bürli code changes should only re-run `burli`:

```bash
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl burli --qualities 0,1,2,3,4,5
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl burli --qualities 0,1,2,3,4,5 --chart-small-only
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --corpus silesia --impl burli --qualities 0,1,2,3,4,5
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl burli --qualities 0,1,2,3,4,5 --stream whole,16k
```

Re-run external baselines only when asked or when corpus or bench harness
changes:

```bash
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl all --qualities 0,1,2,3,4,5
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl all --qualities 0,1,2,3,4,5 --chart-small-only
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --corpus silesia --impl all --qualities 0,1,2,3,4,5
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl all --qualities 0,1,2,3,4,5 --stream whole,16k
```

The harness lazily downloads pinned corpus files into `bench/corpus/`.
JSONL results append under `~/.cache/burli/`, or under `BURLI_CACHE_DIR` when
set. Treat cache files as local, append-only data. Do not commit them.

Default timing is 30 ms per round, 3 rounds, 1 warmup. `--quick` uses one
30 ms round and no warmup. Use `--target-ms`, `--target-ns`, `--rounds`,
`--warmup`, or matching `BURLI_BENCH_*` env vars for focused work.

`--chart-small-only` restricts small-input runs to the files and sizes used by
the checked-in small charts: Silesia `dickens`, `nci`, `xml`, and `x-ray`,
from 512 B to 1 MiB. It avoids benchmarking every small slice of every corpus
file.

Each small input is up to 64 distinct consecutive slices of one size, and
each timed pass walks all of them. Repeating one slice lets the branch
predictor learn it and distorts results. Sizes and times in small rows are
totals per pass.

`--stream LIST` encodes through each codec's streaming encoder instead of its
one-shot call. `whole` writes each input in one call, then ends the stream. A
size such as `16k` writes that many bytes at a time and flushes after each
write, as a server that sends a body while it is produced. Decode times are
for the streamed output. Stream rows append under `stream/` in the cache dir,
apart from the one-shot rows. Only `stream.svg` reads them.

Default implementation set:

- `burli`
- `rust-brotli`
- `mbrotli`

`--impl all` also includes Google Brotli C 1.2.1, which `brotlic-sys` builds
from source. On x86-64 Linux, `.cargo/config.toml` builds Bürli with
`target-cpu=native`, 32-byte loop alignment, and jumps kept inside 32-byte
windows (the JCC erratum fix costs Skylake-family CPUs up to 12% otherwise),
and passes the same settings to C through `CFLAGS`.
No CLI baseline.

### Render Charts

```bash
cargo run --manifest-path bench/Cargo.toml --bin burli_charts --release -- all
cargo run --manifest-path bench/Cargo.toml --bin burli_charts --release -- \
  scatter-silesia
cargo run --manifest-path bench/Cargo.toml --bin burli_charts --release -- stream
```

`all` renders the web charts and both small-input charts. `scatter-silesia`
and `stream` are separate. With no output dir, charts go under
`doc/charts/<arch>/`.

Generated chart set:

- `summary.svg`
- `scatter.svg`
- `pipeline.svg`
- `matrix.svg`
- `small_encode.svg`
- `small_decode.svg`
- `scatter_silesia.svg`
- `stream.svg`

`small_decode.svg` draws every decoder on the same Google Brotli C stream at
quality 5 (thick) and on its own quality 5 output (thin, from the small encode
rows). The thick lines need the Google-stream decode rows:

```bash
cargo run --manifest-path bench/Cargo.toml --example burli_bench --release -- \
  --impl google-brotli-burli,google-brotli-rust-brotli,google-brotli-mbrotli \
  --qualities 5 --chart-small-only
```

`stream.svg` plots the web corpus through each codec's streaming encoder,
written whole and in 16 KiB writes with a flush after each. Both panels
share one ratio scale.

Review SVG diffs before committing. Only commit chart files that were
intentionally refreshed.

Optional local hardware labels can live in ignored `.chart_hw`:

```text
prefix=Linux VM on a 2018 Mac Mini
cores=6
postfix=performance governor, turbo off
```

The chart tool reads `.chart_hw` from the current dir or parent dir. Env vars
`BURLI_HW_PREFIX`, `BURLI_HW_CORES`, `BURLI_HW_POSTFIX`, and
`BURLI_HW_EXTRAS` override or extend local detection.

Pipeline and matrix charts use stacked seconds/GB:

- compression CPU
- transfer at 100 MB/s
- decompression CPU

Benchmark corpus:

- JavaScript
- CSS
- JSON
- HTML-like text
- Silesia text/code, medium-compressibility data, and low-compressibility data
- tiny slices from 512 B through 1 MiB
- later: HTTP-body captures and malformed/adversarial decode corpus

Measurement rules:

- profile before optimizing
