# Changelog

## [Unreleased]

## [0.1.2] - 2026-12-12

- Depend on `burli` `0.3.9`, whose one-shot encoder runs 46% to 72% faster
  on 2 to 16 KiB inputs at quality 3, 3% to 14% faster on 2 to 8 KiB inputs
  at quality 4, and 18% to 49% faster on 4 to 16 KiB inputs at quality 2,
  with output up to 0.6% larger.

## [0.1.1] - 2026-10-28

- Compression no longer raises `SystemStackError` in fibers, whose machine
  stack is 512 KiB. Quality 2 took up to 608 KiB of stack; compression now
  takes at most 120 KiB.
- Depend on `burli` `0.3.8`.

## [0.1.0] - 2026-10-28

- Add the `burli` gem, with the API of the `brotli` gem: `Burli.deflate`,
  `Burli.inflate`, `Burli::Compressor`, `Burli::Decompressor` with
  `output_buffer_limit:`, `can_accept_more_data`, and `unused_data`,
  `Burli::Writer`, `Burli::Reader`, and `Burli::Error`. Qualities 6 to 11 run
  as 5. Raw dictionaries work for decompression.
