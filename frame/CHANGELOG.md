# Changelog

All notable changes to this crate are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `FrameTx` and `TxPermit`, the transmit side of a frame layer: an awaited `reserve` that grants a buffer for one frame, and a `send` by length that never waits.
- `FrameRx`, the receive side: a `Stream` of frames.
- `FrameSize`, the range of frame lengths a layer carries, with `behind` and `covers` for checking a stack when it is assembled.
- `TxError`, why a send was refused: `Dropped` or `BadLength`.
- The `critical-section` feature for targets without native atomic compare-and-swap.
