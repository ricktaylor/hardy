#![no_std]
//! Transmit and receive traits for the frame layers under Hardy's
//! convergence layers.
//!
//! A frame layer carries frames: bounded units that arrive whole or not at
//! all, such as AOS transfer frames, Encapsulation and Space Packets,
//! Ethernet frames, UDP datagrams and QUIC DATAGRAM frames.  Protocol engines
//! such as BTP-U and LTP turn bundles into frames and back, over a stack of
//! such layers.  Every layer in the stack implements these traits for the
//! layer above and uses them on the layer below, so any layer can sit on any
//! other whose frames it can use, and a stack is a type assembled where it is
//! deployed.
//!
//! The crate holds the traits and nothing else: no layer, no link, no runtime.
//! It is `#![no_std]` and depends only on `core`, `alloc` (through [`bytes`]),
//! [`futures_core`] and `thiserror`, plus `portable-atomic` under the
//! `critical-section` feature.
//!
//! # Key Types
//!
//! - [`FrameTx`] — the transmit trait: reserve a buffer for one frame, write
//!   the frame into it, send it.
//! - [`TxPermit`] — the buffer a reservation grants, and the send that
//!   consumes it.
//! - [`FrameRx`] — the receive trait: a [`Stream`] of frames.
//! - [`FrameSize`] — the range of frame lengths a layer carries.
//! - [`TxError`] — the reason a send was refused.
//!
//! # Feature Flags
//!
//! - `critical-section` — builds on targets without native atomic
//!   compare-and-swap by switching `bytes` to `portable-atomic`'s
//!   critical-section fallback.

extern crate alloc;

#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc;
use core::{
    fmt::{self, Display, Formatter},
    future::Future,
    // The literal `46..=1500` is `core::ops::RangeInclusive`; the field holds
    // `core::range`'s `Copy` range, which keeps the bare name.
    ops::RangeInclusive as OpsRangeInclusive,
    range::RangeInclusive,
};

use bytes::Bytes;
use futures_core::Stream;

/// The range of frame lengths a layer carries: every frame is at least
/// [`min`](Self::min) and at most [`max`](Self::max) bytes long, and never
/// empty.
///
/// A *fixed* size has equal bounds (AOS transfer frames).  A *maximum* size
/// has a minimum of 1 (UDP datagrams).  Some layers have a real minimum: an
/// Ethernet payload is at least 46 bytes, and the MAC pads a shorter one
/// with bytes the receiver cannot tell from data, so the layer above pads to
/// the minimum itself.
///
/// A size does not change for the life of a layer.  A layer reads the size
/// of the layer below once, when it is built, and derives its own from it
/// with [`behind`](Self::behind); a stack whose sizes do not fit is refused
/// when it is assembled, not at its first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameSize {
    range: RangeInclusive<usize>,
}

impl FrameSize {
    /// Creates a size carrying frames of `range` bytes, or `None` if the
    /// range is empty or starts at zero.
    ///
    /// The constructor is `const`, so a size that is a constant is checked
    /// when the crate is built, and an inverted literal fails the build.
    ///
    /// # Examples
    ///
    /// ```
    /// use hardy_frame::FrameSize;
    ///
    /// const ETHERNET: FrameSize = FrameSize::new(46..=1500).unwrap();
    /// assert_eq!(ETHERNET.min(), 46);
    /// ```
    ///
    /// ```compile_fail
    /// use hardy_frame::FrameSize;
    ///
    /// const INVERTED: FrameSize = FrameSize::new(1500..=46).unwrap();
    /// let _ = INVERTED;
    /// ```
    pub const fn new(range: OpsRangeInclusive<usize>) -> Option<Self> {
        let (start, last) = (*range.start(), *range.end());
        if 1 <= start && start <= last {
            Some(Self {
                range: RangeInclusive { start, last },
            })
        } else {
            None
        }
    }

    /// Creates a size of exactly `len` bytes, or `None` if `len` is 0.
    pub const fn fixed(len: usize) -> Option<Self> {
        Self::new(len..=len)
    }

    /// Creates a size of 1 to `max` bytes, or `None` if `max` is 0.
    pub const fn up_to(max: usize) -> Option<Self> {
        Self::new(1..=max)
    }

    /// Returns the length of the shortest frame the layer carries.
    pub const fn min(&self) -> usize {
        self.range.start
    }

    /// Returns the length of the longest frame the layer carries.
    ///
    /// The buffer a [`TxPermit`] grants is this long.
    pub const fn max(&self) -> usize {
        self.range.last
    }

    /// Returns `true` if every frame is the same length.
    pub const fn is_fixed(&self) -> bool {
        self.min() == self.max()
    }

    /// Returns `true` if this range contains every length in `other`.
    ///
    /// A layer whose size covers another's accepts every frame the other
    /// sends.
    pub const fn covers(&self, other: &FrameSize) -> bool {
        self.min() <= other.min() && other.max() <= self.max()
    }

    /// Returns `true` if the range contains `len`.
    pub const fn contains(&self, len: usize) -> bool {
        self.min() <= len && len <= self.max()
    }

    /// Returns the size left behind a header of `header` bytes, or `None` if
    /// the header fills the longest frame.
    ///
    /// Both bounds shrink by the header, and the minimum stays at least one
    /// byte.
    pub const fn behind(&self, header: usize) -> Option<Self> {
        if header >= self.max() {
            return None;
        }
        let min = self.min().saturating_sub(header);
        Self::new(if min == 0 { 1 } else { min }..=self.max() - header)
    }
}

impl From<FrameSize> for OpsRangeInclusive<usize> {
    fn from(size: FrameSize) -> Self {
        size.min()..=size.max()
    }
}

impl Display for FrameSize {
    /// Writes `1115` for a fixed size and `46..=1500` otherwise.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.is_fixed() {
            write!(f, "{}", self.max())
        } else {
            write!(f, "{}..={}", self.min(), self.max())
        }
    }
}

/// An error from [`TxPermit::send`] or [`FrameTx::send`].
///
/// A closed layer is not an error: [`FrameTx::reserve`] stays pending on it,
/// and its receive stream ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TxError {
    /// A layer below dropped this one frame, by its own policy or because
    /// its link failed after the reservation was granted; later frames are
    /// unaffected.
    #[error("frame dropped")]
    Dropped,
    /// The frame's length is outside the range the layer carries.
    #[error("a frame of {len} bytes is outside the {size} bytes the service carries")]
    BadLength {
        /// The length the caller asked to send.
        len: usize,
        /// The range the layer carries.
        size: FrameSize,
    },
}

/// A buffer for one frame, granted by [`FrameTx::reserve`].
///
/// The slice [`as_mut`](AsMut::as_mut) returns is exactly
/// [`FrameSize::max`] bytes long and its contents are unspecified, so the
/// caller writes every byte it sends, padding included.  The memory is
/// whatever the bottom of the stack has: a slot in a shared-memory ring
/// buffer, a DMA buffer, a buffer a channel-backed layer allocated.  A layer
/// that adds a header exposes the slice behind it and writes the header in
/// front when the frame is sent, so no layer copies the frame.
///
/// A permit is used at once: reserve, write and send, with no `.await` in
/// between.  A caller never holds a buffer while it waits for something
/// else.  Dropping a permit without sending releases the buffer.
/// A permit is not `Send`: a permit that holds a queue slot carries a
/// `PhantomData<*const ()>`, a permit that wraps one inherits it, and holding
/// either across an `.await` in a `Send` task is a compile error.
///
/// ```compile_fail
/// use core::{future::Future, marker::PhantomData};
///
/// use hardy_frame::{TxError, TxPermit};
///
/// struct Slot(Vec<u8>, PhantomData<*const ()>);
///
/// impl AsMut<[u8]> for Slot {
///     fn as_mut(&mut self) -> &mut [u8] {
///         &mut self.0
///     }
/// }
///
/// impl TxPermit for Slot {
///     fn send(self, _len: usize) -> Result<(), TxError> {
///         Ok(())
///     }
/// }
///
/// fn spawn(_task: impl Future<Output = ()> + Send) {}
///
/// spawn(async {
///     let permit = Slot(vec![0; 4], PhantomData);
///     async {}.await; // held across an await: the task is no longer `Send`
///     permit.send(1).unwrap();
/// });
/// ```
///
/// Used at once, the same permit is fine in the same task:
///
/// ```
/// # use core::{future::Future, marker::PhantomData};
/// # use hardy_frame::{TxError, TxPermit};
/// # struct Slot(Vec<u8>, PhantomData<*const ()>);
/// # impl AsMut<[u8]> for Slot {
/// #     fn as_mut(&mut self) -> &mut [u8] {
/// #         &mut self.0
/// #     }
/// # }
/// # impl TxPermit for Slot {
/// #     fn send(self, _len: usize) -> Result<(), TxError> {
/// #         Ok(())
/// #     }
/// # }
/// # fn spawn(_task: impl Future<Output = ()> + Send) {}
/// spawn(async {
///     async {}.await;
///     let mut permit = Slot(vec![0; 4], PhantomData);
///     permit.as_mut()[0] = 1;
///     permit.send(1).unwrap();
/// });
/// ```
pub trait TxPermit: AsMut<[u8]> {
    /// Sends the first `len` bytes of the slice as one frame.
    ///
    /// Never waits.  `Ok` means a layer below has accepted the frame into
    /// its queue, not that it has been transmitted; frames leave in the
    /// order their permits are sent.
    ///
    /// # Errors
    ///
    /// A `len` outside the layer's [`FrameSize`] is refused as
    /// [`TxError::BadLength`], and a frame the layer below refuses or loses
    /// is [`TxError::Dropped`].
    fn send(self, len: usize) -> Result<(), TxError>;
}

/// The transmit side of a frame layer.
///
/// Transmitting takes two steps.  [`reserve`](Self::reserve) waits for a
/// buffer for one frame and grants it; it is the only wait, and waiting is
/// backpressure.  [`TxPermit::send`] consumes the permit with the frame's
/// length and never waits.  The split exists for packers: BTP-U packs a PDU
/// only once it holds a permit, so a packed PDU always has a buffer.
/// [`send`](Self::send) does both steps for a caller that already has its
/// frame.
///
/// Each layer waits for a buffer in its own way: a DMA-backed ring buffer
/// on its free-slot signal, a queue-backed layer on its queue, a layer over
/// another layer on the layer below.  The trait fixes no mechanism.
///
/// Reservations are granted in the order their futures were first polled,
/// and frames leave in the order their permits are sent.  A reservation
/// dropped before it is granted holds nothing.  While the link is down,
/// reservations wait, so every packer above pauses; a closed layer never
/// grants again.
///
/// A transmitter is shared between tasks, so the trait is `Send + Sync` and
/// is implemented for `&T` and, on targets with pointer-width atomics,
/// `Arc<T>`.  The futures it returns are `Send`; its permits are not (see
/// [`TxPermit`]).
pub trait FrameTx: Send + Sync {
    /// The buffer a reservation grants.
    type Permit<'a>: TxPermit
    where
        Self: 'a;

    /// Returns the range of frame lengths the layer carries.
    fn frame_size(&self) -> FrameSize;

    /// Waits for a buffer for one frame.
    ///
    /// Pending while the layer below is full or the link is down, and woken
    /// when a buffer frees; a closed layer stays pending.  Never fails.
    /// Reservations are granted in the order their futures were first
    /// polled, and a future dropped before it is granted holds nothing.
    fn reserve(&self) -> impl Future<Output = Self::Permit<'_>> + Send;

    /// Reserves a buffer, copies `frame` into it and sends it:
    /// [`reserve`](Self::reserve) then [`TxPermit::send`], for a caller that
    /// already has its frame.
    ///
    /// # Errors
    ///
    /// A `frame` outside the layer's [`FrameSize`] is refused as
    /// [`TxError::BadLength`] without waiting for a buffer; a frame the layer
    /// below refuses or loses is [`TxError::Dropped`].
    fn send(&self, frame: &[u8]) -> impl Future<Output = Result<(), TxError>> + Send {
        async move {
            let size = self.frame_size();
            if !size.contains(frame.len()) {
                return Err(TxError::BadLength {
                    len: frame.len(),
                    size,
                });
            }
            let mut permit = self.reserve().await;
            permit.as_mut()[..frame.len()].copy_from_slice(frame);
            permit.send(frame.len())
        }
    }
}

impl<T: FrameTx + ?Sized> FrameTx for &T {
    type Permit<'a>
        = T::Permit<'a>
    where
        Self: 'a;

    fn frame_size(&self) -> FrameSize {
        (**self).frame_size()
    }

    fn reserve(&self) -> impl Future<Output = Self::Permit<'_>> + Send {
        (**self).reserve()
    }

    fn send(&self, frame: &[u8]) -> impl Future<Output = Result<(), TxError>> + Send {
        (**self).send(frame)
    }
}

// `Arc` needs pointer-width atomics, which some targets lack (Cortex-M0).
#[cfg(target_has_atomic = "ptr")]
impl<T: FrameTx + ?Sized> FrameTx for Arc<T> {
    type Permit<'a>
        = T::Permit<'a>
    where
        Self: 'a;

    fn frame_size(&self) -> FrameSize {
        (**self).frame_size()
    }

    fn reserve(&self) -> impl Future<Output = Self::Permit<'_>> + Send {
        (**self).reserve()
    }

    fn send(&self, frame: &[u8]) -> impl Future<Output = Result<(), TxError>> + Send {
        (**self).send(frame)
    }
}

/// The receive side of a frame layer: a [`Stream`] of frames.
///
/// Frames arrive in link order, each within the layer's [`FrameSize`].  A
/// frame is consumed only when a poll returns it, so dropping a pending
/// `next()` future loses nothing.  The end of the stream means the layer has
/// closed.  A consumer that stops polling stops taking frames.  A layer
/// that cannot hold frames drops them by
/// its own policy and counts them; the trait does not signal loss, and a
/// consumer that cares detects it from its own sequence numbers and timers.
///
/// A frame may be a slice of a lower layer's buffer: a consumer that keeps
/// it past its next poll copies it or keeps that buffer alive.
///
/// The trait has no `Send` bound; a task that needs one adds it.
pub trait FrameRx: Stream<Item = Bytes> {
    /// Returns the range of frame lengths the layer carries.
    fn frame_size(&self) -> FrameSize;
}

impl<R: FrameRx + Unpin + ?Sized> FrameRx for &mut R {
    fn frame_size(&self) -> FrameSize {
        (**self).frame_size()
    }
}
