# mr-gpl-helper

Helper programs for [mr-moqui](https://github.com/moqui/mr-moqui) that carry GPL and similarly licensed dependencies,
kept out of mr-moqui's own binaries. mr-moqui is CC0 and never links GPL code; where a feature needs a GPL library
(a radio's client API, for one), the code that links it lives here, in one binary with a subcommand per helper, and
mr-moqui runs it as a separate process.

Helpers:

- [`meshtastic`](#meshtastic): a radio running Meshtastic, over USB serial or TCP, for Chat's Mesh.

## The GPL boundary

- This repository is **GPL-3.0** ([LICENSE](LICENSE)); so is every binary built from it.
- mr-moqui **starts the helper as a program** and talks to it over standard input and output in JSON lines; it never
  links it. The helper's standard error is its log.
- The protocol is mr-moqui's (CC0): the types come from mr-moqui's `moqui-mesh` crate (`helper::proto`, feature
  `helper-proto`), which this program links, so both sides share one definition. A CC0 crate may be linked into GPL
  code; nothing flows the other way. See mr-moqui's `docs/interfaces/Mesh-Helper.md`.
- `deny.toml` lists the licences allowed here, all GPL-3.0-compatible: `cargo deny check licenses`.

## Install

mr-moqui's packages do not bundle it. Two ways to have it:

- **With mr-moqui's build.** `./moq build` in a mr-moqui checkout keeps this repository at `helpers/mr-gpl-helper`
  (ignored by mr-moqui's git, kept in lockstep by `./moq git pull`), builds it whenever the build includes the mesh,
  and puts `mr-gpl-helper` beside the `moqui` binary, where the server looks first. `./moq build --no-gpl-helper`
  leaves it out.
- **On its own:** `cargo install --git https://github.com/moqui/mr-gpl-helper`, then the server finds it on the
  `PATH`, or where the conf setting `chat/mesh@helper-command` names it.

## Build and test

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo deny check licenses
```

`scripts/build-ffmpeg.sh [--h264] <prefix>` builds the static FFmpeg the media helper is to link, from pinned and
checksummed tarballs, starting from `--disable-everything` with an explicit enable list (the script's header says what
it needs and does).

The toolchain is pinned in `rust-toolchain.toml`, matching mr-moqui's. `moqui-mesh` (the helper protocol's types,
CC0) is a git dependency pinned to a mr-moqui revision, so this repository builds on its own; built from a mr-moqui
checkout, moq patches it to that checkout's `crates/moqui-mesh` so both sides speak the same protocol. Move the pin
forward when the protocol changes: edit the `rev` in `Cargo.toml`, then `cargo update -p moqui-mesh`.

## meshtastic

```sh
mr-gpl-helper meshtastic --serial /dev/ttyACM0
mr-gpl-helper meshtastic --tcp 192.168.1.40          # port 4403 by default
mr-gpl-helper meshtastic --tcp radio.local:4403 --ack-timeout 90 -v
```

- `--serial <path>`: the radio's USB serial port, at 115,200 baud. `--tcp <host[:port]>`: its Wi-Fi or Ethernet API
  port. One of the two.
- `--ack-timeout <secs>`: how long a direct message waits for its acknowledgement (default 120).
- `-v`, `--verbose`: debug lines in the log too.
- Exit status: 0 when its standard input closed or mr-moqui said `shutdown`, 1 for bad arguments, 2 when mr-moqui's
  hello named no protocol version it speaks, 3 when its standard output closed.

It connects, asks the radio for its configuration and node list, and then translates between the radio's client API
and mr-moqui's helper protocol: the radio's identity (node number as `!xxxxxxxx`, names, public key), its nodes as
contacts, its channels (index, name and role, never a key), text messages each way (direct, with PKC when the
recipient's key is known, and on a channel), delivery outcomes from the mesh's acknowledgements, positions, device
metrics, and the radio's name and fixed position. A lost link is reported and reconnected with backoff. It exits
when its standard input closes. The facts it rests on, and what is still to be checked on a radio, are in
[docs/meshtastic-facts.md](docs/meshtastic-facts.md).

- **TCP takes the radio from others.** A radio serves one TCP client at a time, and a new one closes the last: the
  stock app connecting over Wi-Fi takes the radio from the helper, and the helper's reconnect takes it back. The
  reconnect backs off (1 s doubling to 60 s, reset only after a minute up) so the two do not fight every second;
  run one client per radio.
- **Trust in `pkc`.** A `pkc` message is one the radio decrypted with the sender's key, and the helper reports the
  key the radio says. That is only as trustworthy as the link to the radio: USB serial is the trusted link; TCP has
  no authentication or encryption, so over it `pkc` is as good as the LAN. A message that came through an MQTT
  gateway is never `pkc`, and keys heard in node info over the mesh are never taken (only the radio's own node list
  and a PKC message's decryption key are).
- `set_position` sets the radio's fixed position; its `precision_m` is not sent (the radio blurs what it broadcasts
  by its own channel settings).

Nothing secret reaches mr-moqui or the log: the channel keys, the radio's private key and the Wi-Fi and MQTT
passwords, which the radio sends during its handshake, are dropped, and message text is never logged. They are also
zeroed in the helper's memory, as a best effort: the frames and the decoded messages are, but not every copy an
allocator or a library may have made on the way.

Meshtastic® is a registered trademark of Meshtastic LLC. Meshtastic software components are released under various
licenses, see GitHub for details. No warranty is provided - use at your own risk.

The subcommand's name, `meshtastic`, says what the radio runs, as descriptive use; it is not the name of this program
or of any product of ours.
