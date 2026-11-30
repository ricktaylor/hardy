//! Constructing a CLA, and the negotiation that precedes it.

use core::{
    fmt::{self, Debug, Formatter},
    num::{NonZeroU32, NonZeroU64},
};

use super::{AddressType, Cla, Result, Sink};
use crate::{Arc, node_ids::NodeIds};

/// A CLA's set-once declarations.
///
/// Every field is a preference rather than a demand: `None` leaves the
/// BPA's own value governing. The BPA reads the declarations once, before
/// the CLA exists, and answers with the [`Terms`] it settles on.
///
/// A CLA names the fields it cares about and defaults the rest:
///
/// ```
/// # use hardy_bpa::cla::{AddressType, ClaInit};
/// let init = ClaInit {
///     address_type: Some(AddressType::Tcp),
///     ..Default::default()
/// };
/// ```
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaInit {
    /// The address type this CLA handles.
    pub address_type: Option<AddressType>,

    /// The CLA's lane count: its honest parallelism, the number of
    /// transfers it can usefully carry in flight at once.
    ///
    /// Lanes are parallel transport channels (QUIC streams, DSCP classes,
    /// separate TCP connections) carrying in-flight transfers with no
    /// explicit priority among them. Scheduling and prioritisation live in
    /// the BPA's egress policy, which decides what is forwarded onto each
    /// lane; the CLA simply transmits what arrives on a lane, and one
    /// lane's in-flight transfer must not head-of-line block another's.
    ///
    /// `n` lanes are indexed `0..n`. Left `None`, the CLA is effectively
    /// unconstrained, as a datagram convergence layer is, and every
    /// forward arrives with lane `None`, each transfer travelling on a new
    /// lane from an infinite pool.
    pub lane_count: Option<NonZeroU32>,

    /// The CLA's own receive limit, in bytes.
    ///
    /// The BPA folds it with its own configured cap into
    /// [`Terms::max_bundle_size`]. It bounds reception on both sides;
    /// the send-side limit is the peer's, negotiated per session, and
    /// never leaves the CLA.
    pub max_bundle_size: Option<NonZeroU64>,
}

/// What the BPA settled against a CLA's [`ClaInit`] declarations.
///
/// Delivered in the [`Context`] and fixed for the life of the attachment:
/// a CLA whose circumstances change unregisters and registers again,
/// negotiating from scratch. A CLA's tests mint terms the way a CLA
/// declares its `ClaInit`, to build the CLA under the terms they exercise.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Terms {
    /// The lanes the CLA transmits on, indexed `0..n`; `None` is the
    /// infinite pool, where every transfer travels on a lane of its own.
    pub lane_count: Option<NonZeroU32>,

    /// The effective receive limit: the smaller of the BPA's configured
    /// cap and the CLA's own, or `None` where neither declared one.
    ///
    /// A CLA propagates a `Some` limit into its own transfer limits, such
    /// as an advertised transfer MRU, so an over-limit transfer is never
    /// offered: refusal is deterministic, and a peer that keeps offering
    /// the same bundle loops for ever. Ingress enforces the BPA's
    /// configured cap, not this folded value.
    pub max_bundle_size: Option<NonZeroU64>,
}

impl Terms {
    // Settles the declarations against the BPA's own receive limit, the one
    // value both sides declare. The smaller limit wins, and a side that
    // declared none defers to the other. Lanes are the CLA's own count,
    // so they pass through as asked.
    pub(crate) fn negotiate(init: ClaInit, max_bundle_size: Option<NonZeroU64>) -> Self {
        Self {
            lane_count: init.lane_count,
            max_bundle_size: match (max_bundle_size, init.max_bundle_size) {
                (Some(bpa), Some(cla)) => Some(bpa.min(cla)),
                (bpa, cla) => bpa.or(cla),
            },
        }
    }
}

/// Everything the BPA hands a CLA at construction.
#[non_exhaustive]
pub struct Context {
    /// The channel back to the BPA, for the CLA's whole active lifetime.
    pub sink: Arc<dyn Sink>,

    /// The BPA's own identities: a fact handed over, not a term agreed.
    pub node_ids: Arc<NodeIds>,

    /// What the BPA settled against the CLA's declarations.
    pub terms: Terms,
}

impl Context {
    /// Mints a context. The BPA does this; a CLA receives one.
    pub fn new(sink: Arc<dyn Sink>, node_ids: Arc<NodeIds>, terms: Terms) -> Self {
        Self {
            sink,
            node_ids,
            terms,
        }
    }
}

impl Debug for Context {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("node_ids", &self.node_ids)
            .field("terms", &self.terms)
            .finish_non_exhaustive()
    }
}

/// Builds a CLA against the terms the BPA settles on.
///
/// A CLA crate exposes its own factory, such as `Tcpclv4::factory(&config)`,
/// so what a CLA needs stays with the CLA that knows it. One with nothing
/// to declare is written with [`factory_fn`].
pub trait Factory: Send {
    /// The CLA's set-once declarations, read once, before construction.
    fn init(&self) -> ClaInit {
        ClaInit::default()
    }

    /// Builds the CLA against the terms the BPA settled.
    ///
    /// Wiring only: no I/O, no spawned tasks, and no use of `cx.sink`.
    /// Opening a listener belongs in [`Cla::on_register`], which the BPA
    /// calls as soon as this returns.
    ///
    /// `Err` means the settled terms are ones this CLA cannot work under:
    /// the CLA's half of the negotiation.
    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>>;
}

// An erased factory is a factory, so a `Box<dyn Factory>` chosen at run
// time declares like a concrete one.
impl<F: Factory + ?Sized> Factory for Box<F> {
    fn init(&self) -> ClaInit {
        (**self).init()
    }

    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>> {
        (*self).build(cx)
    }
}

/// A [`Factory`] from the CLA's declarations and a closure, for a CLA
/// whose construction needs nothing but its context.
///
/// ```ignore
/// cla::factory_fn(ClaInit::default(), |cx| Ok(Arc::new(MyCla::new(cx))))
/// ```
pub fn factory_fn<C, F>(init: ClaInit, build: F) -> impl Factory
where
    C: Cla + 'static,
    F: FnOnce(Context) -> Result<Arc<C>> + Send,
{
    FactoryFn { init, build }
}

struct FactoryFn<F> {
    init: ClaInit,
    build: F,
}

impl<C, F> Factory for FactoryFn<F>
where
    C: Cla + 'static,
    F: FnOnce(Context) -> Result<Arc<C>> + Send,
{
    fn init(&self) -> ClaInit {
        self.init
    }

    fn build(self: Box<Self>, cx: Context) -> Result<Arc<dyn Cla>> {
        (self.build)(cx).map(|cla| cla as Arc<dyn Cla>)
    }
}
