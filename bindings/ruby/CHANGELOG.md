# Changelog

## [Unreleased]

## [0.1.5] - 2026-12-31

- Depend on `burli` 0.3.12. Qualities 1 to 5 store random and already compressed
  data at once, up to 24 times as fast as before on an Apple M5.
- Qualities 1 to 5 compress protobuf messages, such as vector map tiles, and
  other binary records better: tiles come out 5% to 26% smaller at quality 5,
  and take up to 4 times as long.

## [0.1.4] - 2026-12-17

- Depend on `burli` 0.3.11. Built on a 32-bit platform, streaming
  decompression and compression handle streams of more than 4 GiB. They
  failed at 4 GiB. The precompiled gems are 64-bit and work as before.

## [0.1.3] - 2026-12-15

- Build with `burli` 0.3.10. Streaming compression copies from earlier
  blocks, up to the window size back: at qualities 1 to 5, streams written
  whole come out up to 54% smaller, and streams flushed every 16 KiB up to
  73% smaller. Quality 0 streams compress instead of storing their input.
  A stream holds up to 10 MiB at the default window, and without a flush,
  output comes 1 MiB of input at a time. Quality 1 compresses 64-byte
  inputs 21% to 26% faster.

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
