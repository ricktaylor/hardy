use core::{
    fmt::{self, Display, Formatter},
    ops::Range,
};

use hardy_bpv7::eid::{self, DtnNodeId, Eid, IpnNodeId, NodeId, Service};
use rand::{
    RngExt, SeedableRng,
    rngs::{SmallRng, SysRng},
};
#[cfg(feature = "serde")]
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, SeqAccess, Visitor},
};
use thiserror::Error;

/// The ways a set of node IDs fails to be a node's identity.
#[derive(Error, Debug)]
pub enum Error {
    /// A node ID is `LocalNode`, which names the node only from inside it.
    #[error("node IDs must not be LocalNode")]
    LocalNode,

    /// Two different ipn node IDs were given.
    #[error("multiple ipn scheme node IDs")]
    MultipleIpnNodeIds,

    /// Two different dtn node IDs were given.
    #[error("multiple dtn scheme node IDs")]
    MultipleDtnNodeIds,

    /// An ipn service was resolved with no ipn node ID configured.
    #[error("no ipn node ID configured")]
    NoIpnNodeId,

    /// A dtn service was resolved with no dtn node ID configured.
    #[error("no dtn node ID configured")]
    NoDtnNodeId,

    /// A node ID did not parse as an EID.
    #[error(transparent)]
    InvalidEid(#[from] eid::Error),
}

// RFC 9758 Section 9.1: the Experimental Use allocator identifiers.
const EXPERIMENTAL_USE_ALLOCATORS: Range<u32> = 0x40000000..0x80000000;

/// Returns `true` if `service_id` denotes a node's administrative endpoint:
/// ipn service 0 (RFC 9758 Section 5.7) or the zero-length dtn demux
/// (RFC 9171 Section 4.2.5.1.1).
pub(crate) fn service_is_admin_endpoint(service_id: &Service) -> bool {
    matches!(service_id, Service::Ipn(0))
        || matches!(service_id, Service::Dtn(name) if name.is_empty())
}

/// The node's administrative endpoints, at most one per scheme: `ipn`
/// (RFC 9758 Section 5.7), `dtn` (RFC 9171 Section 4.2.5.1.1), or both,
/// and at least one.
///
/// They are the node's configured identity (RFC 9171 Section 3.2); every
/// other EID identifying the node is derived from them. [`Default`]
/// generates a random ipn node ID in the Experimental Use allocator range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIds {
    pub(crate) ipn: Option<IpnNodeId>,
    pub(crate) dtn: Option<DtnNodeId>,
}

impl NodeIds {
    pub(crate) fn get_admin_endpoint(&self, destination: &Eid) -> Eid {
        match (destination, &self.ipn, &self.dtn) {
            (Eid::LegacyIpn { .. }, Some(node_id), _) => Eid::LegacyIpn {
                fqnn: *node_id,
                service_number: 0,
            },
            (Eid::Dtn { .. }, _, Some(node_id)) | (_, None, Some(node_id)) => {
                node_id.clone().into()
            }
            (_, Some(node_id), _) => (*node_id).into(),
            (_, None, None) => unreachable!("NodeIds require at least one scheme at construction"),
        }
    }

    /// Returns `true` if `eid` identifies this node, ignoring its service
    /// component. A `LocalNode` EID is local even with no ipn node ID
    /// configured.
    pub(crate) fn is_local(&self, eid: &Eid) -> bool {
        matches!(eid, Eid::LocalNode(_)) || self.local_service_eid(eid).is_some()
    }

    /// Returns the canonical registration EID of the service `eid`
    /// addresses on this node, the key service registration polls with:
    /// `LegacyIpn` and `LocalNode` normalise to `Ipn`. `None` for an EID
    /// that is not local.
    pub(crate) fn local_service_eid(&self, eid: &Eid) -> Option<Eid> {
        match eid {
            Eid::LocalNode(_) => self.expand_local_node(eid),
            Eid::Ipn {
                fqnn,
                service_number,
            }
            | Eid::LegacyIpn {
                fqnn,
                service_number,
            } => (self.ipn == Some(*fqnn)).then_some(Eid::Ipn {
                fqnn: *fqnn,
                service_number: *service_number,
            }),
            Eid::Dtn {
                node_name,
                service_name,
            } => (self.dtn.as_ref() == Some(node_name)).then(|| Eid::Dtn {
                node_name: node_name.clone(),
                service_name: service_name.clone(),
            }),
            _ => None,
        }
    }

    /// Returns the `Ipn` form of a `LocalNode` EID under this node's ipn
    /// node ID; `None` for any other EID, or with no ipn node ID.
    pub(crate) fn expand_local_node(&self, eid: &Eid) -> Option<Eid> {
        match eid {
            Eid::LocalNode(service_number) => Some(Eid::Ipn {
                fqnn: self.ipn?,
                service_number: *service_number,
            }),
            _ => None,
        }
    }

    /// Returns the EID of `service_id` on this node.
    pub(crate) fn resolve_eid(&self, service_id: &Service) -> Result<Eid, Error> {
        match service_id {
            Service::Ipn(n) => Ok(Eid::Ipn {
                fqnn: self.ipn.ok_or(Error::NoIpnNodeId)?,
                service_number: *n,
            }),
            Service::Dtn(name) => Ok(Eid::Dtn {
                node_name: self.dtn.clone().ok_or(Error::NoDtnNodeId)?,
                service_name: name.clone(),
            }),
        }
    }
}

impl Default for NodeIds {
    fn default() -> Self {
        // A node ID is a public identifier, so a non-cryptographic PRNG
        // suffices.
        let mut rng = SmallRng::try_from_rng(&mut SysRng)
            .expect("OS RNG must be available to seed the node-id PRNG");
        Self {
            ipn: Some(IpnNodeId {
                allocator_id: rng.random_range(EXPERIMENTAL_USE_ALLOCATORS),
                node_number: rng.random_range(1..=u32::MAX),
            }),
            dtn: None,
        }
    }
}

impl From<&NodeIds> for Vec<NodeId> {
    fn from(value: &NodeIds) -> Self {
        let mut node_ids = Vec::with_capacity(2);
        if let Some(node_id) = &value.ipn {
            node_ids.push(NodeId::Ipn(*node_id));
        }
        if let Some(node_id) = &value.dtn {
            node_ids.push(NodeId::Dtn(node_id.clone()));
        }
        node_ids
    }
}

impl TryFrom<&[NodeId]> for NodeIds {
    type Error = Error;

    fn try_from(node_ids: &[NodeId]) -> Result<Self, Self::Error> {
        let mut ipn = None;
        let mut dtn = None;
        for node_id in node_ids {
            match node_id {
                NodeId::Ipn(node_id) => {
                    if let Some(existing) = &ipn
                        && node_id != existing
                    {
                        return Err(Error::MultipleIpnNodeIds);
                    }
                    ipn = Some(*node_id);
                }
                NodeId::Dtn(node_id) => {
                    if let Some(existing) = &dtn
                        && existing != node_id
                    {
                        return Err(Error::MultipleDtnNodeIds);
                    }
                    dtn = Some(node_id.clone());
                }
                NodeId::LocalNode => {
                    return Err(Error::LocalNode);
                }
            }
        }
        Ok(Self { ipn, dtn })
    }
}

#[cfg(feature = "serde")]
impl Serialize for NodeIds {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match (&self.ipn, &self.dtn) {
            (None, None) => unreachable!("NodeIds requires at least one scheme at construction"),
            (None, Some(node_id)) => serializer.serialize_str(node_id.to_string().as_str()),
            (Some(node_id), None) => serializer.serialize_str(node_id.to_string().as_str()),
            (Some(ipn_node_id), Some(dtn_node_id)) => {
                serializer.collect_seq([ipn_node_id.to_string(), dtn_node_id.to_string()])
            }
        }
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for NodeIds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AdminEndpointsVisitor;

        impl<'de> Visitor<'de> for AdminEndpointsVisitor {
            type Value = NodeIds;

            fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
                formatter.write_str("a single NodeId or a sequence of NodeIds")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                [value.parse().map_err(E::custom)?]
                    .as_slice()
                    .try_into()
                    .map_err(de::Error::custom)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut endpoints = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(eid) = seq.next_element::<String>()? {
                    endpoints.push(eid.parse().map_err(de::Error::custom)?);
                }
                endpoints.as_slice().try_into().map_err(de::Error::custom)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(NodeIds::default())
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(NodeIds::default())
            }
        }

        deserializer.deserialize_any(AdminEndpointsVisitor)
    }
}

impl Display for NodeIds {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match (&self.ipn, &self.dtn) {
            (None, None) => write!(f, "[]"),
            (None, Some(node_id)) => write!(f, "[ {node_id} ]"),
            (Some(node_id), None) => write!(f, "[ {node_id} ]"),
            (Some(ipn_node_id), Some(dtn_node_id)) => write!(f, "[ {ipn_node_id}, {dtn_node_id} ]"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipn(allocator: u32, node: u32) -> NodeId {
        NodeId::Ipn(IpnNodeId {
            allocator_id: allocator,
            node_number: node,
        })
    }

    fn dtn(name: &str) -> NodeId {
        NodeId::Dtn(DtnNodeId {
            node_name: name.into(),
        })
    }

    #[test]
    fn two_node_ids_of_one_scheme_are_rejected() {
        assert!(matches!(
            NodeIds::try_from([ipn(0, 1), ipn(0, 2)].as_slice()),
            Err(Error::MultipleIpnNodeIds)
        ));
        assert!(matches!(
            NodeIds::try_from([dtn("node-a"), dtn("node-b")].as_slice()),
            Err(Error::MultipleDtnNodeIds)
        ));

        let node_ids = NodeIds::try_from([ipn(0, 1), ipn(0, 1)].as_slice()).unwrap();
        assert_eq!(
            node_ids,
            NodeIds {
                ipn: Some(IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                }),
                dtn: None,
            }
        );
    }

    #[test]
    fn local_node_is_rejected() {
        assert!(matches!(
            NodeIds::try_from([NodeId::LocalNode].as_slice()),
            Err(Error::LocalNode)
        ));
        assert!(matches!(
            NodeIds::try_from([ipn(0, 1), NodeId::LocalNode].as_slice()),
            Err(Error::LocalNode)
        ));
    }

    #[test]
    fn local_node_expands_to_the_ipn_node_id() {
        let node_ids = NodeIds {
            ipn: Some(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            }),
            dtn: None,
        };
        let concrete = Eid::Ipn {
            fqnn: IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            },
            service_number: 42,
        };

        assert_eq!(
            node_ids.expand_local_node(&Eid::LocalNode(42)),
            Some(concrete.clone())
        );
        assert_eq!(node_ids.expand_local_node(&concrete), None);
    }

    #[test]
    fn local_node_does_not_expand_without_an_ipn_node_id() {
        let node_ids = NodeIds {
            ipn: None,
            dtn: Some(DtnNodeId {
                node_name: "mynode".into(),
            }),
        };

        assert_eq!(node_ids.expand_local_node(&Eid::LocalNode(42)), None);
    }

    #[test]
    fn the_admin_endpoint_follows_the_destination_scheme() {
        let node_ids = NodeIds {
            ipn: Some(IpnNodeId {
                allocator_id: 0,
                node_number: 1,
            }),
            dtn: Some(DtnNodeId {
                node_name: "mynode".into(),
            }),
        };

        assert_eq!(
            node_ids.get_admin_endpoint(&"ipn:0.5.42".parse().unwrap()),
            Eid::Ipn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                },
                service_number: 0,
            }
        );
        assert_eq!(
            node_ids.get_admin_endpoint(&Eid::LegacyIpn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number: 5,
                },
                service_number: 42,
            }),
            Eid::LegacyIpn {
                fqnn: IpnNodeId {
                    allocator_id: 0,
                    node_number: 1,
                },
                service_number: 0,
            }
        );
        assert_eq!(
            node_ids.get_admin_endpoint(&"dtn://mynode/svc".parse().unwrap()),
            "dtn://mynode/".parse().unwrap()
        );
    }

    #[test]
    fn a_dtn_only_node_answers_every_destination_with_its_dtn_endpoint() {
        let node_ids = NodeIds {
            ipn: None,
            dtn: Some(DtnNodeId {
                node_name: "solo".into(),
            }),
        };

        assert_eq!(
            node_ids.get_admin_endpoint(&"ipn:0.5.42".parse().unwrap()),
            "dtn://solo/".parse().unwrap()
        );
    }
}
