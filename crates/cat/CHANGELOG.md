# Changelog

## [Unreleased]

## [0.2.12] - 2026-12-31

- Update `burli-encode` to `0.3.10` and `burli-decode` to `0.3.10`.

## [0.2.11] - 2026-12-17

- Update `burli-encode` to `0.3.9` and `burli-decode` to `0.3.9`.

## [0.2.10] - 2026-12-15

- Update `burli-core` to `0.3.4`, `burli-encode` to `0.3.8`, and `burli-decode`
  to `0.3.8`.

## [0.2.9] - 2026-12-12

- Update `burli-core` to `0.3.3`, `burli-encode` to `0.3.7`, and `burli-decode`
  to `0.3.7`.

## [0.2.8] - 2026-10-28

- Update `burli-encode` to `0.3.6`, which keeps hash tables above 16 KiB off
  the stack.

## [0.2.7] - 2026-10-28

- Update `burli-encode` to `0.3.5` and `burli-decode` to `0.3.6`.

## [0.2.6] - 2026-10-28

- Enforce `#![forbid(unsafe_code)]`. The `paranoid` feature has no effect
  today.
- Update `burli-core` to `0.3.2`, `burli-encode` to `0.3.4`, and
  `burli-decode` to `0.3.5`, which forbid unsafe code, decode faster, and
  rework q0 to q5 encoding.

## [0.2.5] - 2026-09-27

- Update `burli-decode` to `0.3.4`, which sizes decoded concat payloads from
  the stream instead of the output limit.

## [0.2.4] - 2026-09-25

- Update `burli-core` to `0.3.1` and `burli-encode` and `burli-decode`
  to `0.3.3` for faster encoding and decoding and the encoder
  distance-ring fix.

## [0.2.3] - 2026-09-10

- Update `burli-encode` and `burli-decode` to `0.3.2` for streaming and
  concat payload decoding fixes.

## [0.2.2] - 2026-08-19

- Add RFC 7932 self-contained-part assembly with local history and byte
  boundaries.

## [0.2.1] - 2026-08-18

- Update burli dependencies to `0.3.0` after the SIMD API removal.

## [0.2.0] - 2026-08-17

- Rename the options API and update fragment assembly to accept owned fragments.
- Replace header magic offsets with named constants.
- Update dependencies to the `0.2.0` burli crates.

## [0.1.0] - 2026-08-16

- Initial public release of concatenable Brotli fragment encode/decode APIs.
