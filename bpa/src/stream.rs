//! Streaming primitives shared across the BPA's trait surfaces: the push
//! side, [`Sender`], which a caller hands to a callee, and the pull side,
//! [`Receiver`], which a callee hands to a caller; each a single-method
//! trait, so the surfaces stay independent of any concrete channel.

use core::{
    fmt::{self, Debug, Display, Formatter},
    mem::take,
};

use futures::FutureExt as _;
use hardy_async::{CancellationToken, async_trait, channel};
use thiserror::Error;

use crate::{Bytes, BytesMut};

/// Returned by [`Sender::send`] once the consumer has gone away, handing the
/// rejected item back. It carries no verdict on the items already sent: a
/// consumer may stop reading because it has accepted them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendError<T>(pub T);

impl<T> Display for SendError<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("stream consumer has gone away")
    }
}

impl<T: Debug> core::error::Error for SendError<T> {}

/// The push side of a stream: a consumer of items the producer delivers one
/// by one with [`send`](Self::send). Fills commute, so `send` takes `&self`
/// and a sender may be shared.
#[async_trait]
pub trait Sender<T>: Send + Sync {
    /// Pushes `item` to the consumer; `Err(SendError(item))` once the
    /// consumer has gone away, after which the producer stops.
    async fn send(&self, item: T) -> Result<(), SendError<T>>;
}

#[async_trait]
impl<T: Send + 'static> Sender<T> for channel::Sender<T> {
    async fn send(&self, item: T) -> Result<(), SendError<T>> {
        channel::Sender::send(self, item)
            .await
            .map_err(|channel::SendError(item)| SendError(item))
    }
}

/// Sends every item in order, stopping at the first one the consumer does
/// not take, which is returned; the items after it are dropped.
pub async fn send_all<T, S: Sender<T> + ?Sized>(
    stream: &S,
    items: impl IntoIterator<Item = T>,
) -> Result<(), SendError<T>> {
    for item in items {
        stream.send(item).await?;
    }
    Ok(())
}

/// Returned by [`Receiver::recv`] once the producer has gone away and no
/// further item will arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecvError;

impl Display for RecvError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("stream producer has gone away")
    }
}

impl core::error::Error for RecvError {}

/// The pull side of a stream: a producer of items the consumer drains one
/// by one with [`recv`](Self::recv). Each `recv` removes an item, so it
/// takes `&mut self` and exactly one consumer drains a stream; a bounded
/// underlying channel backpressures the producer.
#[async_trait]
pub trait Receiver<T>: Send {
    /// Pulls the next item; `Err(RecvError)` once the producer has gone
    /// away, after which the consumer stops.
    async fn recv(&mut self) -> Result<T, RecvError>;
}

#[async_trait]
impl<T: Send + 'static> Receiver<T> for channel::Receiver<T> {
    async fn recv(&mut self) -> Result<T, RecvError> {
        channel::Receiver::recv(self).await.map_err(|_| RecvError)
    }
}

/// A [`Receiver`] whose pull fails the moment `token` is cancelled, even
/// while parked on the inner stream: one broadcast point wakes every
/// in-flight stream of a registration at its teardown.
pub(crate) struct CancellableReceiver<'a, T> {
    pub(crate) inner: &'a mut dyn Receiver<T>,
    pub(crate) token: CancellationToken,
}

#[async_trait]
impl<T: Send> Receiver<T> for CancellableReceiver<'_, T> {
    async fn recv(&mut self) -> Result<T, RecvError> {
        futures::select_biased! {
            _ = self.token.cancelled().fuse() => Err(RecvError),
            r = self.inner.recv().fuse() => r,
        }
    }
}

/// A segment of a bundle's encoded bytes in transit through a streaming
/// trait method.
///
/// `Final` ends the stream, and a consumer stops pulling once it holds it;
/// either payload may be empty. A producer that goes away before delivering
/// `Final` has truncated the bundle, which consumers treat as an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// The next segment of the bundle.
    Next(Bytes),
    /// The last segment of the bundle.
    Final(Bytes),
}

/// A complete in-memory buffer is a one-segment stream: `recv` moves the
/// whole buffer out as a single [`Segment::Final`], and once drained keeps
/// yielding empty `Final`s, as an owned buffer has no producer to lose.
#[async_trait]
impl Receiver<Segment> for Bytes {
    async fn recv(&mut self) -> Result<Segment, RecvError> {
        Ok(Segment::Final(take(self)))
    }
}

/// Errors from [`concat_stream`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConcatError {
    /// The producer went away before delivering [`Segment::Final`].
    #[error("the stream ended before its final segment")]
    Cancelled,

    /// The accumulated segments exceeded the caller's limit.
    #[error("streamed bundle too large: {size} bytes exceeds the maximum of {max} bytes")]
    TooLarge {
        /// The bytes accumulated when the limit was crossed.
        size: usize,
        /// The caller's limit.
        max: usize,
    },
}

/// Accumulates a complete bundle from a segment stream, refusing to grow
/// beyond `max_size` bytes. A one-segment stream is returned without a
/// copy.
pub async fn concat_stream<R: Receiver<Segment> + ?Sized>(
    stream: &mut R,
    max_size: usize,
) -> Result<Bytes, ConcatError> {
    let mut first: Option<Bytes> = None;
    let mut concat: Option<BytesMut> = None;
    let mut total = 0usize;
    loop {
        let (data, last) = match stream.recv().await {
            Ok(Segment::Next(data)) => (data, false),
            Ok(Segment::Final(data)) => (data, true),
            Err(_) => return Err(ConcatError::Cancelled),
        };

        total = total.saturating_add(data.len());
        if total > max_size {
            return Err(ConcatError::TooLarge {
                size: total,
                max: max_size,
            });
        }

        if let Some(current) = concat.as_mut() {
            current.extend_from_slice(&data);
        } else if let Some(head) = first.take() {
            let mut current = match head.try_into_mut() {
                Ok(head) => head,
                Err(head) => {
                    let mut current = BytesMut::with_capacity(head.len() + data.len());
                    current.extend_from_slice(&head);
                    current
                }
            };
            current.extend_from_slice(&data);
            concat = Some(current);
        } else {
            first = Some(data);
        }

        if last {
            break;
        }
    }
    match (first, concat) {
        (Some(data), None) => Ok(data),
        (None, Some(buffer)) => Ok(buffer.into()),
        _ => unreachable!("the loop exits only via a processed Final"),
    }
}

/// Errors from [`buffer_stream`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BufferError {
    /// The producer went away before delivering [`Segment::Final`].
    #[error("the stream ended before its final segment")]
    Cancelled,

    /// The accumulated segments exceeded the declared `total_len`.
    #[error("streamed data too large: {size} bytes exceeds the maximum of {max} bytes")]
    TooLarge {
        /// The bytes accumulated when the declaration was crossed.
        size: usize,
        /// The declared `total_len`.
        max: usize,
    },

    /// The declared `total_len` cannot be indexed as `usize` on this target.
    #[error("declared length of {total_len} bytes is unaddressable on this target")]
    Unaddressable {
        /// The declared length.
        total_len: u64,
    },

    /// The stream completed with fewer bytes than its declared `total_len`.
    #[error("stream delivered {size} bytes of the {expected} declared")]
    Underrun {
        /// The bytes delivered.
        size: usize,
        /// The declared `total_len`.
        expected: usize,
    },
}

/// Buffers a segment stream into contiguous bytes, enforcing the declared
/// `total_len` exactly: the convenience of an implementation that needs the
/// whole bundle or payload in memory.
pub async fn buffer_stream<R: Receiver<Segment> + ?Sized>(
    stream: &mut R,
    total_len: u64,
) -> Result<Bytes, BufferError> {
    let total_len =
        usize::try_from(total_len).map_err(|_| BufferError::Unaddressable { total_len })?;
    let data = concat_stream(stream, total_len)
        .await
        .map_err(|e| match e {
            ConcatError::Cancelled => BufferError::Cancelled,
            ConcatError::TooLarge { size, max } => BufferError::TooLarge { size, max },
        })?;
    if data.len() != total_len {
        return Err(BufferError::Underrun {
            size: data.len(),
            expected: total_len,
        });
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use hardy_async::channel::bounded;

    use super::*;

    async fn feed(segments: Vec<Segment>) -> channel::Receiver<Segment> {
        let (tx, rx) = bounded(segments.len().max(1));
        for segment in segments {
            channel::Sender::send(&tx, segment).await.unwrap();
        }
        rx
    }

    #[tokio::test]
    async fn send_all_returns_the_first_item_the_consumer_does_not_take() {
        let (tx, rx) = bounded::<u32>(3);
        send_all(&tx, [1, 2, 3]).await.unwrap();
        let mut received = Vec::new();
        for _ in 0..3 {
            received.push(rx.recv().await.unwrap());
        }
        assert_eq!(received, [1, 2, 3]);

        drop(rx);
        assert_eq!(send_all(&tx, [4, 5]).await, Err(SendError(4)));
    }

    #[tokio::test]
    async fn concat_reassembles_multi_segment_streams() {
        let mut rx = feed(vec![
            Segment::Next(Bytes::from_static(b"he")),
            Segment::Next(Bytes::from_static(b"ll")),
            Segment::Final(Bytes::from_static(b"o")),
        ])
        .await;
        assert_eq!(
            concat_stream(&mut rx, usize::MAX).await.unwrap().as_ref(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn concat_accepts_a_trailing_empty_final() {
        let mut rx = feed(vec![
            Segment::Next(Bytes::from_static(b"data")),
            Segment::Final(Bytes::new()),
        ])
        .await;
        assert_eq!(
            concat_stream(&mut rx, usize::MAX).await.unwrap().as_ref(),
            b"data"
        );
    }

    #[tokio::test]
    async fn concat_fails_a_truncated_stream() {
        let (tx, mut rx) = bounded(1);
        channel::Sender::send(&tx, Segment::Next(Bytes::from_static(b"part")))
            .await
            .unwrap();
        drop(tx);
        assert_eq!(
            concat_stream(&mut rx, usize::MAX).await,
            Err(ConcatError::Cancelled)
        );
    }

    // A bounded(1) channel: only the consumer's pulls let the producer make
    // progress.
    #[tokio::test]
    async fn concat_backpressures_a_bounded_producer() {
        let (tx, mut rx) = bounded(1);
        let producer = tokio::spawn(async move {
            for chunk in [&b"aa"[..], &b"bb"[..]] {
                channel::Sender::send(&tx, Segment::Next(Bytes::from(chunk)))
                    .await
                    .unwrap();
            }
            channel::Sender::send(&tx, Segment::Final(Bytes::from(&b"cc"[..])))
                .await
                .unwrap();
        });
        assert_eq!(
            concat_stream(&mut rx, usize::MAX).await.unwrap().as_ref(),
            b"aabbcc"
        );
        producer.await.unwrap();
    }

    #[tokio::test]
    async fn concat_enforces_the_size_limit() {
        let mut rx = feed(vec![
            Segment::Next(Bytes::from_static(b"0123456789")),
            Segment::Final(Bytes::from_static(b"0123456789")),
        ])
        .await;
        assert_eq!(
            concat_stream(&mut rx, 15).await,
            Err(ConcatError::TooLarge { size: 20, max: 15 })
        );
    }

    #[tokio::test]
    async fn a_whole_buffer_yields_a_single_final() {
        let mut rx = Bytes::from_static(b"data");
        assert_eq!(
            rx.recv().await,
            Ok(Segment::Final(Bytes::from_static(b"data")))
        );
        assert_eq!(rx.recv().await, Ok(Segment::Final(Bytes::new())));
    }

    #[tokio::test]
    async fn an_empty_whole_buffer_is_an_empty_stream_not_a_truncation() {
        let mut rx = Bytes::new();
        assert_eq!(rx.recv().await, Ok(Segment::Final(Bytes::new())));
    }

    #[tokio::test]
    async fn a_whole_buffer_passes_through_buffering_zero_copy() {
        let data = Bytes::from_static(b"zero-copy");
        let mut rx = data.clone();
        let out = buffer_stream(&mut rx, data.len() as u64).await.unwrap();
        assert_eq!(out, data);
        assert_eq!(out.as_ptr(), data.as_ptr());
    }

    #[tokio::test]
    async fn buffer_accepts_an_exact_stream() {
        let mut rx = feed(vec![
            Segment::Next(Bytes::from_static(b"he")),
            Segment::Final(Bytes::from_static(b"llo")),
        ])
        .await;
        assert_eq!(buffer_stream(&mut rx, 5).await.unwrap().as_ref(), b"hello");
    }

    #[tokio::test]
    async fn buffer_rejects_an_underrun() {
        let mut rx = feed(vec![Segment::Final(Bytes::from_static(b"abc"))]).await;
        assert_eq!(
            buffer_stream(&mut rx, 5).await,
            Err(BufferError::Underrun {
                size: 3,
                expected: 5
            })
        );
    }

    #[tokio::test]
    async fn buffer_rejects_an_overrun() {
        let mut rx = feed(vec![Segment::Final(Bytes::from_static(b"abcdef"))]).await;
        assert_eq!(
            buffer_stream(&mut rx, 5).await,
            Err(BufferError::TooLarge { size: 6, max: 5 })
        );
    }

    #[tokio::test]
    async fn buffer_rejects_a_truncated_stream() {
        let (tx, mut rx) = bounded(1);
        channel::Sender::send(&tx, Segment::Next(Bytes::from_static(b"part")))
            .await
            .unwrap();
        drop(tx);
        assert_eq!(
            buffer_stream(&mut rx, 10).await,
            Err(BufferError::Cancelled)
        );
    }
}
