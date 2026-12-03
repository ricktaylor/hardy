// The transmit contract: reserve, write in place, send; the wake-ups a
// link gives the reservations waiting on it; and the header layer that
// shows a stack composing over it.

mod common;

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use hardy_frame::{FrameSize, FrameTx, TxError, TxPermit};

use self::common::{
    HEADER, Header, Slot, WakeFlag, fixed, granted, poll_once, poll_with, ready, size,
};

#[test]
fn send_copies_the_frame_into_the_slot_and_delivers_it() {
    let link = Slot::new(size(1, 8));
    assert_eq!(ready(link.send(b"abc")), Ok(()));
    assert_eq!(ready(link.send(b"defgh")), Ok(()));
    assert_eq!(link.sent(), vec![b"abc".to_vec(), b"defgh".to_vec()]);
}

#[test]
fn a_frame_outside_the_size_is_refused_without_waiting_for_a_buffer() {
    let link = Slot::new(size(4, 8));
    // Closed, so a send that reserved would wait forever.
    link.close();
    assert_eq!(
        ready(link.send(&[0; 9])),
        Err(TxError::BadLength {
            len: 9,
            size: size(4, 8)
        })
    );
    assert_eq!(
        ready(link.send(&[0; 3])),
        Err(TxError::BadLength {
            len: 3,
            size: size(4, 8)
        })
    );
    assert!(link.sent().is_empty());
}

#[test]
fn a_permit_lends_the_longest_frame_and_sends_a_prefix_of_it() {
    let link = Slot::new(size(1, 8));
    let mut permit = ready(link.reserve());
    assert_eq!(permit.as_mut().len(), 8);
    permit.as_mut()[..2].copy_from_slice(b"hi");
    assert_eq!(permit.send(2), Ok(()));
    assert_eq!(link.sent(), vec![b"hi".to_vec()]);
}

#[test]
fn a_permit_refuses_a_length_outside_the_size() {
    let link = Slot::new(size(4, 8));
    let permit = ready(link.reserve());
    assert_eq!(
        permit.send(2),
        Err(TxError::BadLength {
            len: 2,
            size: size(4, 8)
        })
    );
    assert!(link.sent().is_empty());
}

#[test]
fn a_permit_dropped_unsent_sends_nothing_and_releases_its_buffer() {
    let link = Slot::new(fixed(4));
    let mut permit = ready(link.reserve());
    permit.as_mut().copy_from_slice(b"lost");
    drop(permit);
    assert!(link.sent().is_empty());
    assert!(poll_once(link.reserve()).is_ready());
}

#[test]
fn a_held_permit_makes_the_next_reservation_wait() {
    let link = Slot::new(fixed(4));
    let mut permit = ready(link.reserve());
    assert!(poll_once(link.reserve()).is_pending());
    permit.as_mut().copy_from_slice(b"held");
    assert_eq!(permit.send(4), Ok(()));
    assert!(poll_once(link.reserve()).is_ready());
}

#[test]
fn a_waiting_send_is_woken_when_the_link_frees_a_buffer() {
    let link = Slot::new(fixed(4));
    let permit = ready(link.reserve());
    let flag = WakeFlag::new();
    let mut send = pin!(link.send(b"next"));
    assert!(poll_with(send.as_mut(), &flag).is_pending());
    assert!(!flag.take());
    drop(permit);
    assert!(flag.take());
    assert_eq!(poll_with(send.as_mut(), &flag), Poll::Ready(Ok(())));
    assert_eq!(link.sent(), vec![b"next".to_vec()]);
}

// Records, when it is woken, whether the slot's mutex is unlocked, as a
// reservation polled on another thread at that moment would find it.
struct FreeOnWake {
    link: Arc<Slot>,
    free: AtomicBool,
}

impl Wake for FreeOnWake {
    fn wake(self: Arc<Self>) {
        self.free.store(self.link.slot_is_free(), Ordering::Relaxed);
    }
}

#[test]
fn the_slot_is_free_before_the_next_reservation_is_woken() {
    let link = Arc::new(Slot::new(fixed(4)));
    let permit = ready(link.reserve());
    let probe = Arc::new(FreeOnWake {
        link: Arc::clone(&link),
        free: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&probe));
    let mut reservation = pin!(link.reserve());
    assert!(
        reservation
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    drop(permit);
    assert!(probe.free.load(Ordering::Relaxed));
    assert!(
        reservation
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_ready()
    );
}

#[test]
fn waiting_reservations_are_granted_in_first_polled_order() {
    let link = Slot::new(fixed(4));
    let mut permit = ready(link.reserve());
    let (first_flag, second_flag) = (WakeFlag::new(), WakeFlag::new());
    let mut first_reservation = pin!(link.reserve());
    let mut second_reservation = pin!(link.reserve());
    assert!(poll_with(first_reservation.as_mut(), &first_flag).is_pending());
    assert!(poll_with(second_reservation.as_mut(), &second_flag).is_pending());
    permit.as_mut().copy_from_slice(b"held");
    assert_eq!(permit.send(4), Ok(()));
    assert!(first_flag.take());
    assert!(!second_flag.take());
    // Polled before the first is granted, the second still waits behind it.
    assert!(poll_with(second_reservation.as_mut(), &second_flag).is_pending());
    let mut permit = granted(poll_with(first_reservation.as_mut(), &first_flag));
    permit.as_mut().copy_from_slice(b"1st!");
    assert_eq!(permit.send(4), Ok(()));
    assert!(second_flag.take());
    let mut permit = granted(poll_with(second_reservation.as_mut(), &second_flag));
    permit.as_mut().copy_from_slice(b"2nd!");
    assert_eq!(permit.send(4), Ok(()));
    assert_eq!(
        link.sent(),
        vec![b"held".to_vec(), b"1st!".to_vec(), b"2nd!".to_vec()]
    );
}

#[test]
fn a_dropped_waiting_send_sends_nothing_and_gives_up_its_place() {
    let link = Slot::new(fixed(4));
    let permit = ready(link.reserve());
    let (send_flag, reservation_flag) = (WakeFlag::new(), WakeFlag::new());
    let mut send = Box::pin(link.send(b"gone"));
    assert!(poll_with(send.as_mut(), &send_flag).is_pending());
    let mut reservation = pin!(link.reserve());
    assert!(poll_with(reservation.as_mut(), &reservation_flag).is_pending());
    drop(send);
    drop(permit);
    assert!(reservation_flag.take());
    let mut permit = granted(poll_with(reservation.as_mut(), &reservation_flag));
    permit.as_mut().copy_from_slice(b"next");
    assert_eq!(permit.send(4), Ok(()));
    assert_eq!(link.sent(), vec![b"next".to_vec()]);
}

#[test]
fn a_closed_link_never_grants_again() {
    let link = Slot::new(fixed(4));
    link.close();
    assert!(poll_once(link.reserve()).is_pending());
    assert!(poll_once(link.reserve()).is_pending());
    assert!(poll_once(link.send(b"four")).is_pending());
    assert!(link.sent().is_empty());
}

#[test]
fn a_refused_frame_is_dropped_and_the_link_continues() {
    let link = Slot::new(fixed(4));
    link.refuse(true);
    assert_eq!(ready(link.send(b"gone")), Err(TxError::Dropped));
    link.refuse(false);
    assert_eq!(ready(link.send(b"kept")), Ok(()));
    assert_eq!(link.sent(), vec![b"kept".to_vec()]);
}

#[test]
fn a_shared_link_is_the_link_it_shares() {
    let link = Arc::new(Slot::new(size(1, 8)));
    let reference = &*link;
    assert_eq!(reference.frame_size(), link.frame_size());
    assert_eq!(ready(reference.send(b"by ref")), Ok(()));
    assert_eq!(ready(link.send(b"by arc")), Ok(()));
    let mut permit = ready(FrameTx::reserve(&link));
    permit.as_mut()[..1].copy_from_slice(b"!");
    assert_eq!(permit.send(1), Ok(()));
    assert_eq!(
        link.sent(),
        vec![b"by ref".to_vec(), b"by arc".to_vec(), b"!".to_vec()]
    );
}

#[test]
fn a_header_layer_offers_the_size_behind_its_header() {
    let layer = Header::new(Slot::new(size(46, 100))).unwrap();
    assert_eq!(layer.frame_size(), size(46 - HEADER, 100 - HEADER));
    assert!(Header::new(Slot::new(fixed(HEADER))).is_none());
}

#[test]
fn a_header_layer_writes_its_header_in_front_of_the_payload_in_place() {
    let link = Arc::new(Slot::new(size(46, 100)));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    let mut permit = ready(layer.reserve());
    assert_eq!(permit.as_mut().len(), 100 - HEADER);
    let payload = [0xAB; 50];
    permit.as_mut()[..payload.len()].copy_from_slice(&payload);
    assert_eq!(permit.send(payload.len()), Ok(()));
    let mut expected = vec![0, 50];
    expected.extend_from_slice(&payload);
    assert_eq!(link.sent(), vec![expected]);
}

#[test]
fn a_header_layer_passes_the_refusal_below_up_unchanged() {
    let link = Arc::new(Slot::new(size(46, 100)));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    link.refuse(true);
    assert_eq!(ready(layer.send(&[1; 44])), Err(TxError::Dropped));
    // The layer's own minimum keeps the frame below at its minimum.
    link.refuse(false);
    assert_eq!(ready(layer.send(&[1; 44])), Ok(()));
    assert_eq!(link.sent()[0].len(), 46);
    assert_eq!(
        ready(layer.send(&[1; 43])),
        Err(TxError::BadLength {
            len: 43,
            size: size(44, 98)
        })
    );
}

#[test]
fn a_header_layer_caps_its_size_at_what_the_length_field_can_say() {
    let link = Arc::new(Slot::new(FrameSize::up_to(70_000).unwrap()));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    assert_eq!(layer.frame_size(), size(1, u16::MAX.into()));
    let mut permit = ready(layer.reserve());
    assert_eq!(permit.as_mut().len(), usize::from(u16::MAX));
    assert_eq!(permit.send(u16::MAX.into()), Ok(()));
    assert_eq!(link.sent()[0].len(), usize::from(u16::MAX) + HEADER);
    assert_eq!(link.sent()[0][..HEADER], [0xFF, 0xFF]);
}

#[test]
fn a_header_layers_permit_refuses_a_length_outside_the_layers_size() {
    let link = Arc::new(Slot::new(size(46, 100)));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    let permit = ready(layer.reserve());
    assert_eq!(
        permit.send(43),
        Err(TxError::BadLength {
            len: 43,
            size: size(44, 98)
        })
    );
    let permit = ready(layer.reserve());
    assert_eq!(
        permit.send(99),
        Err(TxError::BadLength {
            len: 99,
            size: size(44, 98)
        })
    );
    assert!(link.sent().is_empty());
}

#[test]
fn a_waiting_reservation_below_keeps_the_layer_waiting() {
    let link = Arc::new(Slot::new(size(46, 100)));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    let permit = ready(link.reserve());
    assert!(poll_once(layer.reserve()).is_pending());
    drop(permit);
    assert!(poll_once(layer.reserve()).is_ready());
}

#[test]
fn a_layer_is_woken_when_the_link_below_frees_a_buffer() {
    let link = Arc::new(Slot::new(size(46, 100)));
    let layer = Header::new(Arc::clone(&link)).unwrap();
    let permit = ready(link.reserve());
    let flag = WakeFlag::new();
    let mut send = pin!(layer.send(&[7; 50]));
    assert!(poll_with(send.as_mut(), &flag).is_pending());
    drop(permit);
    assert!(flag.take());
    assert_eq!(poll_with(send.as_mut(), &flag), Poll::Ready(Ok(())));
    assert_eq!(link.sent()[0].len(), 50 + HEADER);
}
