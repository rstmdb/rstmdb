# Fuzzing

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the parsers
that handle untrusted input. This crate is not a workspace member: it needs a
nightly toolchain.

| Target | Input |
|--------|-------|
| `frame_decode` | Raw bytes from a client socket, through `Frame::decode` and the streaming `Decoder` |
| `request_decode` | The JSON payload of a frame, into `Request` / `Response` and each operation's typed params |
| `guard_parse_eval` | `<guard>\0<context JSON>`: guard parsing in strict and legacy mode, then evaluation |
| `wal_record_decode` | The bytes of a damaged WAL segment, decoded as recovery reads it |
| `command_handler` | A request as JSON, through the real `CommandHandler` over one long-lived engine |

```bash
cargo install cargo-fuzz
cd fuzz
cargo +nightly fuzz run guard_parse_eval -- -max_total_time=60
```

A crash is written to `fuzz/artifacts/<target>/`. Reproduce it with
`cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<file>`, then add a
regular unit test for the fix.

`Cargo.lock` is a copy of the workspace lock file plus the fuzzing crates, so
the targets build against the same dependency versions as the server. After
changing the workspace lock file, refresh it with
`cp ../Cargo.lock Cargo.lock && cargo +nightly fuzz build`.

CI (`.github/workflows/fuzz.yml`) runs every target for 30 seconds on pull
requests that touch a parser and for 5 minutes nightly.
