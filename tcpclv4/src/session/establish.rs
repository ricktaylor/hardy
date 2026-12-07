use std::{net::SocketAddr, num::NonZeroUsize};

use futures::{Stream, stream::SplitStream};
use hardy_bpa::cla::ClaAddress;
use hardy_bpv7::eid::NodeId;
use tokio::{
    spawn,
    sync::{mpsc, oneshot},
};
use tracing::debug;
#[cfg(feature = "instrument")]
use tracing::{Instrument, Span, instrument};

use crate::{
    codec::{self, Message, SessionTermReasonCode},
    context::ConnectionContext,
    error::ConnectError,
    registry::{Origin, SessionHandle},
    session::{Session, SessionParameters, ingest::IngestCommand, writer::WriterHandle},
    transport::Transport,
};

/// Which end of the contact this entity is (RFC 9174 Section 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The dialling entity, which sends its SESS_INIT first.
    Active,
    /// The accepting entity, which answers the peer's.
    Passive,
}

/// A session in the Established state (RFC 9174 Section 3.1), not yet
/// registered with the entity.
///
/// [`establish`] is its only constructor and [`run`](Self::run) its only
/// consumer, so a session never runs unregistered and is never left
/// registered after its close.
pub(crate) struct Established<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    session: Session<R>,
    ingest_rx: mpsc::Receiver<IngestCommand>,
    handle: SessionHandle,
    remote_addr: SocketAddr,
    peer_node_id: Option<NodeId>,
}

impl<R> Established<R>
where
    R: Stream<Item = Result<Message, codec::Error>> + Unpin,
{
    /// Registers the session, runs it to its close and unregisters it.
    ///
    /// `registered` fires once the session is in its pool: a dial waits on
    /// it, so the forward that asked for the dial finds the session instead
    /// of dialling again.
    #[cfg_attr(feature = "instrument", instrument(skip_all))]
    pub(crate) async fn run(
        self,
        context: &ConnectionContext,
        origin: Origin,
        registered: Option<oneshot::Sender<()>>,
    ) {
        let Self {
            session,
            ingest_rx,
            handle,
            remote_addr,
            peer_node_id,
        } = self;
        let local_addr = handle.local_addr;

        context
            .registry
            .register_session(
                context.sink.clone(),
                handle,
                remote_addr,
                origin,
                peer_node_id,
            )
            .await;

        metrics::counter!("tcpclv4.session.established").increment(1);

        // Nobody is waiting if the dial was dropped.
        if let Some(registered) = registered {
            _ = registered.send(());
        }

        session.run(ingest_rx).await;

        debug!(%local_addr, %remote_addr, "Session closed");

        context
            .registry
            .unregister_session(local_addr, remote_addr)
            .await
    }
}

/// Exchanges SESS_INIT with the peer and starts the writer task.
///
/// The roles differ only in which entity sends SESS_INIT first (RFC 9174
/// Section 4.3). A protocol failure terminates the transport before the
/// error returns.
#[cfg_attr(feature = "instrument", instrument(skip(context, transport)))]
pub(crate) async fn establish<T>(
    context: &ConnectionContext,
    role: Role,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    mut transport: T,
) -> Result<Established<SplitStream<T>>, ConnectError>
where
    T: Transport + Send + 'static,
{
    // RFC 9174 Section 4.3: the active entity sends its SESS_INIT first.
    if role == Role::Active {
        context
            .send_session_init(&mut transport, None, local_addr, remote_addr)
            .await?;
    }

    let peer_init = context
        .recv_session_init(&mut transport, local_addr, remote_addr)
        .await?;

    if role == Role::Passive {
        context
            .send_session_init(
                &mut transport,
                peer_init.node_id.as_ref(),
                local_addr,
                remote_addr,
            )
            .await?;
    }

    // RFC 9174 Section 4.8: no session extension item type is understood
    // here, so a critical one ends the session.
    if let Some(item) = peer_init
        .session_extensions
        .iter()
        .find(|extension| extension.flags.critical)
    {
        debug!(%local_addr, %remote_addr, "Peer sent an unknown critical session extension item of type {}", item.item_type);
        context
            .terminate_contact(transport, SessionTermReasonCode::ContactFailure)
            .await;
        return Err(ConnectError::InvalidProtocol);
    }

    // RFC 9174 Section 4.7: a peer whose Segment MRU is zero can receive
    // no segment, so the session is refused.
    let Some(segment_mtu) = negotiate_segment_mtu(peer_init.segment_mru) else {
        debug!(%local_addr, %remote_addr, "Peer advertised a Segment MRU of zero");
        context
            .terminate_contact(transport, SessionTermReasonCode::ContactFailure)
            .await;
        return Err(ConnectError::InvalidProtocol);
    };

    // RFC 9174 Section 4.7: the keepalive is the minimum of the two
    // SESS_INIT values.
    let keepalive_interval = context
        .keepalive_interval
        .negotiate(peer_init.keepalive_interval)
        .duration();

    let parameters = SessionParameters {
        peer_node: peer_init.node_id.clone(),
        peer_addr: Some(ClaAddress::Tcp(remote_addr)),
        keepalive_interval,
        segment_mtu,
        // Clamped in u64 so the reassembly guard stays satisfiable on a
        // target whose `usize` is narrower.
        transfer_mru: usize::try_from(context.transfer_mru.get().min(isize::MAX as u64))
            .expect("clamped into the addressable range"),
        peer_transfer_mru: peer_init.transfer_mru,
        teardown_timeout: context.contact_timeout_duration(),
    };

    // Split so the writer task can send keepalives while `dispatch()`
    // blocks the loop.
    let (transport_writer, reader) = transport.split();
    let (writer_handle, writer_task) = WriterHandle::with_writer(
        transport_writer,
        keepalive_interval,
        context.session_cancel_token.clone(),
    );

    // Outside the `TaskPool`: the session owns the writer through
    // `WriteCommand::Close` and the token, and joins it before closing.
    let task = async move {
        writer_task.run().await;
    };
    #[cfg(feature = "instrument")]
    let task = {
        let span = tracing::trace_span!(parent: None, "session_writer");
        span.follows_from(Span::current());
        Instrument::instrument(task, span)
    };
    spawn(task);

    let (tx, from_sink) = mpsc::channel(1);
    let (session, ingest_rx) = Session::new(
        reader,
        writer_handle,
        context.sink.clone(),
        parameters,
        from_sink,
        context.session_cancel_token.clone(),
    );
    Ok(Established {
        session,
        ingest_rx,
        handle: SessionHandle { tx, local_addr },
        remote_addr,
        peer_node_id: peer_init.node_id,
    })
}

/// The peer's Segment MRU as a sendable segment size, clamped in u64 to the
/// allocator's bound.
///
/// `None` for a peer that advertised zero: RFC 9174 Section 4.6 permits it,
/// but no segment can be sent to such a peer, and segmenting against it never
/// terminates.
fn negotiate_segment_mtu(peer_segment_mru: u64) -> Option<NonZeroUsize> {
    NonZeroUsize::new(
        usize::try_from(peer_segment_mru.min(isize::MAX as u64))
            .expect("clamped into the addressable range"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // UT-TCP-03
    #[test]
    fn negotiate_segment_mtu_cases() {
        assert_eq!(negotiate_segment_mtu(16384), NonZeroUsize::new(16384));
        assert_eq!(
            negotiate_segment_mtu(u64::MAX),
            NonZeroUsize::new(isize::MAX as usize)
        );
        assert_eq!(negotiate_segment_mtu(0), None);
    }
}
