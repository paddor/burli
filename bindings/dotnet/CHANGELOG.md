# Changelog

## [Unreleased]

## [0.1.2] - 2026-12-12

- Build with `burli` 0.3.9, whose one-shot encoder runs 46% to 72% faster on
  2 to 16 KiB inputs at quality 3, 3% to 14% faster on 2 to 8 KiB inputs at
  quality 4, and 18% to 49% faster on 4 to 16 KiB inputs at quality 2, with
  output up to 0.6% larger.

## [0.1.1] - 2026-10-28

- Compression no longer overflows the stack of .NET 8 threads on macOS,
  which have 512 KiB. Quality 2 took up to 608 KiB; compression now takes
  at most 120 KiB.

## [0.1.0] - 2026-10-28

- Add the `Burli` NuGet package, with the API of the Brotli types of
  `System.IO.Compression`: `BrotliStream`, `BrotliEncoder`, `BrotliDecoder`,
  and `BrotliCompressionOptions`. Qualities 6 to 11 run as 5.
