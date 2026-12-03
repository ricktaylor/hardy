# hardy-frame

Transmit and receive traits for the frame layers under Hardy's convergence layers.

Part of the [Hardy](https://github.com/ricktaylor/hardy) DTN Bundle Protocol implementation.

## Overview

Several of Hardy's convergence layers have the same shape: a protocol engine (BTP-U, LTP) turns bundles into frames and frames back into bundles, and below it sits a stack of frame services, each carrying bounded, whole-or-nothing units: AOS transfer frames, Encapsulation or Space Packets, Ethernet frames, UDP datagrams, QUIC DATAGRAM frames. This crate is the one interface every layer of such a stack offers above and takes from below, so that an engine runs over any stack whose frames it can use, and a stack is a type assembled where it is deployed: `Ltp<Epp<Aos<Modem>>>` for a CCSDS link, `Ltp<Udp>` against another implementation.

The crate holds the traits and nothing else. Layers, links and the channel-backed layers most layers build on are separate crates, and so are the engines.

## Features

- A transmit trait, `FrameTx`, with two-phase sending: an awaited `reserve` waits for a buffer for one frame and grants it, and the `TxPermit` it returns is sent with the frame's length and never waits. A packer such as BTP-U packs only once it holds a permit, so a packed frame always has a buffer.
- Headers written in place: a layer exposes the slice behind its header and writes the header in front when the frame is sent, so a frame reaches the link where the engine wrote it, which can be a ring slot or a DMA buffer.
- A receive trait, `FrameRx`, that is a `Stream` of frames, with backpressure by not polling and an end that means the layer has closed.
- A `FrameSize` per layer, fixed for its life, from which a layer derives its own size and a stack is checked when it is assembled.
- `no_std`, runtime-agnostic and statically dispatched: the crate depends only on `core`, `alloc`, `bytes`, `futures-core` and `thiserror`, plus `portable-atomic` under the `critical-section` feature, and no future is boxed.
- Feature flag: `critical-section` -- builds on targets without native atomic compare-and-swap (such as `thumbv6m`, Cortex-M0) by switching `bytes` to `portable-atomic`'s critical-section fallback. Requires a `critical-section` implementation from the HAL or runtime.

## Usage

A layer that adds a two-byte length in front of every frame, over any `FrameTx`:

```rust
use hardy_frame::{FrameSize, FrameTx, TxError, TxPermit};

const HEADER: usize = 2;

struct Header<T> {
    below: T,
    size: FrameSize,
}

impl<T: FrameTx> Header<T> {
    /// `None` if the layer below has no space behind the header, or no frame
    /// short enough for the length field.
    fn new(below: T) -> Option<Self> {
        let size = below.frame_size().behind(HEADER)?;
        let max = size.max().min(u16::MAX.into());
        let size = FrameSize::new(size.min()..=max)?;
        Some(Self { below, size })
    }
}

struct HeaderPermit<P> {
    below: P,
    size: FrameSize,
}

impl<P: TxPermit> AsMut<[u8]> for HeaderPermit<P> {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.below.as_mut()[HEADER..HEADER + self.size.max()]
    }
}

impl<P: TxPermit> TxPermit for HeaderPermit<P> {
    fn send(mut self, len: usize) -> Result<(), TxError> {
        if !self.size.contains(len) {
            return Err(TxError::BadLength {
                len,
                size: self.size,
            });
        }
        let header = u16::try_from(len).expect("the size caps a frame at u16::MAX");
        self.below.as_mut()[..HEADER].copy_from_slice(&header.to_be_bytes());
        self.below.send(len + HEADER)
    }
}

impl<T: FrameTx> FrameTx for Header<T> {
    type Permit<'a>
        = HeaderPermit<T::Permit<'a>>
    where
        Self: 'a;

    fn frame_size(&self) -> FrameSize {
        self.size
    }

    async fn reserve(&self) -> Self::Permit<'_> {
        HeaderPermit {
            below: self.below.reserve().await,
            size: self.size,
        }
    }
}
```

## Documentation

- [Design](docs/design.md)
- [Changelog](CHANGELOG.md)
- [API Documentation](https://docs.rs/hardy-frame)

## Licence

Apache 2.0 -- see [LICENSE](../LICENSE)
