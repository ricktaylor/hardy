// Fixtures shared between the integration-test binaries: an in-memory
// link with one slot of frame memory that wakes the reservations waiting
// on it, a length-prefix header layer over any `FrameTx`, a `FrameRx` over
// a list of frames, and hand polling without a runtime.
#![allow(dead_code, reason = "each test binary uses a subset of the fixtures")]

use std::{
    collections::VecDeque,
    future::Future,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use bytes::Bytes;
use futures::{Stream, task::noop_waker_ref};
use hardy_frame::{FrameRx, FrameSize, FrameTx, TxError, TxPermit};

pub fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
    let mut future = pin!(future);
    future
        .as_mut()
        .poll(&mut Context::from_waker(noop_waker_ref()))
}

pub fn ready<F: Future>(future: F) -> F::Output {
    granted(poll_once(future))
}

pub fn granted<T>(poll: Poll<T>) -> T {
    match poll {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the future was not ready"),
    }
}

// A waker that sets a flag when it is woken.
pub struct WakeFlag(AtomicBool);

impl WakeFlag {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(AtomicBool::new(false)))
    }

    // Whether the waker was woken since the last call, which clears it.
    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub fn poll_with<F: Future>(future: Pin<&mut F>, flag: &Arc<WakeFlag>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(&Waker::from(Arc::clone(flag))))
}

pub fn size(min: usize, max: usize) -> FrameSize {
    FrameSize::new(min..=max).unwrap()
}

pub fn fixed(len: usize) -> FrameSize {
    FrameSize::fixed(len).unwrap()
}

// A link with one slot of frame memory, as a ring buffer with one entry: a
// permit that is sent or dropped frees the slot and wakes the front of the
// queue, as a ring buffer wakes on a freed slot.
pub struct Slot {
    size: FrameSize,
    slot: Mutex<Vec<u8>>,
    queue: Mutex<Queue>,
    sent: Mutex<Vec<Vec<u8>>>,
    closed: AtomicBool,
    refusing: AtomicBool,
}

// The reservations waiting for the slot, in the order they were first
// polled, each with the waker of its latest poll.
#[derive(Default)]
struct Queue {
    next_ticket: usize,
    waiting: VecDeque<(usize, Waker)>,
}

impl Queue {
    fn is_front(&self, ticket: usize) -> bool {
        self.waiting.front().is_some_and(|(t, _)| *t == ticket)
    }

    fn wake_front(&self) {
        if let Some((_, waker)) = self.waiting.front() {
            waker.wake_by_ref();
        }
    }
}

impl Slot {
    pub fn new(size: FrameSize) -> Self {
        Self {
            size,
            slot: Mutex::new(vec![0; size.max()]),
            queue: Mutex::new(Queue::default()),
            sent: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            refusing: AtomicBool::new(false),
        }
    }

    // The frames sent so far, in the order they left.
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.sent.lock().unwrap().clone()
    }

    // Closes the link: no reservation is granted again.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    // Whether every frame sent from now on is refused as dropped.
    pub fn refuse(&self, refusing: bool) {
        self.refusing.store(refusing, Ordering::Relaxed);
    }

    pub fn slot_is_free(&self) -> bool {
        self.slot.try_lock().is_ok()
    }
}

// A reservation on a `Slot`: queued from its first poll until it is
// granted or dropped.
pub struct Reserve<'a> {
    link: &'a Slot,
    ticket: Option<usize>,
}

impl<'a> Future for Reserve<'a> {
    type Output = SlotPermit<'a>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<SlotPermit<'a>> {
        let link = self.link;
        if link.closed.load(Ordering::Relaxed) {
            return Poll::Pending;
        }
        let mut queue = link.queue.lock().unwrap();
        let ticket = match self.ticket {
            Some(ticket) => {
                if let Some(entry) = queue.waiting.iter_mut().find(|(t, _)| *t == ticket) {
                    entry.1 = cx.waker().clone();
                }
                ticket
            }
            None => {
                let ticket = queue.next_ticket;
                queue.next_ticket += 1;
                queue.waiting.push_back((ticket, cx.waker().clone()));
                self.ticket = Some(ticket);
                ticket
            }
        };
        if queue.is_front(ticket)
            && let Ok(slot) = link.slot.try_lock()
        {
            queue.waiting.pop_front();
            self.ticket = None;
            return Poll::Ready(SlotPermit {
                slot: Some(slot),
                link,
            });
        }
        Poll::Pending
    }
}

impl Drop for Reserve<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else {
            return;
        };
        let mut queue = self.link.queue.lock().unwrap();
        let was_front = queue.is_front(ticket);
        queue.waiting.retain(|(t, _)| *t != ticket);
        if was_front {
            queue.wake_front();
        }
    }
}

pub struct SlotPermit<'a> {
    // `None` only inside `drop`, so the mutex is unlocked before the front of
    // the queue is woken: fields are dropped after `Drop::drop` returns, and a
    // reservation woken while the mutex is locked fails `try_lock` and is
    // never woken again.
    slot: Option<MutexGuard<'a, Vec<u8>>>,
    link: &'a Slot,
}

impl SlotPermit<'_> {
    fn slot(&mut self) -> &mut Vec<u8> {
        self.slot
            .as_mut()
            .expect("the guard lives until the permit is dropped")
    }
}

impl AsMut<[u8]> for SlotPermit<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.slot()
    }
}

impl TxPermit for SlotPermit<'_> {
    fn send(mut self, len: usize) -> Result<(), TxError> {
        if !self.link.size.contains(len) {
            return Err(TxError::BadLength {
                len,
                size: self.link.size,
            });
        }
        if self.link.refusing.load(Ordering::Relaxed) {
            return Err(TxError::Dropped);
        }
        let frame = self.slot()[..len].to_vec();
        self.link.sent.lock().unwrap().push(frame);
        Ok(())
    }
}

impl Drop for SlotPermit<'_> {
    fn drop(&mut self) {
        drop(self.slot.take());
        self.link.queue.lock().unwrap().wake_front();
    }
}

impl FrameTx for Slot {
    type Permit<'a> = SlotPermit<'a>;

    fn frame_size(&self) -> FrameSize {
        self.size
    }

    fn reserve(&self) -> impl Future<Output = SlotPermit<'_>> + Send {
        Reserve {
            link: self,
            ticket: None,
        }
    }
}

pub const HEADER: usize = 2;

// A layer that puts a `HEADER`-byte big-endian length in front of each
// frame, written in place when the frame is sent.
pub struct Header<T> {
    below: T,
    size: FrameSize,
}

impl<T: FrameTx> Header<T> {
    // `None` if the layer below has no space behind the header, or no frame
    // short enough for the length field.
    pub fn new(below: T) -> Option<Self> {
        let size = below.frame_size().behind(HEADER)?;
        let max = size.max().min(u16::MAX.into());
        let size = FrameSize::new(size.min()..=max)?;
        Some(Self { below, size })
    }
}

pub struct HeaderPermit<P> {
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

pub struct Frames {
    size: FrameSize,
    frames: VecDeque<Bytes>,
}

impl Frames {
    pub fn new(size: FrameSize, frames: impl IntoIterator<Item = Bytes>) -> Self {
        Self {
            size,
            frames: frames.into_iter().collect(),
        }
    }
}

impl Stream for Frames {
    type Item = Bytes;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Bytes>> {
        Poll::Ready(self.frames.pop_front())
    }
}

impl FrameRx for Frames {
    fn frame_size(&self) -> FrameSize {
        self.size
    }
}
