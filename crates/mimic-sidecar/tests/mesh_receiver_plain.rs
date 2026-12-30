//! MTL-17: a plain connection ends, waits and is written in the log in the same way with the mesh
//! receiver and without it (spec §4.1, §7.13 "The receiver"). Each test runs without the receiver,
//! then with it in `off` and in `permissive`.

mod common;

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Fixture, Logs, capture_logs, closed_port, counted, fixture_configured, reset, until};
use mimic_core::mesh::tls::TlsMode;
use mimic_sidecar::listener::Direction;
use mimic_sidecar::mesh::MeshTlsSignals;
use mimic_sidecar::mesh::certificate::CertificateState;
use nix::sys::socket::{getsockopt, sockopt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const TIMEOUT: Duration = Duration::from_secs(5);
/// A stall that no test reaches.
const LONG: Duration = Duration::from_secs(30);
const BANNER: &[u8] = b"220 ready\r\n";
/// The header of the first SETTINGS frame of an HTTP/2 server.
const SETTINGS: &[u8] = &[0, 0, 0, 4, 0, 0, 0, 0, 0];

type Mode = Option<TlsMode>;

const MODES: [Mode; 3] = [None, Some(TlsMode::Off), Some(TlsMode::Permissive)];

struct Rig {
    f: Fixture,
    receiver: mimic_runtime::metrics::Metrics,
    app: TcpListener,
    /// `TCP_NODELAY` and the keepalive of each socket that the sidecar prepared.
    prepared: Arc<Mutex<Vec<(bool, bool)>>>,
}

/// An inbound listener in front of `app`, with the receiver in `mode`. A sidecar that holds no
/// certificate serves the plain connections too.
async fn rig(mode: Mode, stall: Duration) -> Rig {
    let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dst = app.local_addr().unwrap();
    let prepared = Arc::new(Mutex::new(Vec::new()));
    let mut receiver = mimic_runtime::metrics::Metrics::new("sidecar", "test");
    let f = inbound(dst, mode, stall, prepared.clone(), &mut receiver).await;
    Rig {
        f,
        receiver,
        app,
        prepared,
    }
}

async fn inbound(
    dst: SocketAddr,
    mode: Mode,
    stall: Duration,
    prepared: Arc<Mutex<Vec<(bool, bool)>>>,
    metrics: &mut mimic_runtime::metrics::Metrics,
) -> Fixture {
    fixture_configured(
        Direction::Inbound,
        move |_| Some(dst),
        move |shared| {
            let shared = shared
                .with_detect_stall(stall)
                .with_socket_observer(Arc::new(move |s| {
                    prepared.lock().unwrap().push((
                        getsockopt(s, sockopt::TcpNoDelay).unwrap(),
                        getsockopt(s, sockopt::KeepAlive).unwrap(),
                    ));
                }));
            let Some(mode) = mode else {
                return shared;
            };
            let signals = MeshTlsSignals::default();
            signals.register(metrics);
            shared
                .with_mesh_certificate(CertificateState::new(mode))
                .with_mesh_tls_signals(signals)
                .with_mesh_tls(mode)
        },
    )
    .await
}

impl Rig {
    async fn connect(&self) -> (TcpStream, TcpStream) {
        let client = TcpStream::connect(self.f.addr).await.unwrap();
        let (app, _) = timeout(TIMEOUT, self.app.accept()).await.unwrap().unwrap();
        (client, app)
    }

    /// The receiver counts the connection one time, as `plain`.
    async fn counted_plain(&self, mode: Mode) {
        if mode.is_none() {
            return;
        }
        until("one plain connection", || {
            let text = self.receiver.encode();
            let sum = |label| {
                common::metric(
                    &text,
                    "mimic_mesh_tls_connections_total",
                    &["inbound", label],
                )
            };
            sum("plain") == 1.0 && sum("failed") + sum("refused") + sum("mtls") == 0.0
        })
        .await;
    }
}

/// The bytes that `s` gets before its end, and how it ends: `None` is a FIN.
async fn end_of(s: &mut TcpStream) -> (Vec<u8>, Option<io::ErrorKind>) {
    let mut got = Vec::new();
    let end = timeout(TIMEOUT, s.read_to_end(&mut got))
        .await
        .expect("an end in time");
    (got, end.err().map(|e| e.kind()))
}

const RESET: Option<io::ErrorKind> = Some(io::ErrorKind::ConnectionReset);

/// The one access line of the connection has this result and these byte counts.
async fn access_line(logs: &Logs, mode: Mode, result: &str, bytes: (usize, usize)) {
    let lines = logs.access_exactly(1).await;
    let line = &lines[0];
    assert_eq!(line["message"], "connection", "{mode:?}");
    assert_eq!(line["result"], result, "{mode:?}");
    assert_eq!(
        (&line["bytes_in"], &line["bytes_out"]),
        (&bytes.0.into(), &bytes.1.into()),
        "{mode:?}"
    );
}

#[tokio::test]
async fn mtl_17_a_reset_of_the_app_before_any_byte_reaches_the_client_as_a_reset() {
    for mode in MODES {
        let logs = capture_logs();
        let rig = rig(mode, LONG).await;
        let (mut client, app) = rig.connect().await;
        sleep(Duration::from_millis(50)).await;
        reset(app);
        assert_eq!(end_of(&mut client).await, (vec![], RESET), "{mode:?}");
        access_line(&logs, mode, "upstream_reset", (0, 0)).await;
        rig.counted_plain(mode).await;
    }
}

#[tokio::test]
async fn mtl_17_a_reset_of_the_app_after_its_bytes_reaches_the_client_as_a_reset() {
    for mode in MODES {
        let logs = capture_logs();
        let rig = rig(mode, LONG).await;
        let (mut client, mut app) = rig.connect().await;
        let mut row = [0u8; 4];
        for _ in 0..3 {
            app.write_all(b"row\n").await.unwrap();
            client.read_exact(&mut row).await.unwrap();
        }
        reset(app);
        assert_eq!(end_of(&mut client).await, (vec![], RESET), "{mode:?}");
        access_line(&logs, mode, "upstream_reset", (0, 12)).await;
        rig.counted_plain(mode).await;
    }
}

#[tokio::test]
async fn mtl_17_a_reset_of_the_app_after_its_settings_does_not_wait_for_the_client() {
    for mode in MODES {
        let logs = capture_logs();
        let rig = rig(mode, LONG).await;
        let (mut client, mut app) = rig.connect().await;
        app.write_all(SETTINGS).await.unwrap();
        sleep(Duration::from_millis(50)).await;
        reset(app);
        assert_eq!(end_of(&mut client).await, (vec![], RESET), "{mode:?}");
        access_line(&logs, mode, "upstream_reset", (0, 0)).await;
        rig.counted_plain(mode).await;
    }
}

#[tokio::test]
async fn mtl_17_a_reset_of_the_client_reaches_the_app_as_a_reset() {
    for mode in MODES {
        // A silent client, then one that got the banner, then one that sent a part of a ClientHello.
        for (banner, sent) in [(false, &b""[..]), (true, b""), (false, b"\x16\x03\x01")] {
            let logs = capture_logs();
            let rig = rig(mode, LONG).await;
            let (mut client, mut app) = rig.connect().await;
            if banner {
                app.write_all(BANNER).await.unwrap();
                client.read_exact(&mut [0u8; 11]).await.unwrap();
            }
            client.write_all(sent).await.unwrap();
            sleep(Duration::from_millis(50)).await;
            reset(client);
            let (got, end) = end_of(&mut app).await;
            assert_eq!(end, RESET, "{mode:?} {banner} {sent:?}");
            assert_eq!(got, sent[..got.len()], "{mode:?}");
            let out = if banner { BANNER.len() } else { 0 };
            access_line(&logs, mode, "client_abort", (sent.len(), out)).await;
            rig.counted_plain(mode).await;
        }
    }
}

#[tokio::test]
async fn mtl_17_a_half_close_passes_and_the_other_side_still_answers() {
    for mode in MODES {
        for banner in [false, true] {
            let logs = capture_logs();
            let rig = rig(mode, LONG).await;
            let (mut client, mut app) = rig.connect().await;
            if banner {
                app.write_all(BANNER).await.unwrap();
                client.read_exact(&mut [0u8; 11]).await.unwrap();
            }
            client.shutdown().await.unwrap();
            assert_eq!(end_of(&mut app).await, (vec![], None), "{mode:?}");
            app.write_all(b"bye").await.unwrap();
            drop(app);
            assert_eq!(end_of(&mut client).await, (b"bye".to_vec(), None));
            let out = if banner { BANNER.len() + 3 } else { 3 };
            access_line(&logs, mode, "ok", (0, out)).await;
            rig.counted_plain(mode).await;
        }
    }
}

#[tokio::test]
async fn mtl_17_the_two_sockets_are_prepared_before_the_first_byte_of_the_client() {
    let _logs = capture_logs();
    for mode in MODES {
        for banner in [false, true] {
            let rig = rig(mode, LONG).await;
            let (mut client, mut app) = rig.connect().await;
            if banner {
                app.write_all(BANNER).await.unwrap();
                client.read_exact(&mut [0u8; 11]).await.unwrap();
            }
            until("two sockets", || rig.prepared.lock().unwrap().len() >= 2).await;
            assert_eq!(
                *rig.prepared.lock().unwrap(),
                [(true, true), (true, true)],
                "{mode:?}: TCP_NODELAY and keepalive of the client socket and of the app socket"
            );
        }
    }
}

#[tokio::test]
async fn mtl_17_the_app_gets_the_bytes_of_a_client_that_does_not_read() {
    let _logs = capture_logs();
    for mode in MODES {
        let rig = rig(mode, LONG).await;
        let (mut client, app) = rig.connect().await;
        let (mut read, mut write) = app.into_split();
        let pushed = Arc::new(Mutex::new(0usize));
        let push = tokio::spawn({
            let pushed = pushed.clone();
            async move {
                let block = vec![7u8; 64 * 1024];
                while let Ok(n) = write.write(&block).await {
                    *pushed.lock().unwrap() += n;
                }
            }
        });
        // The buffers of the four sockets are full.
        let mut last = usize::MAX;
        while last != *pushed.lock().unwrap() {
            last = *pushed.lock().unwrap();
            sleep(Duration::from_millis(300)).await;
        }
        client.write_all(b"STOP").await.unwrap();
        let mut got = [0u8; 4];
        let read = timeout(TIMEOUT, read.read_exact(&mut got)).await;
        assert!(
            matches!(read, Ok(Ok(_))) && &got == b"STOP",
            "{mode:?}: the app did not get the bytes of the client: {read:?}"
        );
        push.abort();
    }
}

#[tokio::test]
async fn mtl_17_settings_of_the_app_wait_for_the_client_for_the_stall_at_most() {
    let _logs = capture_logs();
    for mode in MODES {
        for first in [SETTINGS, &SETTINGS[..1]] {
            let rig = rig(mode, Duration::from_millis(500)).await;
            let (mut client, mut app) = rig.connect().await;
            let begun = Instant::now();
            app.write_all(first).await.unwrap();
            let mut got = vec![0u8; first.len()];
            timeout(TIMEOUT, client.read_exact(&mut got))
                .await
                .unwrap_or_else(|_| panic!("{mode:?}: no byte of the app after the stall"))
                .unwrap();
            assert_eq!(got, first);
            assert!(begun.elapsed() >= Duration::from_millis(450), "{mode:?}");
            // The connection is a tunnel now.
            app.write_all(b"more").await.unwrap();
            client.read_exact(&mut [0u8; 4]).await.unwrap();
        }
    }
}

#[tokio::test]
async fn mtl_17_bytes_of_the_app_that_are_not_settings_after_all_leave_at_once() {
    let _logs = capture_logs();
    for mode in MODES {
        let rig = rig(mode, LONG).await;
        let (mut client, mut app) = rig.connect().await;
        for part in [&[0u8][..], &[0], b"\x05hello"] {
            app.write_all(part).await.unwrap();
            sleep(Duration::from_millis(50)).await;
        }
        let mut got = [0u8; 8];
        timeout(Duration::from_secs(1), client.read_exact(&mut got))
            .await
            .unwrap_or_else(|_| panic!("{mode:?}: the bytes of the app wait"))
            .unwrap();
        assert_eq!(&got, b"\0\0\x05hello");
        // An app that ends in a header of SETTINGS that is not whole.
        let (mut client, mut app) = rig.connect().await;
        app.write_all(&SETTINGS[..4]).await.unwrap();
        drop(app);
        let end = timeout(Duration::from_secs(1), end_of(&mut client)).await;
        assert_eq!(end, Ok((SETTINGS[..4].to_vec(), None)), "{mode:?}");
    }
}

#[tokio::test]
async fn mtl_17_a_part_of_settings_does_not_wait_after_the_client_spoke() {
    let _logs = capture_logs();
    for mode in MODES {
        let rig = rig(mode, LONG).await;
        let (mut client, mut app) = rig.connect().await;
        app.write_all(&SETTINGS[..3]).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        client.write_all(b"\x01hello").await.unwrap();
        app.read_exact(&mut [0u8; 6]).await.unwrap();
        let mut got = [0u8; 3];
        timeout(Duration::from_secs(1), client.read_exact(&mut got))
            .await
            .unwrap_or_else(|_| panic!("{mode:?}: the bytes of the app wait"))
            .unwrap();
        assert_eq!(got, SETTINGS[..3]);
    }
}

#[tokio::test]
async fn mtl_17_a_preface_in_two_parts_after_the_settings_is_http2() {
    for mode in MODES {
        let logs = capture_logs();
        let rig = rig(mode, LONG).await;
        let (mut client, mut app) = rig.connect().await;
        // The settings of a server, then those of the client in the two parts of its preface.
        app.write_all(SETTINGS).await.unwrap();
        sleep(Duration::from_millis(150)).await;
        client.write_all(b"PRI * HTTP/2.0").await.unwrap();
        sleep(Duration::from_millis(50)).await;
        client.write_all(b"\r\n\r\nSM\r\n\r\n").await.unwrap();
        client.write_all(SETTINGS).await.unwrap();
        counted(
            &rig.f.metrics,
            r#"mimic_proxy_connections_total{direction="inbound",protocol="h2""#,
        )
        .await;
        drop((client, app));
        assert_eq!(logs.access().len(), 0, "{mode:?}: a tunnel");
    }
}

#[tokio::test]
async fn mtl_17_a_part_of_a_record_after_the_banner_reaches_the_app_after_the_stall() {
    for mode in MODES {
        let logs = capture_logs();
        let rig = rig(mode, Duration::from_millis(400)).await;
        let (mut client, mut app) = rig.connect().await;
        app.write_all(BANNER).await.unwrap();
        client.read_exact(&mut [0u8; 11]).await.unwrap();
        // Three bytes that can start a ClientHello, then no more: a protocol of the app.
        client.write_all(b"\x16\x03\x01").await.unwrap();
        let mut got = [0u8; 3];
        timeout(TIMEOUT, app.read_exact(&mut got))
            .await
            .unwrap_or_else(|_| panic!("{mode:?}: the app did not get the bytes"))
            .unwrap();
        assert_eq!(&got, b"\x16\x03\x01");
        // The same bytes, then a FIN: no wait.
        client.write_all(b"\x16\x03").await.unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(end_of(&mut app).await, (b"\x16\x03".to_vec(), None));
        drop(app);
        access_line(&logs, mode, "ok", (5, BANNER.len())).await;
        rig.counted_plain(mode).await;
    }
}

#[tokio::test]
async fn mtl_17_an_app_that_refuses_closes_a_silent_client_at_once() {
    let _logs = capture_logs();
    for mode in MODES {
        let dead = closed_port().await;
        let mut metrics = mimic_runtime::metrics::Metrics::new("sidecar", "test");
        let f = inbound(dead, mode, LONG, Arc::default(), &mut metrics).await;
        let mut client = TcpStream::connect(f.addr).await.unwrap();
        let (got, _) = end_of(&mut client).await;
        assert!(got.is_empty(), "{mode:?}");
        counted(
            &f.metrics,
            r#"mimic_tcp_connections_total{direction="inbound",result="connect_error"} 1"#,
        )
        .await;
    }
}
