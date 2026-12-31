# Changelog

## [Unreleased]

## [0.1.5] - 2026-12-31

- Build with `burli` 0.3.12. Qualities 1 to 5 store random and already compressed
  data at once, up to 24 times as fast as before on an Apple M5.
- Qualities 1 to 5 compress protobuf messages, such as vector map tiles, and
  other binary records better: tiles come out 5% to 26% smaller at quality 5,
  and take up to 4 times as long.

## [0.1.4] - 2026-12-17

- Build with `burli` 0.3.11. Built from the sdist on a 32-bit platform,
  streaming decompression and compression handle streams of more than
  4 GiB. They failed at 4 GiB. The prebuilt wheels are 64-bit and work as
  before.

## [0.1.3] - 2026-12-15

- Build with `burli` 0.3.10. Streaming compression copies from earlier
  blocks, up to the window size back: at qualities 1 to 5, streams written
  whole come out up to 54% smaller, and streams flushed every 16 KiB up to
  73% smaller. Quality 0 streams compress instead of storing their input.
  A stream holds up to 10 MiB at the default window, and without a flush,
  output comes 1 MiB of input at a time. Quality 1 compresses 64-byte
  inputs 21% to 26% faster.

## [0.1.2] - 2026-12-12

- Build with `burli` 0.3.9, whose one-shot encoder runs 46% to 72% faster on
  2 to 16 KiB inputs at quality 3, 3% to 14% faster on 2 to 8 KiB inputs at
  quality 4, and 18% to 49% faster on 4 to 16 KiB inputs at quality 2, with
  output up to 0.6% larger.

## [0.1.1] - 2026-10-28

- Compression takes at most 120 KiB of stack, down from 608 KiB.

## [0.1.0] - 2026-10-28

- Add the `burli` Python package, with the API of Google's `brotli` module:
  `compress`, `decompress`, `Compressor`, `Decompressor` with
  `output_buffer_limit` and `can_accept_more_data()`, `error`, and the
  `MODE_*` constants. Qualities 6 to 11 run as 5. Wheels use the stable ABI
  for Python 3.9 and later.
