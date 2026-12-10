# Meshtastic client API: facts on paper

What `moqui-gpl-helper meshtastic` rests on, read from the firmware's source, the protobufs and the project's documents
on 2026-12-02, with no radio yet (as mr-moqui's CM0 did for MeshCore, plans/archive/Chat-Mesh.md §6). Each item names
its source; everything under [Open for a radio](#open-for-a-radio) is to be checked on one.

**Sources.** Firmware `v2.8.3.65961e2` (tagged 2026-11-30, marked a pre-release like every 2.8 tag):
`src/mesh/StreamAPI.cpp`, `PhoneAPI.h` and `.cpp`, `Router.cpp`, `ReliableRouter.cpp`, `MeshService.cpp`,
`MeshTypes.h`, `RadioInterface.h`, `mesh-pb-constants.h`, `api/ServerAPI.cpp`, `src/modules/AdminModule.cpp`,
`src/SerialConsole.cpp`, `src/DebugConfiguration.h` ([github.com/meshtastic/firmware](https://github.com/meshtastic/firmware)).
The protobufs as generated in the `meshtastic` crate 0.1.9 (protobufs commit `cb1f893`, 2026-03-22;
[github.com/meshtastic/protobufs](https://github.com/meshtastic/protobufs)). The Python client's
`meshtastic/stream_interface.py` ([github.com/meshtastic/python](https://github.com/meshtastic/python)). The
[client API page](https://meshtastic.org/docs/development/device/client-api/),
[Store & Forward](https://meshtastic.org/docs/configuration/module/store-and-forward-module/),
[licensing and trademark](https://meshtastic.org/docs/legal/licensing/), the
[2.8 post](https://meshtastic.org/blog/lets-talk-about-2-8/) and the MQTT pages cited below.

## The client

- **The `meshtastic` crate** ([github.com/meshtastic/rust](https://github.com/meshtastic/rust), GPL-3.0, 0.1.9 of
  2026-05-25, last commit 2026-11-25, maintained under the Meshtastic organization) ships prost types generated from
  the protobufs, so a build needs no `protoc`. Its client (`StreamApi`) needs Tokio with every feature, passes
  decoded packets through unbounded channels, does not enforce the 512-byte frame limit (a corrupt length waits for up
  to 64 KiB), and at trace level logs whole frame buffers, which hold channel keys during the handshake.
- **Used here:** its types only, default features off (`meshtastic::protobufs`, with prost, `log`, `rand`,
  `thiserror` and `futures-util`). The framing, the handshake, the connection and the translation are this
  repository's own, synchronous on threads, bounded, and never logging a frame. When the crate's protobufs fall behind
  a field the helper needs (2.8's packet signature, below), the choice is a newer crate or generating from a pinned
  copy of the protobufs here.

## Framing

- **A frame** is `0x94 0xC3`, a 2-byte **big-endian** length, then a `ToRadio` or `FromRadio` protobuf of that length
  (`StreamAPI.cpp`). The same over USB serial and TCP.
- **At most 512 bytes** (`MAX_TO_FROM_RADIO_SIZE`, `PhoneAPI.h`). The firmware takes a longer length as corruption and
  goes back to looking for `0x94`; a byte that fails the `0xC3` check may itself be the next `0x94`. The helper's
  decoder does the same, and drops the `0x94` of a bad header to look again inside it.
- **Bytes outside frames** are the radio's debug output on a serial port (when its debug log is on, or before the
  first client). The helper drops them unread.
- **Serial:** 115,200 baud (`SERIAL_BAUD`, `DebugConfiguration.h`). The Python client first writes 32 bytes of
  `0xC3` and waits 100 ms, to wake a sleeping radio and to get a parser left mid-frame back to looking for `0x94`;
  the helper does the same.
- **TCP:** port 4403 (`SERVER_API_DEFAULT_PORT`), no authentication, no TLS. **A new client closes the one connected**
  (`ServerAPI.cpp`), so two programs on one radio take it from each other; a takeover is seen as a lost link.
- **Idle clients** are dropped after 15 minutes without a frame, serial and TCP alike (`SERIAL_CONNECTION_TIMEOUT`,
  `TCP_IDLE_TIMEOUT_MS`). A `heartbeat` keeps a link alive: nonce 0 is answered with a queue status; **nonce 1 makes
  the radio broadcast its node info** (`PhoneAPI.cpp`), so the helper sends 0, every minute.

## The handshake

- The client sends `want_config_id` with a nonce. The radio sends, in its states' order (`PhoneAPI.cpp`):
  `my_info` (our node number), UI data, our own `node_info`, `metadata` (firmware version, `has_pkc`), region
  presets, every `channel`, every `config`, every `moduleConfig`, the other `node_info`s, a file manifest, then
  `config_complete_id` with the nonce; then packets as they come. The client API page says not to rely on the order;
  the helper keys on each message's type and takes the link as up only at its own nonce.
- **Special nonces:** 69420 sends the configuration without the node database, 69421 the node database alone. The
  helper never picks either.
- **`rebooted`** means the radio restarted; the helper asks for the configuration again.
- **Secrets in the handshake:** each channel's PSK, the security configuration's private key (`SecurityConfig`), the
  Wi-Fi password and MQTT password in the network and module configurations. The helper zeroes the frame bytes after
  decoding, zeroes the PSKs and the private key in what it decoded, keeps none of them, and logs no frame.
- **Disconnect:** `ToRadio.disconnect` tells the radio the client is going; the helper sends it when its input closes
  or on `shutdown`.
- **While no client is connected** the radio queues packets for the next one: 8, 16 or 32 by RAM
  (`MAX_RX_TOPHONE`, `mesh-pb-constants.h`).

## Node IDs

- A node is a **32-bit node number**; its text form is `!` and eight lowercase hex digits (`User.id`, `!a1b2c3d4`),
  which is the helper's address. Broadcast is `0xFFFFFFFF`.
- A node number is chosen by the device (from its MAC) and is **not an identity**: anyone can claim one. In 2.8 the
  signature check (`Router.cpp`) accepts a signer's key for a node only when the key's CRC32 is its node number, which
  suggests node numbers derived from keys; to be confirmed.

## PKC direct messages (firmware 2.5 and later)

- Each node has a Curve25519 key pair; the public key travels in `User.public_key` (32 bytes) through node info.
  `DeviceMetadata.has_pkc` says whether the firmware does it.
- **Sending** (`Router.cpp`, `wouldEncryptWithPKC`): the radio itself encrypts a direct message from us to one node
  with PKC when it holds a private key, is not in licensed (ham) mode, and the port is not traceroute, node info,
  routing or position. **In 2.8.3 a direct message to a node whose key it does not hold is refused**
  (`PKI_SEND_FAIL_PUBLIC_KEY`, "refuse legacy DM"). A client may also set `pki_encrypted` with the `public_key` it
  expects: a key that differs from the radio's is refused (`PKI_FAILED`), so it pins the key. The helper does that
  whenever it knows the recipient's key. PKC adds 12 bytes (`MESHTASTIC_PKC_OVERHEAD`) and always uses channel 0.
- **Receiving:** the radio tries PKC on a channel-0 packet addressed to us, with the sender's key from its node
  database (authoritative, or key-proven, never an unverified first sighting); on success it sets `pki_encrypted` and
  copies **the key it decrypted with** into `MeshPacket.public_key` before the packet goes to the client. The helper
  marks a message `pkc` only when it is a direct message to us with `pki_encrypted` and a 32-byte `public_key`, and
  carries that key; a channel message, and a direct message under a channel's key, is never `pkc`.
- **Node info heard over the mesh is unauthenticated:** anyone can send a `NODEINFO_APP` packet claiming any node
  number with any key. The radio applies its own rules before a key enters its node database; the helper takes keys
  only from the radio's own node list (`FromRadio.node_info`) and from a PKC message's decryption key, never from a
  node info packet, so a forged one cannot replace a known key or pin a direct message to the wrong one. **Only the
  key is protected:** a forged node info still renames a known node and changes its role, in the helper as in the
  firmware's own node database, so a name or role is never evidence of who a node is.
- **2.8 signs broadcasts** with the identity key (XEdDSA, `Data.xeddsa_signature`; the 2.8 post). The crate's types
  predate the field, so the helper does not see it; a signed channel message is a later mark for mr-moqui to weigh.

## Limits

- **Text payload:** `DATA_PAYLOAD_LEN` is 233 bytes (the `Constants` enum, the bound of `Data.payload`). On air a
  LoRa frame is at most 255 bytes (`MAX_LORA_PAYLOAD_LEN`) with a 16-byte header, leaving 239 for the encoded `Data`;
  PKC takes 12 more. With `Data`'s own fields (port, length, bitfield, about 7 bytes) that is about 232 bytes of text
  on a channel and 220 in a PKC message; too large is refused as `TOO_LARGE`. A 2.8 signature (64 bytes) would leave
  far less on a channel; whether the firmware signs only what fits is open. **The helper's limit is 200 bytes**, what
  the stock apps allow, for direct and channel text alike (`direct_text_max`, `channel_text_max` in its hello); it
  refuses a longer one with `too_long` and never cuts.
- **Hop limit:** 3 by default (`HOP_RELIABLE`), at most 7 (`HOP_MAX`), set in `LoRaConfig.hop_limit`; the helper
  sends with the radio's configured limit. Hops taken are `hop_start - hop_limit` (firmware 2.3 and later). 2.8 lowers
  hop limits while the channel is congested (the 2.8 post).
- **Transmit queue:** 16 packets (`MAX_TX_QUEUE`), reported in `QueueStatus.maxlen` and `free`.
- **Names:** a long name of at most 39 bytes and a short name of at most 4 (the protobufs' nanopb sizes, 40 and 5
  with the terminator).

## want_ack and routing errors

- **After every packet** a client sends, the radio answers a `QueueStatus` with `mesh_packet_id` set to its id and
  `res` the router's result: 0, a routing error (`TOO_LARGE`, `PKI_SEND_FAIL_PUBLIC_KEY`, ...) or one of its own codes
  32 to 35 (`ERRNO_UNKNOWN`, `ERRNO_NO_INTERFACES`, `ERRNO_DISABLED`, `ERRNO_SHOULD_RELEASE`), which share numbers
  with routing errors (`MeshService.cpp`, `MeshTypes.h`). The helper answers `accepted` on 0 and an `error` otherwise
  (`refused`, or `too_long` for `TOO_LARGE`), and takes a send as accepted after 3 seconds without one.
- **An acknowledgement** is a `ROUTING_APP` packet whose `Data.request_id` is our packet's id and whose `Routing`
  says `error_reason` `NONE`, from the recipient. **An implicit acknowledgement** is our radio hearing a neighbour
  rebroadcast our packet: it stops the retries and reports a `NONE` from our own node number
  (`ReliableRouter.cpp`). **A NAK** is an `error_reason` other than `NONE`, most often `MAX_RETRANSMIT` from our own
  radio after its retries.
- **Acknowledgements are forgeable.** Packet ids travel in the clear in the header, so anyone holding a channel key
  our radio accepts (the default key is public) can send a `NONE` answer for our packet id before the real one.
  2.8 adds an acknowledgement proof for PKC direct messages (`ReliableRouter.cpp`), which the crate's types do not
  carry yet. A `delivered` is the mesh's word, not proof of receipt.
- **The routing errors** (`Routing.Error`): `NONE` 0, `NO_ROUTE` 1, `GOT_NAK` 2, `TIMEOUT` 3, `NO_INTERFACE` 4,
  `MAX_RETRANSMIT` 5, `NO_CHANNEL` 6, `TOO_LARGE` 7, `NO_RESPONSE` 8, `DUTY_CYCLE_LIMIT` 9, `BAD_REQUEST` 32,
  `NOT_AUTHORIZED` 33, `PKI_FAILED` 34, `PKI_UNKNOWN_PUBKEY` 35, `ADMIN_BAD_SESSION_KEY` 36,
  `ADMIN_PUBLIC_KEY_UNAUTHORIZED` 37, `RATE_LIMIT_EXCEEDED` 38, `PKI_SEND_FAIL_PUBLIC_KEY` 39.
- **The helper's `delivery`:** the recipient's acknowledgement is `delivered`; a NAK is `failed` with the error's
  name as the reason (`relayed` with it, if a neighbour was heard passing it on first); an implicit acknowledgement
  alone is `relayed` once `--ack-timeout` (120 s) passes; nothing at all is `failed`, "no acknowledgement in time". It
  keeps at most 8 sends waiting for acknowledgements (`in_flight`), and refuses more with `busy`, as it does when the
  radio's queue has no room.

## Channels and their keys

- Up to 8 channels, index 0 to 7, each `PRIMARY` (index 0), `SECONDARY` or `DISABLED` (`Channel.Role`). A primary with
  an empty name shows as its modem preset's (`LongFast`); the helper does the same, and finds a channel by index or by
  that name, either case. The names `admin`, `serial` and `gpio` have firmware meanings.
- **The PSK:** empty for none, 1 byte for one of the well-known default keys (1 is the public default), 16 or 32
  bytes for AES-128 or AES-256. Anyone with a channel's key reads it and can send as any node number on it.
- **The helper never carries a key:** `list_channels` answers index, name and role.

## DeviceMetrics

`battery_level` (0 to 100, **101 on outside power**), `voltage`, `channel_utilization` (percent of the channel's
time in use, by all senders, as this radio measures it), `air_util_tx` (percent of the last hour this radio spent
sending), `uptime_seconds`; each optional. They come in `TELEMETRY_APP` packets (`Telemetry.device_metrics`) and in
`NodeInfo.device_metrics`, our own radio's included. The helper passes them on checked: a level over 101 is 101, a
utilisation is clamped to 0 to 100, a voltage outside 0 to 100 or not finite is left out.

## Admin over the client API

`set_owner` (names) and `set_fixed_position` go as an `AdminMessage` on `ADMIN_APP` to our own node number. A packet
from a client has `from` 0, and the radio takes admin from such a local client **without a session key**
(`AdminModule.cpp`); the session passkey is for remote admin. Builds with `MESHTASTIC_PHONEAPI_ACCESS_CONTROL` first
want the connection unlocked with a passphrase, which the helper does not do.

## Store and forward

A module on ESP32 radios with PSRAM, as a router or with `store_forward.is_server`: it keeps text messages it hears
(about 11,000 records), and returns up to 25 from the last 240 minutes to a client that asks (a direct message `SF`
to it, or by connecting to it directly, since 2.4); not on the default public channel. Whether it keeps direct
messages is not said. The protobufs also carry a newer `StoreForwardPlusPlus`, not read here. The helper does not use
either; mr-moqui's server keeps its own history.

## JSON over MQTT

Removed. Protobufs PR #890 (April 2026) marks `MQTTConfig.json_enabled` deprecated and ignored, the Android and
Apple app documents say JSON output is gone from the firmware, and the 2.8.0 release notes (as relayed by
[newreleases.io](https://newreleases.io/project/github/meshtastic/firmware/release/v2.8.0.47db0e3); not confirmed on
the release page itself) say the JSON library left the firmware builds and stays only in `meshtasticd`
([MQTT, Apple](https://meshtastic.org/docs/software/apple/user/mqtt/),
[MQTT, Android](https://meshtastic.github.io/Meshtastic-Android/en/user/mqtt)). Not a way for mr-moqui to reach a
radio.

## Open for a radio

- Every fixture of the fake radio against frames recorded from a radio: the handshake's order and content, a PKC
  direct message's `public_key`, the queue status after each packet, an acknowledgement's and a NAK's `from`.
- Whether opening the serial port resets ESP32 boards (DTR/RTS), and whether the wake bytes are needed on nRF52.
- How many retries a direct message gets and how long they take on each preset, so `--ack-timeout` fits; whether a
  multi-hop direct message gets its real acknowledgement after an implicit one (`ReliableRouter.cpp` notes that the
  implicit one clears the entry, so a later proof reads as absent).
- The real text limits with PKC and with 2.8's signatures; whether the radio signs a channel message that does not
  leave room.
- Whether 2.8's node numbers are derived from keys, and what that gives the trust mark.
- A TCP takeover by the stock app while the helper is connected, and back.
- What the radio queues for the helper while it is away, and how much of it arrives after a reconnect.
- `set_owner` and `set_fixed_position` from the helper on a stock radio, and a radio built with phone API access
  control.
