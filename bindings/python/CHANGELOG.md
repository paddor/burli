# Changelog

## [Unreleased]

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
