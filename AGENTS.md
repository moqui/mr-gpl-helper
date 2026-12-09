# Agents in mr-gpl-helper

Helper programs for mr-moqui that carry GPL dependencies: one Rust binary, a subcommand per helper. Read
[README.md](README.md) first; the Meshtastic helper's facts are in [docs/meshtastic-facts.md](docs/meshtastic-facts.md)
and its protocol is mr-moqui's `docs/interfaces/Mesh-Helper.md`; the media helper's protocol is mr-moqui's
`docs/interfaces/Media-Helper.md` (types from `moqui-media`).

## The boundary

- This repository is GPL-3.0. mr-moqui (CC0) runs these programs as separate processes and never links them; never
  move code from here into mr-moqui, and never copy mr-moqui's protocol types here: link `moqui-mesh`'s
  `helper::proto` (default features off, `helper-proto` on). A change to the protocol is made in mr-moqui first.
- Every dependency's licence must be GPL-3.0-compatible: `cargo deny check licenses` after adding one.
- Never use "Meshtastic" in a crate, binary, product or domain name; the subcommand name only says what a radio runs.
  Keep the attribution statement in the README.

## Build and test

```sh
cargo test                                   # every test, each well under a few seconds
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo deny check licenses
```

The media helper (`src/media`, feature `media`) links the static FFmpeg of `scripts/build-ffmpeg.sh`: run its tests
and clippy also with `--features media` and `PKG_CONFIG_PATH=<prefix>/lib/pkgconfig` (README, Build and test). Its
tests use the tiny files of `tests/fixtures/media` (keep each well under 100 KB) and make their hostile inputs
themselves. Keep `unsafe_code = "forbid"`: what ffmpeg-next has no safe call for (hardware decoding) is left out.

Use `CARGO_BUILD_JOBS=4`. Tests run against the fake radio (`src/meshtastic/fake.rs`, feature `fake`) over TCP and a
socket pair; unit tests sit beside their module in `<name>_tests.rs`. Never put credential-shaped literals in tests
(build them, as `fake::test_key` does).

## Rules

- Radio input, media files and standard input are untrusted: bounded buffers and lines, no panics, every value checked
  before it goes on a line mr-moqui reads.
- Logs go to standard error only, bounded, and never hold a secret (a channel key, a private key, a password) or a
  message's text; log what happened, a size or an id.
- Standard output is the protocol and nothing else.

## Commits

Plain messages in the style of mr-moqui's: a subject naming the part and what it does, a body that says why. Add
files by path, never `git add -A`; never commit `target/`. End with the co-author line the session gives.
