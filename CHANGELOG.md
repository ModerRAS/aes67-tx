# Changelog

All notable changes to this crate are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the crate
uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-20

### Added

- Standalone, safe Rust AES67 sender crate extracted from the AES67 output
  implementation in NativeSpatialPipe (upstream PR #1, commit `f895635`).
- `Config` validation and automatic flow planning (48 kHz, L16/L24, 1 ms or
  4 ms packet time, IPv4 unicast or multicast, optional SAP).
- `Sender` session API with typed errors/events, counters, SDP access and
  bounded shutdown; `Config`/`Sender` are `Send + Sync`.
- PTPv2 follower, rational packet grid and pacer, PCM ring, PI sample-clock
  servo, SDP/SAP generation and diagnostics.
- Configurable latency controls: `Config::cushion_ms`, `Config::catch_up_ms`
  and `Config::send_lead_us`. Defaults preserve the 1 ms-profile behaviour
  (four-slot cushion, 4 ms catch-up budget, `min(slot, 2 ms)` send lead).
- Localhost loopback integration tests driven by a mock PTP grandmaster, plus
  a runnable `send_tone` example.
- CI for formatting, clippy, rustdoc, packaging, Windows/Linux tests and MSRV
  (Rust 1.88); tag-triggered crates.io publishing workflow.

[Unreleased]: https://github.com/ModerRAS/aes67-tx/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ModerRAS/aes67-tx/releases/tag/v0.1.0
