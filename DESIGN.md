# Design

This document describes implemented internals only.

## Scope

Bürli decodes standard Brotli streams with window sizes 10 through 24. It
rejects large-window streams. The encoder writes standard Brotli streams for
qualities 0 through 5. Qualities 6 through 11 are accepted by option parsing but
return `Unsupported` at encode time.

## API Layers

The public crate exposes four layers:

- one-shot helpers: `compress`, `decompress`, and slice/append variants;
- reusable contexts: `Compressor` and `Decompressor`;
- `PushDecoder`, which takes its input and output in pieces;
- `std::io` wrappers: `StreamEncoder` and `StreamDecoder`.

Reusable contexts keep internal work buffers between calls. The compressor keeps
match-finder tables, bit-writer capacity, and a scratch buffer for slice output.
The decompressor keeps its prefix code tables. It decodes into an empty `Vec` in
place, and into a scratch buffer for appends and slices, so failed decodes do
not partially modify caller buffers. `heap_size` on both reports what they hold.

## Bit I/O

`BitReader` reads Brotli's little-endian bit stream from an immutable byte
slice. It keeps the unread input as a shrinking slice, so a refill tests one
length. Checked methods validate width and remaining input. Trusted methods are
hidden and used only after nearby code has proven enough input bits.

`BitWriter` accumulates pending bits in a 64-bit buffer and flushes full bytes
into an owned `Vec<u8>`. Encoder entry points clear and reuse the same writer in
stateful contexts.

## Decoder

The decoder starts by reading the Brotli window bits, then loops over
meta-block headers:

- `LastEmpty` validates final padding and finishes;
- `Metadata` skips metadata bytes;
- `Uncompressed` byte-aligns and copies literal bytes;
- `Compressed` delegates to the compressed meta-block decoder.

Compressed meta-block decoding reads block category metadata, literal,
command, and distance prefix codes, then executes the command stream. Output
limit checks happen before each meta-block body can grow the output.

The command loop writes into zeroed room past the decoded bytes, as a slice.
The output grows 64 KiB at a time, up to the meta-block end plus 32 bytes of
slack, so writes need no capacity checks and the zeroed lines are still cached
when the loop writes them. Block counts, the current command code, the
distance codes, and the literal context map and mode live in locals and
change only at block switches.

## Huffman Tables

Prefix codes are canonical Huffman codes. The codes of one alphabet in a
meta-block share one buffer: a 256-entry root per code, then second-level
tables for codes longer than 8 bits. An entry packs a symbol and its code
length. A root entry for longer codes packs the offset of their second-level
table and its total width. A single-symbol code fills its root with
zero-length entries, so it decodes like any other code.

Reading code lengths links the symbols of each length into a list in symbol
order. That is canonical order, so building a table walks the lists, with no
length array and no sort. The root fills to the width of its longest code and
then doubles. Second-level sizes come from the length counts first, so the
buffer grows once per code.

The one-shot decoder reads the codes of each meta-block into the buffers of
the one before, and a `Decompressor` keeps them across streams. Each code
writes its whole root and appends its second-level tables, so the buffers
need no zeroing, and short streams make no table allocations after the
first.

A meta-block of 4 KiB or more with one literal code also builds a 10-bit root
when codes longer than 8 bits cover over 1/8 of the code space. Binary data
has many 9- to 11-bit literal codes, and each second-level lookup costs a
mispredicted branch. Literal context maps that pick the same tree for all 64
contexts decode like a single code.

The hot decode path reads the root entry for the low buffered bits, follows a
second-level entry for long codes, drops the code length, and returns the
symbol. Roots are fixed-size arrays indexed by masked bits, so lookups need no
bounds checks. Bits past the input end read as zero, and the decoder checks
the code length against the bits left.

## Backward Copies

The decoder tracks Brotli's four-entry recent-distance ring. Distance symbols
resolve either to direct distances or recent-distance transforms. One test
sends a distance within both the output and the window to the copy. Every
other distance takes a cold path, which resolves dictionary references and
rejects the rest, zero included.

Copy execution:

- a copy of up to 32 bytes that does not overlap its source moves one whole
  16- or 32-byte window; bytes past the copy land in room that later writes
  replace;
- longer non-overlapping copies use `copy_within`;
- overlapping copies repeat the pattern in 16- or 8-byte chunks; distance 1
  fills, and distances 2 to 7 first write the pattern up to 8 bytes or more.

## Dictionaries

Dictionary references resolve through the shared Brotli dictionary table and
transform code. The transform path validates length classes and UTF-8-sensitive
uppercase transforms before appending bytes.

A table built at compile time holds each transform's prefix and suffix
inline. With room past the word, the prefix, word, and suffix move as fixed
8-, 24-, and 8-byte windows. Each window runs into bytes that the next part
or later output replaces, as short backward copies do.

Raw LZ77 prefix dictionaries are supported on decode. They are kept separate
from the output ring. Distances in the range after the normal backward window
copy from the raw dictionary suffix first, then continue into the beginning of
the regular LZ77 window if the copy length crosses the dictionary end. Static
dictionary distance IDs are shifted by the raw dictionary length, matching the
shared Brotli dictionary rules.

Serialized shared dictionaries and custom static word/transform dictionaries
are not implemented.

## Encoder

The encoder writes one or more meta-blocks followed by the final empty
meta-block. If a compressed plan is not smaller than stored output, the encoder
falls back to a stored stream.

Quality policy is intentionally narrow:

- q0: fastest path, one pass, sampled literal codes, literal-only or stored
  blocks for low-compressibility input;
- q1: two passes, with Huffman codes from the counts of the commands;
- q2..q4: progressively denser sparse match collection;
- q5: densest implemented scalar path with static dictionary matching.

All q0..q5 outputs use the same standard Brotli format and the same decoder.
Tuning constants live in the encoder tuning module so quality behavior can be
swept without changing match-finder code.

### q0 One-Pass Encoder

q0 writes meta-blocks of up to 64 KiB in one pass, like Google's fast
fragment encoder. It writes each match as soon as it finds it, so there is
no command buffer and no second pass:

- The literal code comes from the byte counts of the whole input, taken
  before matching. The code builder works only on the byte values that
  occur.
- Commands and distances use fixed codes whose headers are stored as bits:
  a flat code up to 4 KiB, and two codes tuned on Silesia and web data for
  inputs up to 16 KiB and 64 KiB. Each takes Brotli's combined
  insert-and-copy symbols.
- The hash table holds `u16` positions and grows with the input, with an
  odd number of index bits as in Google's encoder.
- Output goes through a sink with a bound on its size. When the meta-block
  would come out longer than the input, the encoder rewinds and stores it.
- Inputs that the low-compressibility sampler rejects are stored without
  matching.

One-shot q0 calls on inputs of up to 64 KiB skip the encoder workspace.

Longer inputs take one-pass meta-blocks of 256 KiB, which copy from earlier
ones:

- The literal code comes from a sample of every 29th byte of the block.
- Command and distance codes come from the counts of the block before,
  with every symbol of a fixed long-input code counted once more so that
  each has a code. The first block, and the first after stored ones, start
  from counts made from that fixed code.
- The hash table holds 2^15 `u32` entries that keep the low 18 bits of a
  position, so copies reach back up to 256 KiB with no distance check.
- Blocks that look incompressible take a literal-only meta-block. Its
  code comes from the first 64 bytes of each KiB and has codes of at most
  11 bits, so five literals go out in one 64-bit store. Blocks whose
  sample saves less than 1 in 32 bits by its entropy are stored, and runs
  of them go out as one stored meta-block.

This needs a window of at least 256 KiB. With a shorter one, the one-pass
encoder writes meta-blocks of up to 64 KiB, one per window.

### q1 Two-Pass Encoder

q1 inputs of up to 64 KiB take two passes. The q1 matcher collects commands
with combined insert-and-copy symbols and counts literals, commands, and
distances as it goes. Each alphabet then gets a Huffman code from its
counts, and the commands go out in one pass.

Longer inputs take a matcher like q0's, with whole `u32` positions and
copies up to 256 KiB back. It pushes each command into the token writer
below, which ends meta-blocks by symbol count. Text takes matches of 6 bytes
and more, with a table of 2^16 positions. Input with more than 1 in 12 of
4096 sampled bytes zero takes 5-byte matches and 2^15 positions, as binary
code and data repeat shorter strings. Larger tables or more positions per
copy would compress text past q2.

### Token Writer

The q2 to q5 collectors and the q1 matcher for long inputs push each token
into a writer as they find it, so no list of all tokens is kept. The writer
packs a token into a 24-byte command with its symbols and extra bits and
counts its literals, command, and distance. Once a meta-block holds a
symbol limit of literals and commands, each alphabet gets a Huffman code
from its counts, and the commands go out in one pass through a bit sink
sized from those counts. q2 meta-blocks of up to 1024 commands use fixed
command and distance codes instead.

### Small Inputs

q3 inputs of up to 16 KiB and q4 inputs of up to 8 KiB take hash tables sized
for their positions: 2^13 and 2^14 `u32` entries. A one-shot call then
neither zeroes nor faults in a table many times its input, and its workspace
stays below glibc's 128 KiB mmap threshold, so each call does not map fresh
pages. One-shot q2 inputs from 4 KiB up to 16 KiB take the q3 matcher without
lazy matching and its small table. Above 8 KiB, the smaller q4 table lost
ratio and gained no speed. q5 keeps its tables: an extra collector instance
kept LLVM from inlining the q5 collectors of larger inputs, which then ran up
to 5% slower.

### Low-Compressibility Literals

Samples at a fixed step tell which blocks may be low-compressibility data: few
repeats, few zero bytes, and little text. They miss repeats whose distance is
not a multiple of the step, as in protobuf messages (vector map tiles) and
binary records. Below the sizes at which q1 to q5 store such blocks for speed,
and at q0, these samples decide alone.

From those sizes up, blocks they flag get a second look, which first counts
equal bytes among 256 samples. Bytes spread as evenly as random ones have no
repeats worth finding, and very unevenly spread ones, as in x-ray images, do
well with literal codes alone. The rest are searched for repeats in up to 16
windows of 2 KiB. The search picks 6-byte strings by their hash, so a string
and its repeat are both picked or both not. Blocks with at least 6% repeats,
or 8% from 64 KiB up, are matched as usual.

Of the blocks still flagged, those of 4 KiB and more whose bytes are spread
evenly, alone and in pairs, are stored at once. Trying literal codes on them
first took most of their time: on an Apple M5, random blocks of 1 MiB now
encode at 50 GB/s at q1 instead of 2 GB/s.

The others take literal-only meta-blocks. From 64 KiB up at q1 to q5, literals
are coded by the top six bits of the byte before, as binary data such as
16-bit samples often depends on it. The 64 context histograms merge greedily
into at most 2, 3, 4, 16, or 64 codes by quality, always the pair whose merge
costs the fewest estimated bits: first among neighboring contexts, then at q4
and q5 among all pairs. q1 counts only the first 128 bytes of each KiB, which
keeps it faster than q2, and stores meta-blocks whose literals would take more
bytes than the block. The literals go out through the same writer as q0's,
with the code of each from a table by code and literal.

## Entropy Coding

Literal, command, and distance streams are converted to Brotli prefix codes.
Small symbol sets use simple prefix-code encoding when possible. Larger sets use
canonical code lengths built from observed frequencies and then serialize the
code-length tree.

## Streaming

`StreamEncoder` buffers input until the configured block size, 1 MiB by
default, and encodes each block when it fills, on `flush`, and at the end of
the stream. Blocks of 1 MiB cost fewer codes than blocks of 64 KiB: q0 long
streams encode up to 13% faster with them, and q1 up to 5%. It keeps the
encoder workspace and bit writer across writes.
`finish` encodes buffered input, writes the final empty meta-block, and
returns the wrapped writer. `reset` does the same, then starts the next stream
into a new writer with the same workspace and buffers.

Blocks copy from the stream before them, as one-shot meta-blocks copy from
earlier input. The encoder keeps the encoded input in a window buffer ahead of
the buffered block, and each quality has a history matcher whose hash tables
carry over from block to block: q0 the long one-pass matcher, q1 the long
two-pass matcher, and q2 to q5 their large-input matchers with fixed table
sizes. Tables start empty with each stream. Once the window holds more than
two Brotli windows of encoded input, the encoder drops the front, keeping at
least one window, and moves the table positions back by as much. Drops come
in multiples of 256 KiB, as q0 entries keep only the low 18 bits of their
positions. Each byte then moves about once. A stream that ends within its
first block takes the one-shot path, with the table sizes and small-input
paths of its length. At q0, a first block that a flush cuts short takes the
fixed codes that one-shot input of its length takes, as codes from counts
cost more to write than a short block saves, and hashes into the long
matcher's table for the blocks after it.

`PushDecoder` decodes in steps from the input it has taken: the stream
header, each meta-block header, stored and metadata bytes, and each
compressed meta-block. A step that runs out of input fails with the
end-of-input error and leaves the decoder at its last checkpoint, and the
decoder takes up to 64 KiB more of the caller's input. A compressed
meta-block reads its header whole, then its prefix codes one at a time, then
runs a command loop that can stop and go on. While more than 128 input bits
remain, the loop runs like the one-shot loop. Below that, it takes a
checkpoint before each command header, distance, block switch, and literal
that may run out, so a step decodes again only the part that ran out. Input
split in any way decodes in linear time.

The loop decodes into the history buffer, and the decoder writes out what
it decoded up to the last checkpoint, also within a meta-block. The loop
stops at the first command boundary past the caller's output room. Between
meta-blocks, the decoder drops written history past the window once that is
at least half the buffer. When it stops for output room or at the stream
end, it hands back input past the last checkpoint, so bytes after the stream
stay with the caller. After a failure other than the input end, it writes
the output up to the failure before it returns the error.

`StreamDecoder` runs a `PushDecoder` on 8 KiB reads from the wrapped reader.

## Safety

No crate has `unsafe`; every crate is `#![forbid(unsafe_code)]`. The
`paranoid` feature has no effect today. If a later release adds `unsafe` for
speed, builds with `paranoid` leave it out.
