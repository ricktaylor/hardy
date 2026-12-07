use hardy_bpv7::{Error, hop_info::HopInfo};
use hardy_cbor::decode::FromCbor;
use hex_literal::hex;

// RFC 9171 §4.4.3: "The hop limit MUST be in the range 1 through 255."
#[test]
fn rejects_hop_limit_zero_body() {
    let body = hex!("820000");
    assert!(matches!(
        HopInfo::from_cbor(&body),
        Err(Error::InvalidHopLimit(0))
    ));
}

#[test]
fn rejects_hop_limit_256() {
    let body = hex!("82 19 0100 00");
    assert!(matches!(
        HopInfo::from_cbor(&body),
        Err(Error::InvalidHopLimit(256))
    ));
}

#[test]
fn accepts_hop_limit_1() {
    let body = hex!("820100");
    let (v, _, _) = HopInfo::from_cbor(&body).unwrap();
    assert_eq!(v.limit.get(), 1);
    assert_eq!(v.count, 0);
}

#[test]
fn accepts_hop_limit_255() {
    let body = hex!("82 18 ff 00");
    let (v, _, _) = HopInfo::from_cbor(&body).unwrap();
    assert_eq!(v.limit.get(), 255);
    assert_eq!(v.count, 0);
}
