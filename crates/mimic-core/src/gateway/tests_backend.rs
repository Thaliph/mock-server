//! GW-130: the protocol table of the gateway's backends.

use super::backend::{Client, is_grpc, speaks_h2};

#[test]
fn gw_130_each_row_of_the_table_gives_its_protocol() {
    // (client, grpc, h2c, HTTP/2 to the backend)
    let table = [
        (Client::Http1, false, false, false),
        (Client::Http1, true, false, false),
        (Client::Http1, false, true, true),
        (Client::Http1, true, true, true),
        (Client::Http2Cleartext, false, false, true),
        (Client::Http2Cleartext, true, false, true),
        (Client::Http2Cleartext, false, true, true),
        (Client::Http2Cleartext, true, true, true),
        (Client::Http2Tls, false, false, false),
        (Client::Http2Tls, true, false, true),
        (Client::Http2Tls, false, true, true),
        (Client::Http2Tls, true, true, true),
    ];
    for (client, grpc, h2c, h2) in table {
        assert_eq!(
            speaks_h2(client, grpc, h2c),
            h2,
            "{client:?} grpc={grpc} h2c={h2c}"
        );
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
