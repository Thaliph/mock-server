//! MTL-20: the two sides of a mesh connection, against a table of certificates.

use std::io::{Read, Write};
use std::sync::Arc;

use mimic_core::mesh::tls::Reason;
use mimic_mesh_tls::{ALPN, Credentials, MeshKey, failure_reason, leaf_identity};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::ServerName;
use rustls::server::Acceptor;
use rustls::sign::CertifiedKey;
use rustls::{
    ClientConfig, ClientConnection, CommonState, Error, HandshakeKind, PeerIncompatible,
    ServerConfig, ServerConnection,
};

use crate::peer::{self, TLS12, TLS13};
use crate::pki::{
    Authority, CART, LOAD, NOW, PAY, application, at, ca, certified, clock, dns, leaf, raw_san,
    san_value, uri,
};

const FROM_CALLER: &[u8] = b"bytes of the caller";
const FROM_RECEIVER: &[u8] = b"bytes of the receiver";

/// What one side saw of a connection.
struct Side {
    error: Option<Error>,
    /// The bytes of the stream that this side got from the other one.
    got: Vec<u8>,
    kind: Option<HandshakeKind>,
    alpn: Option<Vec<u8>>,
}

impl Side {
    fn new(error: Option<Error>, state: &CommonState, got: Vec<u8>) -> Side {
        Side {
            error,
            got,
            kind: state.handshake_kind(),
            alpn: state.alpn_protocol().map(<[u8]>::to_vec),
        }
    }

    fn reason(&self) -> Option<Reason> {
        self.error.as_ref().map(failure_reason)
    }
}

/// The records of one flight, as the other side reads them.
fn flight(wants: bool, write: impl FnOnce(&mut Vec<u8>)) -> Option<Vec<u8>> {
    wants.then(|| {
        let mut bytes = Vec::new();
        write(&mut bytes);
        bytes
    })
}

fn read(mut from: impl Read) -> Vec<u8> {
    let mut got = Vec::new();
    let mut chunk = [0; 256];
    while let Ok(n @ 1..) = from.read(&mut chunk) {
        got.extend_from_slice(&chunk[..n]);
    }
    got
}

/// One connection in memory. Each side gives its bytes to `rustls` before the handshake, so they
/// leave at the first moment that its configuration permits.
fn connect(caller: &Arc<ClientConfig>, receiver: &Arc<ServerConfig>) -> (Side, Side) {
    let name = ServerName::try_from("name.example").unwrap();
    let mut client = ClientConnection::new(caller.clone(), name).unwrap();
    let mut server = ServerConnection::new(receiver.clone()).unwrap();
    client.writer().write_all(FROM_CALLER).unwrap();
    server.writer().write_all(FROM_RECEIVER).unwrap();
    let (mut client_error, mut server_error) = (None, None);
    let (mut client_got, mut server_got) = (Vec::new(), Vec::new());
    loop {
        let up = flight(client.wants_write(), |bytes| {
            client.write_tls(bytes).unwrap();
        });
        let down = flight(server.wants_write(), |bytes| {
            server.write_tls(bytes).unwrap();
        });
        if up.is_none() && down.is_none() {
            break;
        }
        // A side that refused the other one reads nothing more.
        if server_error.is_none() {
            let mut rest = up.as_deref().unwrap_or_default();
            while !rest.is_empty() && server_error.is_none() {
                server.read_tls(&mut rest).unwrap();
                server_error = server.process_new_packets().err();
                server_got.extend(read(server.reader()));
            }
        }
        if client_error.is_none() {
            let mut rest = down.as_deref().unwrap_or_default();
            while !rest.is_empty() && client_error.is_none() {
                client.read_tls(&mut rest).unwrap();
                client_error = client.process_new_packets().err();
                client_got.extend(read(client.reader()));
            }
        }
    }
    (
        Side::new(client_error, &client, client_got),
        Side::new(server_error, &server, server_got),
    )
}

fn receiver(own: &Credentials) -> Arc<ServerConfig> {
    Arc::new(own.receiver(clock()).unwrap())
}

fn caller(own: &Credentials, expected: &[&str]) -> Arc<ClientConfig> {
    let expected = expected.iter().map(|id| application(id)).collect();
    Arc::new(own.caller(expected, clock()).unwrap())
}

/// The receiver of `own` refuses the caller `peer` with `reason`, and no byte of the stream
/// passes.
fn receiver_refuses(own: &Credentials, peer: ClientConfig, reason: Reason, case: &str) {
    let (client, server) = connect(&Arc::new(peer), &receiver(own));
    assert_eq!(server.reason(), Some(reason), "{case}: {:?}", server.error);
    assert!(server.got.is_empty(), "{case}: the app got bytes");
    assert!(client.got.is_empty(), "{case}: the peer got bytes");
}

/// The caller of `own`, which expects the application of PAY, refuses the receiver `peer`.
fn caller_refuses(own: &Credentials, peer: ServerConfig, reason: Reason, case: &str) {
    let (client, server) = connect(&caller(own, &[PAY]), &Arc::new(peer));
    assert_eq!(client.reason(), Some(reason), "{case}: {:?}", client.error);
    assert!(client.got.is_empty(), "{case}: the app got bytes");
    assert!(server.got.is_empty(), "{case}: the peer got bytes");
}

fn with(id: &str, change: impl FnOnce(&mut CertificateParams)) -> CertificateParams {
    let mut params = leaf(id);
    change(&mut params);
    params
}

fn sans(names: Vec<rcgen::SanType>) -> impl Fn(&str) -> CertificateParams {
    move |id| with(id, |p| p.subject_alt_names = names.clone())
}

/// One fault, for each side: the certificate of `id` with this fault is refused with the reason.
fn both_refuse(case: &str, reason: Reason, faulty: impl Fn(&Authority, &str) -> CertifiedKey) {
    let authority = Authority::new();
    let own = authority.credentials(CART);
    receiver_refuses(
        &own,
        peer::caller(Some(faulty(&authority, PAY)), TLS13),
        reason,
        case,
    );
    caller_refuses(
        &own,
        peer::receiver(faulty(&authority, PAY), TLS13),
        reason,
        case,
    );
}

#[test]
fn mtl_20_two_processes_of_the_mesh_connect() {
    let authority = Authority::new();
    let (cart, pay) = (authority.credentials(CART), authority.credentials(PAY));
    let (client, server) = connect(&caller(&cart, &[PAY]), &receiver(&pay));
    for side in [&client, &server] {
        assert_eq!(side.error, None);
        assert_eq!(side.alpn.as_deref(), Some(b"mimic-mesh/1".as_slice()));
    }
    assert_eq!(client.got, FROM_RECEIVER);
    assert_eq!(server.got, FROM_CALLER);
}

#[test]
fn mtl_20_a_receiver_accepts_a_load_generator() {
    let authority = Authority::new();
    let (load, pay) = (authority.credentials(LOAD), authority.credentials(PAY));
    let (client, server) = connect(&caller(&load, &[PAY]), &receiver(&pay));
    assert_eq!((client.error, server.error), (None, None));
    assert_eq!(server.got, FROM_CALLER);
}

#[test]
fn mtl_20_the_peers_of_the_table_are_accepted_without_a_fault() {
    // The control of each refusal below: the same peers, with a valid certificate. Each side needs
    // its own usage only.
    let authority = Authority::new();
    let own = authority.credentials(CART);
    let only = |usage| with(PAY, |p| p.extended_key_usages = vec![usage]);
    for params in [leaf(PAY), only(ExtendedKeyUsagePurpose::ClientAuth)] {
        let peer = Arc::new(peer::caller(Some(authority.certify(&params)), TLS13));
        let (_, server) = connect(&peer, &receiver(&own));
        assert_eq!(server.error, None);
        assert_eq!(server.got, FROM_CALLER);
    }
    for params in [leaf(PAY), only(ExtendedKeyUsagePurpose::ServerAuth)] {
        let peer = Arc::new(peer::receiver(authority.certify(&params), TLS13));
        let (client, _) = connect(&caller(&own, &[PAY]), &peer);
        assert_eq!(client.error, None);
        assert_eq!(client.got, FROM_RECEIVER);
    }
}

#[test]
fn mtl_20_another_root_is_untrusted() {
    // The other root has the same name.
    both_refuse("another root", Reason::Untrusted, |_, id| {
        Authority::new().certify(&leaf(id))
    });
}

#[test]
fn mtl_20_a_ca_as_the_leaf_is_untrusted() {
    both_refuse("a CA", Reason::Untrusted, |authority, id| {
        authority.certify(&with(id, |p| p.is_ca = ca().is_ca))
    });
}

#[test]
fn mtl_20_a_leaf_below_another_leaf_or_ca_is_untrusted() {
    // The path length of a root is 0: only a root signs a leaf. The peer sends the whole chain.
    for is_ca in [ca().is_ca, IsCa::ExplicitNoCa] {
        both_refuse("a chain", Reason::Untrusted, |authority, id| {
            let mut middle = ca();
            middle.is_ca = is_ca;
            let middle_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            let middle_cert = middle.signed_by(&middle_key, &authority.issuer).unwrap();
            let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            let cert = leaf(id)
                .signed_by(&key, &Issuer::new(middle, middle_key))
                .unwrap();
            certified(vec![cert.der().clone(), middle_cert.der().clone()], &key)
        });
    }
}

#[test]
fn mtl_20_a_leaf_without_the_usage_of_its_side_is_untrusted() {
    let authority = Authority::new();
    let own = authority.credentials(CART);
    // Without the extension, `webpki` accepts each usage.
    let without = |usages: &[ExtendedKeyUsagePurpose]| {
        authority.certify(&with(PAY, |p| p.extended_key_usages = usages.to_vec()))
    };
    for usages in [
        [].as_slice(),
        &[ExtendedKeyUsagePurpose::ServerAuth],
        &[ExtendedKeyUsagePurpose::Any],
    ] {
        let peer = peer::caller(Some(without(usages)), TLS13);
        receiver_refuses(&own, peer, Reason::Untrusted, &format!("{usages:?}"));
    }
    for usages in [
        [].as_slice(),
        &[ExtendedKeyUsagePurpose::ClientAuth],
        &[ExtendedKeyUsagePurpose::Any],
    ] {
        let peer = peer::receiver(without(usages), TLS13);
        caller_refuses(&own, peer, Reason::Untrusted, &format!("{usages:?}"));
    }
}

#[test]
fn mtl_20_a_caller_with_no_certificate_is_untrusted() {
    let own = Authority::new().credentials(CART);
    receiver_refuses(
        &own,
        peer::caller(None, TLS13),
        Reason::Untrusted,
        "no certificate",
    );
}

#[test]
fn mtl_20_a_peer_that_does_not_hold_the_key_of_its_certificate_is_untrusted() {
    // A certificate is public: each peer of the pod sees it.
    both_refuse(
        "a copied certificate",
        Reason::Untrusted,
        |authority, id| {
            let copied = authority.certify(&leaf(id));
            certified(
                copied.cert,
                &KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap(),
            )
        },
    );
}

#[test]
fn mtl_20_a_leaf_outside_its_validity_is_expired() {
    both_refuse("expired", Reason::Expired, |authority, id| {
        authority.certify(&with(id, |p| p.not_after = at(NOW - 1)))
    });
    both_refuse("not valid yet", Reason::Expired, |authority, id| {
        authority.certify(&with(id, |p| p.not_before = at(NOW + 1)))
    });
}

#[test]
fn mtl_20_a_san_that_is_not_one_spiffe_id_of_the_trust_domain_is_an_invalid_identity() {
    let id = uri(PAY);
    for (case, names) in [
        ("no SAN", vec![]),
        ("a DNS name only", vec![dns("pay.shop.svc")]),
        ("two URI entries", vec![id.clone(), uri(CART)]),
        ("the same URI twice", vec![id.clone(), id.clone()]),
        (
            "another trust domain",
            vec![uri("spiffe://other.example/ns/shop/app/pay")],
        ),
        (
            "a service account",
            vec![uri("spiffe://cluster.local/ns/shop/sa/pay")],
        ),
        (
            "a name with `_`",
            vec![uri("spiffe://cluster.local/ns/shop/app/my_pay")],
        ),
        ("another URI", vec![uri("https://pay.shop.svc/")]),
        // The entry of another type is after the URI, then before it.
        ("a DNS name too", vec![id.clone(), dns("pay.shop.svc")]),
        ("a DNS name first", vec![dns("pay.shop.svc"), id.clone()]),
        (
            "an address too",
            vec![id.clone(), rcgen::SanType::IpAddress([10, 0, 0, 1].into())],
        ),
        (
            "a mail name too",
            vec![
                id.clone(),
                rcgen::SanType::Rfc822Name("pay@shop.example".try_into().unwrap()),
            ],
        ),
    ] {
        let params = sans(names);
        both_refuse(case, Reason::InvalidIdentity, |authority, id| {
            authority.certify(&params(id))
        });
    }
}

#[test]
fn mtl_20_a_san_with_other_bytes_is_refused() {
    // `webpki` refuses the encoding first. The reader of the identity refuses it alone too.
    let mut cut = san_value(PAY);
    cut.pop();
    for value in [
        // A second SAN after the first one.
        [san_value(PAY), san_value(CART)].concat(),
        cut,
    ] {
        both_refuse("a raw SAN", Reason::Untrusted, |authority, id| {
            let peer = authority.certify(&raw_san(id, value.clone(), true));
            assert_eq!(leaf_identity(&peer.cert[0]), None);
            peer
        });
    }
    // The control: the same extension with no other byte.
    let authority = Authority::new();
    let peer = authority.certify(&raw_san(PAY, san_value(PAY), true));
    assert_eq!(leaf_identity(&peer.cert[0]).unwrap().to_string(), PAY);
    let (_, server) = connect(
        &Arc::new(peer::caller(Some(peer), TLS13)),
        &receiver(&authority.credentials(CART)),
    );
    assert_eq!(server.error, None);
}

#[test]
fn mtl_20_tls_1_2_and_another_alpn_are_a_protocol_failure() {
    let authority = Authority::new();
    let own = authority.credentials(CART);
    let valid = || authority.certify(&leaf(PAY));
    receiver_refuses(
        &own,
        peer::caller(Some(valid()), TLS12),
        Reason::Protocol,
        "TLS 1.2",
    );
    caller_refuses(
        &own,
        peer::receiver(valid(), TLS12),
        Reason::Protocol,
        "TLS 1.2",
    );
    // The receiver refuses the ClientHello, before a certificate of the caller.
    let old = Arc::new(peer::caller(Some(valid()), TLS12));
    let (_, server) = connect(&old, &receiver(&own));
    assert_eq!(
        server.error,
        Some(PeerIncompatible::Tls12NotOfferedOrEnabled.into())
    );
    let mut h2 = peer::caller(Some(valid()), TLS13);
    h2.alpn_protocols = vec![b"h2".to_vec()];
    receiver_refuses(&own, h2, Reason::Protocol, "another ALPN");
}

#[test]
fn mtl_20_a_peer_with_no_alpn_shows_in_the_connection() {
    // `rustls` does not refuse it: the owner of the connection must.
    let authority = Authority::new();
    let own = authority.credentials(CART);
    let mut silent = peer::caller(Some(authority.certify(&leaf(PAY))), TLS13);
    silent.alpn_protocols.clear();
    let (_, server) = connect(&Arc::new(silent), &receiver(&own));
    assert_eq!((server.error, server.alpn), (None, None));
    let mut silent = peer::receiver(authority.certify(&leaf(PAY)), TLS13);
    silent.alpn_protocols.clear();
    let (client, _) = connect(&caller(&own, &[PAY]), &Arc::new(silent));
    assert_eq!((client.error, client.alpn), (None, None));
}

#[test]
fn mtl_20_a_caller_refuses_a_valid_leaf_of_another_application() {
    let authority = Authority::new();
    let (cart, pay) = (authority.credentials(CART), authority.credentials(PAY));
    let refused = |expected: &[&str]| {
        let (client, server) = connect(&caller(&cart, expected), &receiver(&pay));
        assert_eq!(client.reason(), Some(Reason::IdentityMismatch));
        assert!(client.got.is_empty() && server.got.is_empty());
    };
    refused(&[CART]);
    refused(&["spiffe://cluster.local/ns/other/app/pay"]);
    refused(&[]);
    // One of several expected applications is sufficient. A receiver accepts each application.
    let (client, server) = connect(&caller(&cart, &[CART, PAY]), &receiver(&pay));
    assert_eq!((client.error, server.error), (None, None));
}

#[test]
fn mtl_20_a_second_connection_does_a_full_handshake() {
    let authority = Authority::new();
    let own = authority.credentials(CART);
    let valid = || authority.certify(&leaf(PAY));
    let second = |caller: &Arc<ClientConfig>, receiver: &Arc<ServerConfig>| {
        for _ in 0..2 {
            let (client, server) = connect(caller, receiver);
            assert_eq!((client.error, server.error), (None, None));
        }
        let name = ServerName::try_from("name.example").unwrap();
        let mut early = ClientConnection::new(caller.clone(), name).unwrap();
        let early = early.early_data().is_some();
        let (client, server) = connect(caller, receiver);
        assert_eq!(client.kind, server.kind);
        (client.kind.unwrap(), early)
    };
    // The control: two peers that permit the resumption and the early data use them.
    let open_caller = Arc::new(peer::caller(Some(valid()), TLS13));
    let open_receiver = Arc::new(peer::receiver(valid(), TLS13));
    assert_eq!(
        second(&open_caller, &open_receiver),
        (HandshakeKind::Resumed, true)
    );
    // One side of the crate is sufficient to prevent the two.
    let open_caller = Arc::new(peer::caller(Some(valid()), TLS13));
    for (caller, receiver) in [
        (&caller(&own, &[PAY]), &open_receiver),
        (&open_caller, &receiver(&own)),
    ] {
        assert_eq!(second(caller, receiver), (HandshakeKind::Full, false));
    }
}

#[test]
fn mtl_20_the_client_hello_has_the_alpn_only_and_no_sni() {
    let own = Authority::new().credentials(CART);
    let name = ServerName::try_from("name.example").unwrap();
    let mut client = ClientConnection::new(caller(&own, &[PAY]), name).unwrap();
    let mut bytes = Vec::new();
    client.write_tls(&mut bytes).unwrap();
    let mut acceptor = Acceptor::default();
    acceptor.read_tls(&mut bytes.as_slice()).unwrap();
    let accepted = acceptor.accept().ok().flatten().unwrap();
    let hello = accepted.client_hello();
    assert_eq!(hello.server_name(), None);
    assert_eq!(hello.alpn().unwrap().collect::<Vec<_>>(), [ALPN]);
    // `supported_versions` (43), 3 bytes: a list of 2 bytes with TLS 1.3 only.
    let versions = [0, 43, 0, 3, 2, 3, 4];
    assert!(bytes.windows(versions.len()).any(|w| w == versions));
}

#[test]
fn mtl_20_the_roots_of_a_change_of_the_authority_are_trusted_together() {
    // Two roots with one name: the leaf of each one is accepted while the two are trusted.
    let (old, new) = (Authority::new(), Authority::new());
    let both = format!("{}{}", old.pem, new.pem);
    let holds = |authority: &Authority, id| {
        let key = MeshKey::generate().unwrap();
        let answer = authority.sign(&leaf(id), &key);
        Credentials::accept(&key, &answer, &both, NOW).unwrap()
    };
    let (cart, pay) = (holds(&old, CART), holds(&new, PAY));
    for (from, to, expected) in [(&cart, &pay, PAY), (&pay, &cart, CART)] {
        let (client, server) = connect(&caller(from, &[expected]), &receiver(to));
        assert_eq!((client.error, server.error), (None, None));
    }
}
