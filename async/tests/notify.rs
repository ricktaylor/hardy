#![cfg(feature = "tokio")]

use core::task::Poll;

use hardy_async::Notify;

#[tokio::test]
async fn notify_one_before_waiter_stores_permit() {
    let notify = Notify::new();
    notify.notify_one();

    let notified = notify.notified();
    futures::pin_mut!(notified);
    assert_eq!(futures::poll!(notified.as_mut()), Poll::Ready(()));
}

#[tokio::test]
async fn notify_waiters_before_waiter_is_lost() {
    let notify = Notify::new();
    notify.notify_waiters();

    let notified = notify.notified();
    futures::pin_mut!(notified);
    assert_eq!(futures::poll!(notified.as_mut()), Poll::Pending);
}

// A notified() future created before notify_waiters() is woken by it.
#[tokio::test]
async fn notify_waiters_wakes_registered_waiter() {
    let notify = Notify::new();

    let notified = notify.notified();
    futures::pin_mut!(notified);
    assert_eq!(futures::poll!(notified.as_mut()), Poll::Pending);

    notify.notify_waiters();
    assert_eq!(futures::poll!(notified.as_mut()), Poll::Ready(()));
}
