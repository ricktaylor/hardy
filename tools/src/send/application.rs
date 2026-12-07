use std::{
    fmt::{self, Display, Formatter},
    sync::OnceLock,
    time::{Duration, Instant},
};

use hardy_bpa::{
    Bytes, async_trait,
    services::{self, ApplicationSink, SendOptions, StatusNotify},
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{
    bundle::Id,
    eid::{Eid, NodeId},
    status_report::ReasonCode,
};
use time::OffsetDateTime;
use tokio::sync::{Mutex, watch};

use crate::duration::format_duration;

/// The tail of a line naming the reason code a node gave, when it gave one.
pub struct Reason(pub Option<ReasonCode>);

impl Display for Reason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            None | Some(ReasonCode::NoAdditionalInformation) => Ok(()),
            Some(reason) => write!(f, ": {reason:?}"),
        }
    }
}

/// The event that ends the wait for the sent bundle's fate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A node reported delivering the bundle to its destination.
    Delivered,
    /// Another node reported deleting the bundle.
    Deleted,
    /// This command's own node reported deleting the bundle, so it never
    /// reached the peer and the peer's handling of it is still untested.
    DeletedHere,
    /// A bundle was delivered to this application.
    Reply,
}

/// What `on_register` hands over: the EID the command is registered on and
/// the sink it sends through.
///
/// Held as one value, so there is no moment at which the application has a
/// sink and not the EID it sends from.
struct Registration {
    source: Eid,
    sink: Box<dyn ApplicationSink>,
}

/// The bundle the command sent, once the BPA has taken it.
struct Sent {
    id: Id,
    at: Instant,
}

pub struct Application {
    /// The node the command runs as, which tells a deletion by a peer from
    /// one by this command's own BPA.
    node: NodeId,
    registration: OnceLock<Registration>,
    // Held across the send and the line announcing it, so a status report
    // that reaches the application before the send returns is handled once
    // the bundle's id is recorded and printed.
    sent: Mutex<Option<Sent>>,
    outcome: watch::Sender<Option<Outcome>>,
}

impl Application {
    pub fn new(node: NodeId) -> Self {
        Self {
            node,
            registration: OnceLock::new(),
            sent: Mutex::new(None),
            outcome: watch::Sender::new(None),
        }
    }

    pub async fn send(
        &self,
        destination: Eid,
        payload: Bytes,
        lifetime: Duration,
        options: Option<SendOptions>,
    ) -> services::Result<Id> {
        let registration = self
            .registration
            .get()
            .ok_or(services::Error::Disconnected)?;

        let mut sent = self.sent.lock().await;
        let at = Instant::now();
        let len = payload.len();
        let id = registration
            .sink
            .send(destination.clone(), payload, lifetime, options)
            .await?;
        *sent = Some(Sent { id: id.clone(), at });
        println!(
            "Sent {id}: {len} bytes from {} to {destination}, lifetime {}",
            registration.source,
            format_duration(lifetime)
        );
        Ok(id)
    }

    #[cfg(test)]
    async fn record_sent(&self, id: Id) {
        *self.sent.lock().await = Some(Sent {
            id,
            at: Instant::now(),
        });
    }

    // The whole milliseconds since the send, when `subject` is the bundle
    // this command sent.
    //
    // RFC 9171 Section 6.1.1 identifies a report's subject by the source and
    // creation timestamp of the bundle, plus the offset and length of the
    // fragment when the subject is one. A hop that fragments the bundle
    // therefore reports an id this one does not equal, so the fragment info
    // is left out of the comparison.
    async fn elapsed(&self, subject: &Id) -> Option<Duration> {
        self.sent
            .lock()
            .await
            .as_ref()
            .filter(|sent| {
                sent.id.source == subject.source && sent.id.timestamp == subject.timestamp
            })
            .map(|sent| {
                let elapsed = sent.at.elapsed();
                Duration::new(elapsed.as_secs(), elapsed.subsec_millis() * 1_000_000)
            })
    }

    // The first outcome wins; a later report cannot change the exit code.
    fn resolve(&self, outcome: Outcome) {
        self.outcome.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(outcome);
            true
        });
    }

    pub async fn resolved(&self) -> Outcome {
        let mut outcomes = self.outcome.subscribe();
        (*outcomes
            .wait_for(Option::is_some)
            .await
            .expect("the sender is a field of self"))
        .expect("wait_for returns only a Some")
    }

    // A deletion by the command's own node is not the peer's verdict: the
    // bundle never left here, so it says nothing about what the peer would
    // have done with it.
    fn deletion(&self, from: &Eid) -> Outcome {
        if from.to_node_id().is_ok_and(|from| from == self.node) {
            Outcome::DeletedHere
        } else {
            Outcome::Deleted
        }
    }
}

#[async_trait]
impl services::Application for Application {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ApplicationSink>) {
        if self
            .registration
            .set(Registration {
                source: source.clone(),
                sink,
            })
            .is_err()
        {
            tracing::warn!("Registered twice");
        }
    }

    async fn on_unregister(&self, _endpoint: &Eid) {}

    async fn on_deliver(
        &self,
        _endpoint: &Eid,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> services::Result<()> {
        let payload = buffer_stream(stream, total_len).await?;
        println!(
            "Reply from {}: {} bytes {bundle_id}",
            bundle_id.source,
            payload.len()
        );
        // The payload is whatever the peer sent, so it is escaped rather
        // than let loose on the terminal.
        if let Ok(text) = str::from_utf8(&payload) {
            println!("  {}", text.escape_debug());
        }
        self.resolve(Outcome::Reply);
        Ok(())
    }

    async fn on_status_notify(
        &self,
        subject: &Id,
        from: &Eid,
        kind: StatusNotify,
        reason: ReasonCode,
        timestamp: Option<OffsetDateTime>,
    ) {
        let elapsed = self.elapsed(subject).await;
        let verb = match kind {
            StatusNotify::Received => "Received",
            StatusNotify::Forwarded => "Forwarded",
            StatusNotify::Delivered => "Delivered",
            StatusNotify::Deleted => "Deleted",
        };
        let after = elapsed.map_or_else(
            || format!(" {subject}"),
            |elapsed| format!(" after {}", format_duration(elapsed)),
        );

        // RFC 9171 Section 6.1.1 gives one reason code for the whole status
        // report, and Table 1 lists reasons a bundle was deleted, so a
        // reception or forwarding assertion sharing the record with a
        // deletion carries the deletion's reason rather than its own.
        let reason = Reason(matches!(kind, StatusNotify::Deleted).then_some(reason));

        // The reporting node's own clock, which RFC 9171 does not require to
        // agree with this one, so it is printed as given rather than folded
        // into the elapsed time.
        let at = timestamp.map_or_else(String::new, |timestamp| format!(" ({timestamp})"));
        println!("{verb} at {from}{after}{at}{reason}");

        if elapsed.is_none() {
            return;
        }
        match kind {
            StatusNotify::Delivered => self.resolve(Outcome::Delivered),
            StatusNotify::Deleted => self.resolve(self.deletion(from)),
            StatusNotify::Received | StatusNotify::Forwarded => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use hardy_bpa::services::Application as _;
    use hardy_bpv7::{bundle::FragmentInfo, creation_timestamp::CreationTimestamp};

    use super::*;

    fn application() -> Application {
        Application::new("ipn:1.0".parse::<Eid>().unwrap().to_node_id().unwrap())
    }

    fn id(source: &str) -> Id {
        Id {
            source: source.parse().unwrap(),
            timestamp: CreationTimestamp::default(),
            fragment_info: None,
        }
    }

    async fn report(application: &Application, id: &Id, kind: StatusNotify) {
        reported_by(application, id, kind, "ipn:2.0").await
    }

    async fn reported_by(application: &Application, id: &Id, kind: StatusNotify, from: &str) {
        let from = from.parse().unwrap();
        application
            .on_status_notify(id, &from, kind, ReasonCode::NoAdditionalInformation, None)
            .await
    }

    // A report about a bundle this application did not send cannot end the
    // wait; only a deletion of the sent bundle does.
    #[tokio::test]
    async fn only_a_report_on_the_sent_bundle_resolves() {
        let application = application();
        let sent = id("ipn:1.5");
        application.record_sent(sent.clone()).await;

        report(&application, &id("ipn:1.6"), StatusNotify::Deleted).await;
        assert_eq!(*application.outcome.borrow(), None);

        report(&application, &sent, StatusNotify::Forwarded).await;
        assert_eq!(*application.outcome.borrow(), None);

        report(&application, &sent, StatusNotify::Deleted).await;
        assert_eq!(*application.outcome.borrow(), Some(Outcome::Deleted));
    }

    // RFC 9171 Section 6.1.1: a report about a fragment names the fragment,
    // so the subject is matched without the fragment info.
    #[tokio::test]
    async fn a_report_on_a_fragment_of_the_sent_bundle_resolves() {
        let application = application();
        let sent = id("ipn:1.5");
        application.record_sent(sent.clone()).await;

        let fragment = Id {
            fragment_info: Some(FragmentInfo {
                offset: 1024,
                total_adu_length: 4096,
            }),
            ..sent
        };
        report(&application, &fragment, StatusNotify::Deleted).await;
        assert_eq!(*application.outcome.borrow(), Some(Outcome::Deleted));
    }

    // A deletion reported after a delivery, as a hop that discards a bundle
    // it has already handed off may send, leaves the outcome delivered.
    #[tokio::test]
    async fn the_first_outcome_wins() {
        let application = application();
        let sent = id("ipn:1.5");
        application.record_sent(sent.clone()).await;

        report(&application, &sent, StatusNotify::Delivered).await;
        report(&application, &sent, StatusNotify::Deleted).await;
        assert_eq!(*application.outcome.borrow(), Some(Outcome::Delivered));
    }

    // A deletion reported by the command's own node is told apart from a
    // peer's, since the bundle never left this node.
    #[tokio::test]
    async fn a_deletion_by_this_node_is_not_a_peers() {
        let application = application();
        let sent = id("ipn:1.5");
        application.record_sent(sent.clone()).await;

        reported_by(&application, &sent, StatusNotify::Deleted, "ipn:1.0").await;
        assert_eq!(*application.outcome.borrow(), Some(Outcome::DeletedHere));
    }
}
