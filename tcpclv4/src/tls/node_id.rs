//! Node ID authentication (RFC 9174 Section 4.4.4.3): the NODE-ID claims
//! in a peer's end-entity certificate, judged against the node ID in its
//! SESS_INIT.

use core::fmt::{self, Display, Formatter};

use hardy_bpv7::eid::NodeId;
use rustls::pki_types::CertificateDer;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use x509_cert::{
    Certificate,
    der::{
        Decode as _,
        asn1::{Ia5StringRef, ObjectIdentifier},
    },
    ext::pkix::{SubjectAltName, name::GeneralName},
};

/// The id-on-bundleEID otherName type-id (RFC 9174 Section 4.4.2.1).
pub const ID_ON_BUNDLE_EID: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.8.11");

/// The policy for authenticating a peer's SESS_INIT node ID against the
/// NODE-ID in its certificate (RFC 9174 Section 4.4.4.3).
///
/// With the `serde` feature it (de)serializes as `off`, `optional`, or
/// `required`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum NodeIdAuth {
    /// Never check the peer's node ID.
    #[default]
    Off,
    /// End a session whose peer's certificate holds NODE-IDs of which none
    /// matches its SESS_INIT node ID, and admit a peer with no NODE-ID to
    /// check.
    Optional,
    /// End every session whose peer's node ID is not authenticated: the
    /// RFC 9174 Section 4.4.5 recommended policy.
    Required,
}

impl NodeIdAuth {
    /// Returns `true` if a session with this outcome may proceed under the
    /// policy.
    pub(crate) fn admits(self, outcome: Authentication) -> bool {
        matches!(
            (self, outcome),
            (Self::Off, _)
                | (_, Authentication::Success)
                | (Self::Optional, Authentication::Absent)
        )
    }
}

/// The outcome of node ID authentication, as RFC 9174 Section 4.4.4 names
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authentication {
    /// There is no certificate, no NODE-ID in it, or no node ID in the
    /// SESS_INIT.
    Absent,
    /// A NODE-ID matches the SESS_INIT node ID.
    Success,
    /// The certificate holds NODE-IDs, and none matches the SESS_INIT node
    /// ID.
    Failure,
}

impl Display for Authentication {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Absent => "absent",
            Self::Success => "success",
            Self::Failure => "failure",
        })
    }
}

/// Authenticates `node_id` against the NODE-IDs in the end-entity
/// certificate `cert`.
///
/// A NODE-ID that is not an IA5String or does not parse as a node ID, and a
/// certificate or subjectAltName that does not decode, count as present and
/// unmatched: a peer cannot turn a [`Failure`](Authentication::Failure) into
/// an [`Absent`](Authentication::Absent) by mis-encoding its claim.
pub fn authenticate(cert: Option<&CertificateDer<'_>>, node_id: Option<&NodeId>) -> Authentication {
    let (Some(cert), Some(node_id)) = (cert, node_id) else {
        return Authentication::Absent;
    };
    let Ok(cert) = Certificate::from_der(cert) else {
        return Authentication::Failure;
    };
    let san = match cert.tbs_certificate().get_extension::<SubjectAltName>() {
        Ok(Some((_, san))) => san,
        Ok(None) => return Authentication::Absent,
        Err(_) => return Authentication::Failure,
    };

    let mut claims = san
        .0
        .iter()
        .filter_map(|name| match name {
            GeneralName::OtherName(other) if other.type_id == ID_ON_BUNDLE_EID => {
                Some(&other.value)
            }
            _ => None,
        })
        .peekable();
    if claims.peek().is_none() {
        return Authentication::Absent;
    }
    if claims.any(|value| {
        value
            .decode_as::<Ia5StringRef<'_>>()
            .ok()
            .and_then(|uri| uri.as_str().parse::<NodeId>().ok())
            .is_some_and(|claim| claim == *node_id)
    }) {
        Authentication::Success
    } else {
        Authentication::Failure
    }
}

// `subject_alt_name` is shared with the PKI fixture (T17).
#[cfg(test)]
pub mod tests {
    use rcgen::{CertificateParams, CustomExtension, KeyPair};
    use x509_cert::{
        der::{Any, Encode as _, Tag, asn1::Ia5String},
        ext::pkix::name::OtherName,
    };

    use super::*;

    // The subjectAltName extension OID, 2.5.29.17.
    const SUBJECT_ALT_NAME: [u64; 4] = [2, 5, 29, 17];

    // A subjectAltName holding `dns_name`, when given, and one otherName of
    // type id-on-bundleEID per claim, each a value of the given tag. rcgen
    // writes otherName values only as UTF8String, so the extension is
    // encoded whole.
    pub fn subject_alt_name(dns_name: Option<&str>, claims: &[(Tag, &str)]) -> CustomExtension {
        let names = dns_name
            .map(|name| GeneralName::DnsName(Ia5String::new(name).unwrap()))
            .into_iter()
            .chain(claims.iter().map(|(tag, uri)| {
                GeneralName::OtherName(OtherName {
                    type_id: ID_ON_BUNDLE_EID,
                    value: Any::new(*tag, uri.as_bytes()).unwrap(),
                })
            }))
            .collect();
        CustomExtension::from_oid_content(
            &SUBJECT_ALT_NAME,
            SubjectAltName(names).to_der().unwrap(),
        )
    }

    fn certificate(san: Option<CustomExtension>) -> CertificateDer<'static> {
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.custom_extensions.extend(san);
        params
            .self_signed(&KeyPair::generate().unwrap())
            .unwrap()
            .der()
            .clone()
    }

    // A self-signed certificate holding one NODE-ID per claim; shared with
    // the connection tests (T17).
    pub fn claiming(claims: &[(Tag, &str)]) -> CertificateDer<'static> {
        certificate(Some(subject_alt_name(Some("localhost"), claims)))
    }

    fn node(s: &str) -> NodeId {
        s.parse().unwrap()
    }

    // RFC 9174 Section 4.4.4.3.
    #[test]
    fn a_matching_node_id_is_a_success() {
        let cert = claiming(&[(Tag::Ia5String, "ipn:977000.100.0")]);
        assert_eq!(
            authenticate(Some(&cert), Some(&node("ipn:977000.100.0"))),
            Authentication::Success
        );
        let cert = claiming(&[(Tag::Ia5String, "dtn://node-b/")]);
        assert_eq!(
            authenticate(Some(&cert), Some(&node("dtn://node-b/"))),
            Authentication::Success
        );
    }

    #[test]
    fn a_node_id_naming_another_node_is_a_failure() {
        let cert = claiming(&[(Tag::Ia5String, "ipn:2.0")]);
        assert_eq!(
            authenticate(Some(&cert), Some(&node("ipn:1.0"))),
            Authentication::Failure
        );
    }

    #[test]
    fn any_matching_node_id_is_a_success() {
        let cert = claiming(&[
            (Tag::Ia5String, "ipn:2.0"),
            (Tag::Utf8String, "ipn:1.0"),
            (Tag::Ia5String, "ipn:1.0"),
        ]);
        assert_eq!(
            authenticate(Some(&cert), Some(&node("ipn:1.0"))),
            Authentication::Success
        );
    }

    // RFC 9174 Section 4.4.2.1: a NODE-ID is an IA5String holding a URI.
    #[test]
    fn a_malformed_node_id_is_a_failure() {
        for claim in [
            (Tag::Utf8String, "ipn:1.0"),
            (Tag::Ia5String, "not a node id"),
        ] {
            let cert = claiming(&[claim]);
            assert_eq!(
                authenticate(Some(&cert), Some(&node("ipn:1.0"))),
                Authentication::Failure,
                "{claim:?}"
            );
        }
    }

    #[test]
    fn no_node_id_to_check_is_absent() {
        let node_id = node("ipn:1.0");
        let claim_cert = claiming(&[(Tag::Ia5String, "ipn:1.0")]);
        let dns_cert = claiming(&[]);
        let bare_cert = certificate(None);
        for (case, cert, node_id) in [
            ("no certificate", None, Some(&node_id)),
            ("no SESS_INIT node ID", Some(&claim_cert), None),
            ("no NODE-ID", Some(&dns_cert), Some(&node_id)),
            ("no subjectAltName", Some(&bare_cert), Some(&node_id)),
        ] {
            assert_eq!(
                authenticate(cert, node_id),
                Authentication::Absent,
                "{case}"
            );
        }
    }

    #[test]
    fn a_certificate_that_does_not_decode_is_a_failure() {
        let cert = CertificateDer::from(vec![0x30, 0x03, 0x02, 0x01, 0x00]);
        assert_eq!(
            authenticate(Some(&cert), Some(&node("ipn:1.0"))),
            Authentication::Failure
        );
    }

    // RFC 9174 Section 4.4.5 for `Required`.
    // The outcome as logs and the `outcome` metric label record it.
    #[test]
    fn each_outcome_displays_its_name() {
        assert_eq!(Authentication::Absent.to_string(), "absent");
        assert_eq!(Authentication::Success.to_string(), "success");
        assert_eq!(Authentication::Failure.to_string(), "failure");
    }

    #[test]
    fn each_policy_admits_its_outcomes() {
        for (policy, absent, success, failure) in [
            (NodeIdAuth::Off, true, true, true),
            (NodeIdAuth::Optional, true, true, false),
            (NodeIdAuth::Required, false, true, false),
        ] {
            assert_eq!(
                [
                    policy.admits(Authentication::Absent),
                    policy.admits(Authentication::Success),
                    policy.admits(Authentication::Failure),
                ],
                [absent, success, failure],
                "{policy:?}"
            );
        }
    }
}
