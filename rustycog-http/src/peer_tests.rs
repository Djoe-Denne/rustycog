use super::{admit_with_clock, CertificateWindow, PeerWorkloadIdentity, VerifiedPeer, GATEWAY_SAN};
use axum::http::{Request, StatusCode};
use rcgen::{CertificateParams, KeyPair, SanType};
use std::sync::Arc;
use std::time::Duration;
use x509_parser::time::ASN1Time;

const ISSUED: i64 = 1_800_000_000;

fn admit_at(req: &Request<()>, now: i64) -> Result<Option<&VerifiedPeer>, StatusCode> {
    admit_with_clock(req, || now)
}

fn leaf(names: &[&str], ttl: u64) -> Vec<u8> {
    let names = names.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    test_der(CertificateParams::new(names).unwrap(), ttl)
}

fn test_der(mut params: CertificateParams, ttl: u64) -> Vec<u8> {
    params.not_before = ASN1Time::from_timestamp(ISSUED).unwrap().to_datetime();
    params.not_after = params.not_before + Duration::from_secs(ttl);
    let cert = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
    cert.der().to_vec()
}

#[test]
fn pooled_requests_recheck_leaf_validity_without_reparsing_or_copying_identity() {
    let der = leaf(&[GATEWAY_SAN], 3600);
    let peer = Arc::new(VerifiedPeer::from_verified_leaf(&der, true).unwrap());
    let mut first = Request::new(());
    let mut next = Request::new(());
    peer.insert(first.extensions_mut());
    peer.insert(next.extensions_mut());
    let first_id = first
        .extensions()
        .get::<Arc<PeerWorkloadIdentity>>()
        .unwrap();
    let next_id = next
        .extensions()
        .get::<Arc<PeerWorkloadIdentity>>()
        .unwrap();
    assert!(Arc::ptr_eq(first_id, next_id));
    assert_eq!(next_id.dns_sans(), &[GATEWAY_SAN]);
    assert_eq!(next_id.expires_at_unix_seconds(), ISSUED + 3600);

    next.headers_mut()
        .insert("x-principal-extra", "test".parse().unwrap());
    assert_eq!(
        admit_at(&next, ISSUED - 1).unwrap_err(),
        StatusCode::FORBIDDEN
    );
    assert!(admit_at(&first, ISSUED).is_ok());
    assert!(admit_at(&next, ISSUED + 3599).is_ok());
    for request in [&first, &next] {
        assert_eq!(
            admit_at(request, ISSUED + 3600).unwrap_err(),
            StatusCode::FORBIDDEN
        );
    }
}

#[test]
fn strict_pool_stops_admitting_at_local_expiry_and_requires_a_workload_leaf() {
    let local = CertificateWindow {
        not_before: ISSUED,
        not_after: ISSUED + 60,
    };
    for (ttl, eligible) in [(3600, true), (3601, false)] {
        let mut peer = VerifiedPeer::from_verified_leaf(&leaf(&["hive"], ttl), true).unwrap();
        peer.bind_workload_listener(local);
        let mut request = Request::new(());
        Arc::new(peer).insert(request.extensions_mut());
        assert_eq!(admit_at(&request, ISSUED + 59).is_ok(), eligible);
        assert_eq!(
            admit_at(&request, ISSUED + 60).unwrap_err(),
            StatusCode::FORBIDDEN
        );
    }
}

#[test]
fn public_metadata_alone_is_not_an_authority_and_a_peer_cannot_be_substituted() {
    let bound =
        |name| Arc::new(VerifiedPeer::from_verified_leaf(&leaf(&[name], 600), true).unwrap());
    let gateway = bound(GATEWAY_SAN);
    let other = bound("hive");
    let mut request = Request::new(());
    request
        .headers_mut()
        .insert("x-principal-sub", "test".parse().unwrap());
    let identity = gateway.identity.as_ref().unwrap();
    request.extensions_mut().insert(identity.clone());
    assert_eq!(
        admit_at(&request, ISSUED).unwrap_err(),
        StatusCode::FORBIDDEN
    );
    other.insert(request.extensions_mut());
    request.extensions_mut().insert(identity.clone());
    assert_eq!(
        admit_at(&request, ISSUED).unwrap_err(),
        StatusCode::FORBIDDEN
    );
    gateway.insert(request.extensions_mut());
    request
        .extensions_mut()
        .insert(other.identity.as_ref().unwrap().clone());
    assert_eq!(
        admit_at(&request, ISSUED).unwrap_err(),
        StatusCode::FORBIDDEN
    );
}

#[test]
fn invalid_or_ineligible_leaves_do_not_produce_workload_authority() {
    let leaf_der = leaf(&["hive"], 3600);
    let mut trailing = leaf_der.clone();
    trailing.push(0);
    assert!(VerifiedPeer::from_verified_leaf(&trailing, true).is_none());
    assert!(VerifiedPeer::from_verified_leaf(&[1, 2, 3], true).is_none());
    let mut uri = CertificateParams::new(Vec::new()).unwrap();
    uri.subject_alt_names
        .push(SanType::URI("https://hive".try_into().unwrap()));
    for (der, tls13) in [
        (leaf_der, false),
        (test_der(uri, 300), true),
        (leaf(&[], 300), true),
        (leaf(&["*.test"], 300), true),
        (leaf(&["hive"], 3601), true),
        (leaf(&["hive"], 0), true),
    ] {
        let peer = VerifiedPeer::from_verified_leaf(&der, tls13).unwrap();
        assert!(peer.identity.is_none());
    }
}
