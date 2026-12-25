//! GW-130: the protocol table of the gateway's backends.

use super::backend::{Client, is_grpc, speaks_h2};

#[test]
fn gw_130_each_row_of_the_table_gives_its_protocol() {
    // (client, grpc, HTTP/2 to a backend without `appProtocol`)
    for (client, grpc, h2) in [
        (Client::Http1, false, false),
        (Client::Http1, true, false),
        (Client::Http2Cleartext, false, true),
        (Client::Http2Cleartext, true, true),
        (Client::Http2Tls, false, false),
        (Client::Http2Tls, true, true),
    ] {
        assert_eq!(speaks_h2(client, grpc), h2, "{client:?} grpc={grpc}");
    }
}

#[test]
fn gw_130_only_the_grpc_content_types_are_grpc() {
    for value in [
        "application/grpc",
        "application/grpc+proto",
        "application/grpc;charset=utf-8",
        "Application/GRPC",
    ] {
        assert!(is_grpc([value.as_bytes()]), "{value}");
    }
    for value in [
        "application/grpc-web",
        "application/grpc-web+proto",
        "application/grpcx",
        "application/json",
        "",
    ] {
        assert!(!is_grpc([value.as_bytes()]), "{value}");
    }
    assert!(!is_grpc([]));
    assert!(!is_grpc([&b"application/grpc"[..], b"application/grpc"]));
}
