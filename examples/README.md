# Examples

Run one with `cargo run --example <name>`.

| Example | Shows |
|---|---|
| [`quickstart`](quickstart.rs) | one-shot calls, reusable contexts, streams |
| [`many_messages`](many_messages.rs) | one compressor, decompressor and stream encoder for many short messages |
| [`untrusted`](untrusted.rs) | output limits, slices and validation for untrusted input |
| [`push`](push.rs) | input in pieces and a fixed output buffer, without `std::io` |
