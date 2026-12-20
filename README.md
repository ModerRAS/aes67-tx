# aes67-tx

[![CI](https://github.com/ModerRAS/aes67-tx/actions/workflows/ci.yml/badge.svg)](https://github.com/ModerRAS/aes67-tx/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/aes67-tx.svg)](https://crates.io/crates/aes67-tx)
[![docs.rs](https://img.shields.io/docsrs/aes67-tx)](https://docs.rs/aes67-tx)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

A standalone Rust library for the **sender** side of an AES67 / RTP audio stream.
It was extracted from the AES67 output backend developed in NativeSpatialPipe
(upstream PR #1, `ModerRAS/aes67-stack`, commit `f895635`) and reorganised as a
reusable crate with a safe Rust API, validated configuration and no dependency
on NativeSpatialPipe.

The library owns the complete transmit path: a PTPv2 follower for the media
clock, RTP/L16/RTP/L24 packetization, the exact packet grid and pacing, the PCM
ring and sample-clock servo, SDP generation and optional SAP announcements.
It does **not** contain a receiver, a web server, RTCP, ST 2022-7 or a PTP
grandmaster.

## At a glance

| Area | Supported |
| --- | --- |
| Media rate | 48 kHz only |
| Packet time | 1 ms (48 samples) or 4 ms (192 samples) |
| Encoding | L24 (default) or L16, big-endian two's complement |
| Flow layout | 1-8 channels per flow, at most 8 flows (64 channels); 1440-byte RTP payload budget |
| Transport | IPv4 unicast or multicast RTP; AF41 DSCP marking |
| Clocking | PTPv2 slave-only follower (two-step Sync/Follow_Up, end-to-end Delay_Req); software timestamps |
| Discovery | SDP via API, optional RFC 2974 SAP (IPv4, TTL 255, port 9875) |
| Pacing | Absolute PTP media-clock grid, configurable consume cushion, catch-up budget and send lead (defaults: 4 slots, 4 ms budget, `min(slot, 2 ms)` lead), `LowLatency` spin or `Standard` timer wake |
| Sample clock | PI servo on ring level, +/-200 ppm, 500-slot window, fractional drain (inert at 4 ms ptime) |

Not implemented: sampling rates other than 48 kHz, packet times other than 1/4 ms,
RTCP, ST 2022-7 redundancy, hardware timestamping/PHC, PTP grandmaster or BMCA,
mDNS, and an HTTP/RTSP SDP server. Hardware timestamp requests fail at start with
`Error::TimestampingUnavailable`; `Auto` selects software timestamping.

## Installation

```toml
[dependencies]
aes67-tx = "0.1.0"
```

Or with Cargo:

```sh
cargo add aes67-tx
```

The crate has no third-party dependencies and supports Rust 1.88 and newer.
It targets Windows and Linux.

## Quick start

```rust
use aes67_tx::{Config, Sender};
use std::net::Ipv4Addr;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = Config::new(2);          // stereo, 48 kHz, L24, 1 ms
    config.name = "studio-tx".into();
    config.interface = Ipv4Addr::new(192, 0, 2, 10); // local NIC address
    config.ptp.interface = config.interface;
    config.destination = Ipv4Addr::new(239, 69, 0, 1); // one group per flow
    // config.sap = true;                      // announce SDP with RFC 2974 SAP

    // Validates the configuration, opens PTP/RTP sockets and blocks until the
    // PTP follower has locked (bounded by config.lock_timeout_ms).
    let mut sender = Sender::new(config)?;

    // Submit 10 ms blocks of interleaved f32 PCM on the host frame timeline.
    let block = vec![0.0_f32; 480 * 2];
    for index in 0..100u64 {
        sender.submit(index * 480, &block)?;
        std::thread::sleep(Duration::from_millis(10));
    }

    while let Some(event) = sender.poll_event() {
        println!("event: {event:?}");
    }
    println!("counters: {:?}", sender.counters());
    println!("sdp: {:?}", sender.sdp(0));
    sender.stop(Duration::from_secs(2))?;
    Ok(())
}
```

`Sender::new` blocks for up to `lock_timeout_ms` (default 8 s). On a machine
without a PTP master the call returns `Error::LockTimeout` and sends no RTP.
Submitting `pcm.len()` that is not a multiple of `input_channels()` returns
`Error::InvalidArgument`; a block that does not fit the ring is counted as
dropped and returns `Error::QueueFull` (the producer timeline is kept unless the
block jumps farther than the whole ring). Dropping a `Sender` stops its worker
with a short join timeout; call `stop()` explicitly to choose the timeout and
observe the result. A `JOIN_TIMEOUT` leaves the sender alive for a retry.

## Public API

- `Config` - complete session description with validated fields, `Config::new(channels)`,
  `validate()` and builder helper `with_name`.
  - Defaults: one channel, 48 kHz, L24, 1 ms, `239.69.0.1:5004`, TTL 32, payload
    type 96, 100 ms ring, `min(10 ms, ring)` prebuffer, four-slot cushion
    (4 ms at 1 ms ptime), 4 ms catch-up budget, legacy send lead, 8 s lock
    timeout, PTP domain 0, SAP off, `LowLatency` pacing, servo on, diagnostics
    off.
  - `inputs` / `channel_map` / `labels` default to identity stereo/CH1..CHn.
  - Empty `flows` plans balanced flows automatically: multicast groups are
    `destination + k` on one even port; unicast destinations share the address
    and walk even ports `port + 2k`. Non-empty `flows` (`Vec<FlowConfig>`) are
    validated to cover channels `0..channels` once, in order.
  - With 4 ms L24 a flow carries at most two channels, so 16 channels become
    8 x 2ch and 64 channels are rejected (more than eight flows).
  - `ssrc_base = 0` picks a random non-zero base per session; flow `k` uses
    `base + k` unless an explicit flow names its own SSRC.
- `Sender` - safe session handle:
  - `new(config) -> Result<Sender, Error>`
  - `submit(first_frame, &[f32]) -> Result<(), Error>`
  - `stop(timeout) -> Result<(), Error>` (idempotent)
  - `poll_event() -> Option<Event>` with `EventKind::{Started, SenderExited, StopComplete, PtpLost}`
  - `counters() -> Counters`, `ring_stats() -> Option<RingStats>`,
    `ptp_status() -> Option<PtpStatus>`,
    `sdp(flow) -> Option<String>`, `input_channels()`, `flow_count()`
- `Error` - typed operation error (`Config`, `InvalidState`, `InvalidArgument`,
  `Io`, `TimestampingUnavailable`, `LockTimeout`, `JoinTimeout`, `QueueFull`,
  `WorkerFailed`, `BufferTooSmall`, `Other`) with `Display`/`Error`.
- `config::{ConfigError, FlowError}` - why a configuration/flow row was rejected.
- Protocol modules, public for advanced use and testing:
  - `time`: `PacketTiming`, `TimestampMode`, `TimestampSource`, `ClockFit`,
    `MediaClock`, rational packet grid helpers.
  - `rtp`: `Encoding`, `Flow`, `Output` (RTP packetizer), `Grid`, `Batch`,
    `rtp::ring::Ring`.
  - `sdp`: SDP `describe`, `Reference`, `crc16`, `Sap` publisher.
  - `ptp`: follower `PtpRuntime`, `Config`, `PtpStatus`, wire `codec`.
- Re-exported at the crate root: `Counters`, `Pacing`, `Event`, `EventKind`, `RingStats`.

See `cargo doc --open` for field-level documentation.

## Configuration reference

| Field | Default | Meaning / valid range |
| --- | --- | --- |
| `name` | `aes67-tx` | SDP `o=`, `s=`, `i=` name; 1-128 bytes, no control characters |
| `channels` | 1 | Total output channels; layout must fit <= 8 flows of <= 8 channels (<= 64) |
| `inputs` | `None` -> `channels` | Interleaved width of submitted PCM; 1-256 |
| `channel_map` | identity | Maps each output channel to an input index; may duplicate/reorder |
| `labels` | `CH1..CHn` | Per-output labels (<=48 bytes, no control/comma); drive `channel-order` SDP lines |
| `sample_rate` | 48000 | Only 48000 |
| `packet_time_us` | 1000 | 1000 or 4000 |
| `encoding` | `Encoding::L24` | `L24` or `L16` |
| `interface` | `0.0.0.0` | Local source interface for RTP sockets and multicast egress |
| `destination` | `239.69.0.1` | Base RTP destination (unicast or multicast) |
| `port` | 5004 | Base RTP port, even, >= 1024 |
| `ttl` | 32 | Multicast TTL, non-zero |
| `payload_type` | 96 | 96..=127 |
| `source_filter` | false | Emit RFC 4570 `a=source-filter` in SDP for multicast flows |
| `ssrc_base` | 0 (random) | Flow `k` uses `base + k`; explicit rows may set their own |
| `flows` | empty (auto) | Explicit `FlowConfig` rows; see above |
| `sap` / `sap_interval_ms` / `sap_address` | off / 30000 / `224.2.127.254` | RFC 2974 announcements; interval 1000-300000 ms; group must be multicast |
| `pacing` | `Pacing::LowLatency` | Spin through the slot for lowest jitter, or `Standard` timer-only |
| `timestamp_mode` | `Auto` | Software only; `Hardware` fails at start |
| `buffer_ms` | 100 | Ring capacity 8..=1024 ms |
| `prebuffer_ms` | `None` -> `min(10, buffer_ms)` | Prebuffer; zero or longer than ring/min(1000, buffer_ms) rejected |
| `cushion_ms` | `None` (legacy four slots: 4 ms at 1 ms ptime, 16 ms at 4 ms ptime) | Consume-gate cushion in ms, rounded up to whole packet slots (minimum one slot); must leave room for one packet in the ring |
| `catch_up_ms` | `None` -> `cushion_ms`, or 4 ms when the cushion is `None` | Late-wake catch-up budget in ms, floored to slots and capped by the resolved cushion; `0` sends only the current slot |
| `send_lead_us` | `None` -> `min(slot, 2 ms)` (1 ms at 1 ms ptime, 2 ms at 4 ms ptime) | Early send lead in microseconds, `0..=slot`; `0` sends on the grid instant |
| `lock_timeout_ms` | 8000 | Startup lock timeout 100..=120000 ms |
| `ptp` | `ptp::Config::default()` | Follower domain/interface/multicast/unicast master/ports; see below |
| `holdover_ms` | 0 | 0 (stop on PTP loss) or 1000..=3000 ms on the last fit |
| `diagnostics` | false | Opt-in diagnostic lines on stderr; no PCM accounting when off |
| `clock_servo` | true | `false` keeps measuring but drains 1:1 (diagnostic mode) |

`ptp::Config`: `domain` 0..=127 (default 0); `interface` (default `0.0.0.0`,
set it to the NIC address in production); `multicast` (default `224.0.1.129`);
`unicast_master: Option<Ipv4Addr>` (set with `local_event_port` /
`local_general_port` for a unicast master; the loopback fixture uses this);
`event_port`/`general_port` default 319/320 (zero selects the default);
`pinned_gm` is a test seam. The follower is slave-only.

Environment overrides (canonical name first, legacy NativeSpatialPipe name in
parentheses; explicit `Config` fields remain the baseline):

| Variable | Effect |
| --- | --- |
| `AES67_TX_PTP_DIAGNOSTICS=1` (`NSP_AES67_PTP_DIAGNOSTICS`) | Enable diagnostic lines |
| `AES67_TX_CLOCK_SERVO=off` or `0` (`NSP_AES67_CLOCK_SERVO`) | Disable resampling correction, keep measurement |
| `AES67_TX_BUFFER_MS=<8..=1024>` (`NSP_AES67_BUFFER_MS`) | Override ring capacity |
| `AES67_TX_HOLDOVER_MS=<0|1000..=3000>` (`NSP_AES67_HOLDOVER_MS`) | Override holdover window when valid |

## Behaviour notes

### PTP and clocking

* Slave-only PTPv2 follower; never announces and has no BMCA/GM engine.
* Follows the runtime-selected master after three consecutive Announces;
  keeps it until its Announce timeout (max(6 s, 5 x advertised interval),
  clamped 125 ms-8 s) or a stale fit. Announce cadence is clamped to defend
  against malformed log intervals.
* Accepts PTP timescale (`ptpTimescale=1`) only; ARB masters are rejected
  (`arb_timescale_unsupported`) because `mediaclk:direct=0` cannot express an
  arbitrary epoch. `time_traceable` comes from the flag/traceable clock class.
* Two-step Sync/Follow_Up plus end-to-end Delay_Req; a fit needs eight
  exchanges spanning at least 750 ms, rate within +/-500 ppm and residual RMS
  within 2 ms (software timestamps).
* Losing the media clock stops RTP and withdraws SAP in the same step unless
  `holdover_ms > 0`. During holdover RTP rides the last fit, SAP is not
  refreshed and ages out; on expiry RTP pauses and SAP is withdrawn. Recovery
  re-anchors on the new fit and changes the content-derived SDP version.
* PTP sockets use IPv4 multicast `224.0.1.129`, UDP 319 (event) / 320
  (general), multicast TTL 16 and DSCP EF (46). RTP uses AF41 (34). QoS marking
  is best effort and warns once on stderr if the OS rejects `IP_TOS`.

### RTP, ring and latency

* RTP timestamps are absolute PTP-epoch sample positions modulo 2^32
  (`mediaclk:direct=0`); each packet advances exactly `samples_per_packet`.
  The marker bit is always zero (AES67 gives it no meaning here; literal
  payload-type readers such as Merging RAVENNA LKM require it clear).
* RTP header: 12 bytes; L16/L24 big-endian; per-datagram payload inspected
  against the 1440-byte budget before the socket is touched.
* Interleaved f32 PCM is converted per flow; the `channel_map` selects and may
  duplicate input channels. NaN samples encode as digital silence; values are
  rounded and clamped to the two's-complement range.
* Producer blocks are placed on a continuous host frame timeline. A gap is
  zero-filled; a late/duplicate block is trimmed at the producer cursor. A
  block that does not fit leaves the cursor untouched; a jump farther than the
  whole ring re-anchors the cursor once and is refused, so the next block lands.
* After the prebuffer gate opens, consumption is held for the resolved cushion
  slots (`cushion_ms`, rounded up, at least one slot; default four slots =
  4 ms at 1 ms ptime, 16 ms at 4 ms ptime). With 10 ms host blocks the working
  ring level is `cushion * 48 .. cushion * 48 + 480` frames (192-672 frames at
  the default). Raising the cushion raises latency 1:1 and its late-wake
  tolerance; lower it only as far as the host's wake jitter allows.
* The default 1 ms profile budgets 10 ms producer block + 4 ms cushion + 1 ms
  send lead = 15 ms from app buffer to wire. All three sender-side terms are
  now configurable (`cushion_ms`, `catch_up_ms`, `send_lead_us`); the producer
  block size belongs to the host. Example: `cushion_ms = Some(2)`,
  `catch_up_ms = Some(1)`, `send_lead_us = Some(250)` shortens the sender's
  cushion and lead while keeping validation and the servo target in step.
* A late wake sends at most the newest slots that fit the resolved catch-up
  budget (`catch_up_ms`; `None` follows `cushion_ms`, with the legacy 4 ms
  budget when the cushion is `None`). The budget is floored to whole slots and
  never exceeds the resolved cushion in slots; `0` disables extra catch-up.
  Older excess is dropped and sequence/timestamp jump by the same number of
  slots; sequences wrap modulo 2^16.
* Every packet leaves up to the resolved send lead before its grid instant
  (`send_lead_us`; `None` keeps 1 ms at 1 ms ptime or 2 ms at 4 ms ptime, an
  explicit value must be `0..=slot`). The timestamp, not the send instant,
  carries the sample position, so the lead does not add playout latency.
* Sample-clock servo (1 ms profile only): a PI loop holds the mean ring level
  on the steady-state band for the resolved cushion, `cushion*48 ..
  cushion*48 + 480` (432 midpoint frame target at the default, sampled mean
  456), by draining at up to +/-200 ppm with a fractional read position; zero
  correction is bit-identical to the plain integer drain. It is inert at 4 ms
  ptime. `clock_servo = false` disables only resampling.
* `pacing = Standard` waits on a Windows high-resolution waitable timer without
  spinning; `LowLatency` spins on QPC through the slot (and uses the timer for
  coarse 4 ms slots). The worker requests MMCSS Pro Audio priority on Windows
  and falls back to thread priority/highest available. The spin cost is roughly
  one core per session, independent of flow count. On non-Windows platforms the
  pacer falls back to thread sleep.
* A non-`WouldBlock` send error on a flow is retried; 32 consecutive failures
  stop the worker with `SenderExited`. `WouldBlock` is counted as an error but
  does not advance the fatal streak.

### SDP and SAP

* One SDP per flow: `v=`, `o=`, `s=`, `c=`, `t=`, `m=audio`, `i=`, `a=rtpmap`
  (`L16`/`L24`, 48000, channels), optional `a=fmtp:... channel-order=SMPTE2110.(...)`,
  `a=sendonly`, `a=ptime`, optional `a=source-filter`, `a=sync-time:0`,
  `a=framecount`, clock lines once locked, then private `a=comment:` channel
  metadata.
* Once locked, clock lines are `a=clock-domain:PTPv2 <domain>`,
  `a=ts-refclk:ptp=IEEE1588-2008:<GMID>:<domain>` and `a=mediaclk:direct=0`.
  Before first lock no SDP exists (`sender.sdp()` is `None`); during holdover
  the last valid SDP stays available.
* `o=` username is a bounded 64-char ASCII token; `i=`/`s=` strip control
  characters and are bounded, so a configured name cannot inject SDP lines.
* SDP version is derived from rendered content (FNV-1a), so identical content
  keeps the same version; `o=` session id is derived from the transport config.
* SAP is optional: RFC 2974 announcements every `sap_interval_ms` plus the
  RFC 2974 random offset, CRC-16 content hash as message id, TTL 255, port 9875,
  deletions repeated three times. When the content/hash changes the previous
  session is withdrawn before the new one is announced. SAP refreshes only
  while a PTP clock is live (not during holdover).
* `channel-order` maps exact label sequences (M/C, L/R or FL/FR, 5.1, 7.1 and
  standard prefix + 1-8 user channels); anything ambiguous is omitted rather
  than guessed.

### Diagnostics

`diagnostics = true` (or the env var) writes once a second and on transitions:

- `aes67_tx pacing ...`: state, timer, priority, rate/ptime, sent/frames/due/
  caught-up/dropped slots, ring dropped, send errors, silent packets, ring
  frames, PCM consumption/peak, pacing profile, servo ppm/mean/windows, wake
  lateness percentiles and signed real lateness maximum.
- `aes67_tx ptp ...`: state, role/source, grandmaster, domain, traceability,
  reason, timestamping, offset/rate/RMS, limits, holdover, SAP interval,
  transitions and follower counters.

Formatting and stderr I/O happen on a below-normal-priority helper thread; the
pacer only publishes plain snapshot values. With diagnostics off there is no
helper thread, no snapshot and no PCM accounting; only the status counters are
kept.

## Source layout

| File | Role |
| --- | --- |
| `src/config.rs` | Caller-facing `Config`, validation, flow planning, env overrides |
| `src/sender.rs` | Safe `Sender`, typed errors/events, `RingStats` |
| `src/session/mod.rs` | Worker lifecycle, PTP lock/holdover, pacing loop, RTP send, SAP, diagnostics |
| `src/session/clock_servo.rs` | PI ring-level servo and fractional drain |
| `src/session/pacer.rs` | Windows high-resolution timer/MMCSS/timer fallback |
| `src/ptp/mod.rs`, `codec.rs` | PTPv2 follower runtime and wire codec |
| `src/rtp/mod.rs`, `ring.rs` | RTP/L16/L24 packetizer, grid, ring buffer |
| `src/sdp/mod.rs` | SDP builder, CRC-16, SAP publisher |
| `src/time/mod.rs` | Packet timing, clock fit/MediaClock, timestamp sources |
| `src/net.rs` | Multicast interface, IP_TOS/DSCP helpers |
| `tests/loopback.rs` | Localhost mock PTP grandmaster end-to-end test |
| `examples/send_tone.rs` | Runnable CLI example: PTP-locked stereo test tone over RTP |
| `.github/workflows/` | CI (lint, tests on Windows/Linux, MSRV, package) and tag publishing |
| `CHANGELOG.md` | Release history |

## Building and testing

No third-party dependencies. The crate uses edition 2024 and let chains, with
**MSRV Rust 1.88**; it is developed and tested with Rust 1.99.1. CI runs the
format, lint, rustdoc and package checks and a test matrix for Windows and
Linux, plus a minimum-Rust-version test job.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked --all-targets
cargo test --locked --doc
cargo doc --no-deps --locked
cargo package --locked
```

The suite covers PTP wire/follower behaviour, SDP, RTP payload/header layout,
grid pacing, ring timelines, the clock servo, configuration validation and flow
planning, plus a loopback end-to-end run of `Sender` driven by a mock PTP
grandmaster that decodes the emitted L24 RTP packets and checks sequence,
timestamp, SSRC, payload bytes and clean stop. A runnable example is in
`examples/send_tone.rs`:

```sh
cargo run --release --example send_tone -- <local-ipv4> <destination-ipv4> [seconds]
```

It needs a PTPv2 master reachable on the selected interface; `Sender::new`
returns `Error::LockTimeout` if none locks within the configured timeout.

## Relationship to NativeSpatialPipe and migration notes

- The protocol and session implementation come from NativeSpatialPipe's
  `modules/aes67` Rust module (PR #1, branch `pr/aes67-stack`). The C ABI layer
  (`nsp_aes67_*` exports, header, structs and C-side tests) is intentionally
  **not** part of this library: this repository is the safe Rust core. The
  NativeSpatialPipe module was left untouched; wiring NativeSpatialPipe to this
  crate as its transport dependency is a separate integration step.
- Wire behaviour, protocol defaults and validation rules were kept 1:1 for the
  default 1 ms profile. The latency controls (`cushion_ms`, `catch_up_ms`,
  `send_lead_us`) are now public `Config` fields whose defaults reproduce that
  profile (four-slot cushion, 4 ms catch-up budget, `min(slot, 2 ms)` lead).
  Explicit cushions are rounded up to whole packet slots. Intentional surface
  changes when adopting the library:
  - crate/module names: `nsp_aes67` -> `aes67-tx` / `aes67_tx`; the private
    `session` module and C ABI are replaced by `Config` + `Sender`;
  - default SDP device name is `aes67-tx` instead of `NativeSpatial Pipe AES67`
    (set `Config::name` to preserve the old name);
  - diagnostics line prefix/thread names: `aes67_tx` / `aes67-tx`;
  - runtime switches that used to be environment-only are `Config` fields with
    environment overrides still accepted (`AES67_TX_*`, plus legacy `NSP_AES67_*`);
  - the C ABI's `frames_per_packet` cross-check, reserved bytes, pointer and
    size validation belong to the C wrapper and are not needed by Rust callers.
- License: Apache-2.0 (same as the originating code); see `LICENSE`.

## Versioning and releases

The crate follows Semantic Versioning. Releases are cut by pushing a version
tag `vX.Y.Z` whose version matches `Cargo.toml`: the publish workflow runs the
checks, verifies and packages the crate, then publishes it to crates.io. See
[CHANGELOG.md](CHANGELOG.md) for the release history.
