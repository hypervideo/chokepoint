# Changelog

## [0.7.0] - 2026-11-27

### Changed

- Use `tokio::time::Instant` on native targets so `ChokeStream` deadlines match `tokio::time::sleep_until` under paused Tokio clocks, and reuse the internal `Sleep` timer via `Sleep::reset`.
- In steady mode, apply bandwidth overflow `drop_ratio` only when queued ready backlog plus remaining serialization exceeds `STEADY_OVERFLOW_THRESHOLD` (100ms), matching overflow semantics instead of dropping bursts below the link rate.
- Clear steady-mode backlog catch-up whenever no immediately ready packet remains, preventing idle burst credit across latency-delayed packets.
- Preserve bandwidth-limiter state across live settings updates that keep the same mode and rate, and migrate queued items when changing `ChokeSettingsOrder`.

## [0.6.0] - 2026-11-27

### Added

- `BandwidthLimitMode` (`Steady` default, `Bursty` legacy 1-second sliding window) and
  `ChokeSettings::set_bandwidth_limit_with_mode`.
- `SteadyBandwidthLimiter` for wire-rate packet serialization pacing (`N / B` seconds per `N`-byte
  packet).
- `--bursty` CLI flag to opt into legacy sliding-window bandwidth limiting.

### Changed

- `ChokeSettings::set_bandwidth_limit` now defaults to `BandwidthLimitMode::Steady` instead of the
  1-second sliding window.
- `ChokeStream` now wakes at exact latency and bandwidth-limiter deadlines via `Sleep` instead of a
  coarse 20ms fallback interval, and wakes immediately on live settings updates.
- `ChokeSink` now checks inner sink readiness before forwarding, drains all ready items per flush,
  and drains queued channel items cleanly on `close`.

## [0.5.1] - 2025-04-18

### Changed

- Nothing, just dep updates

## [0.5.0] - 2025-02-02

### Changed

- updated rand to 0.9

## [0.4.2] - 2024-12-01

### Changed

- Display debug logs only when verbose flag is passed during packet duplication.

## [0.4.1] - 2024-11-28

### Changed

- Changed how the bandwidth drop rate is implemented for more realistic behavior.

## [0.4.0] - 2024-11-25

### Added

- Allow setting bandwidth limits with drop probability.

## [0.3.0] - 2024-11-24

- `ChokeSettingsOrder` to enforce ordered or unordered packet delivery (in combination with delays)
- CLI to experiment with the library.

## [0.2.0] - 2024-11-19

### Added

- Support for wasm32-unknown-unknown target.
- Implement `ChokeItem` for `Result` and `Option`.
- Allow updating the `ChokeStreamSettings` dynamically.
- `ChokeSink` to wrap a `future::Sink`.

### Changed

- Rename types.
- Bug fixes.

