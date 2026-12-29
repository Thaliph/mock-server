//! MTL-17: a thousand connections that end in each way through the mesh receiver leave no socket, no
//! task and no place under the cap. Alone in its binary: it counts the descriptors of the process.

mod common;

use std::time::Duration;

use common::{fixture_configured, metric, until};
use mimic_core::mesh::tls::TlsMode;
use mimic_sidecar::listener::{Direction, raise_fd_limit};
use mimic_sidecar::mesh::certificate::CertificateState;
use mimic_sidecar::mesh::receiver::ReceiverState;
use socket2::SockRef;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CONNECTIONS: usize = 1000;
/// The start of a ClientHello.
const PREFIX: &[u8] = b"\x16\x03\x01";

#[derive(Debug, Clone, Copy)]
enum End {
    ClientReset,
    AppReset,
    /// No byte at all, then the client closes.
    Silence,
    /// The client closes its side, the app answers and closes.
    HalfClose,
    /// A part of a ClientHello, then the stall.
    Stall,
}

fn reset(s: TcpStream) {
    SockRef::from(&s).set_linger(Some(Duration::ZERO)).unwrap();
}

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

fn tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

#[tokio::test]
async fn mtl_17_connections_that_end_in_each_way_leave_nothing() {
    raise_fd_limit();
    for mode in [TlsMode::Off, TlsMode::Permissive] {
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = app.local_addr().unwrap();
        let mut metrics = mimic_runtime::metrics::Metrics::new("sidecar", "test");
        let receiver = ReceiverState::new();
        receiver.register(&mut metrics);
        let f = fixture_configured(
            Direction::Inbound,
            move |_| Some(dst),
            move |shared| {
                // The cap is one round: a place that does not come back stops the next one.
                shared
                    .with_max_connections(CONNECTIONS)
                    .with_detect_stall(Duration::from_secs(1))
                    .with_mesh_certificate(CertificateState::new(mode))
                    .with_mesh_receiver(receiver)
                    .with_mesh_tls(mode)
            },
        )
        .await;
        let base = (open_files(), tasks());
        let mut served = 0;
        for banner in [false, true] {
            for end in [
                End::ClientReset,
                End::AppReset,
                End::Silence,
                End::HalfClose,
                End::Stall,
            ] {
                let mut pairs = Vec::with_capacity(CONNECTIONS);
                for _ in 0..CONNECTIONS {
                    let client = TcpStream::connect(f.addr).await.unwrap();
                    pairs.push((client, app.accept().await.unwrap().0));
                }
                for (client, app) in &mut pairs {
                    if banner {
                        app.write_all(b"220 ready\r\n").await.unwrap();
                        client.read_exact(&mut [0u8; 11]).await.unwrap();
                    }
                }
                for (mut client, mut app) in pairs.drain(..) {
                    match end {
                        End::ClientReset => {
                            reset(client);
                            assert!(app.read(&mut [0u8; 1]).await.is_err(), "{mode:?}");
                        }
                        End::AppReset => {
                            reset(app);
                            assert!(client.read(&mut [0u8; 1]).await.is_err(), "{mode:?}");
                        }
                        End::Silence => drop((client, app)),
                        End::HalfClose => {
                            client.shutdown().await.unwrap();
                            assert_eq!(app.read(&mut [0u8; 1]).await.unwrap(), 0);
                            app.write_all(b"bye").await.unwrap();
                            drop(app);
                            let mut got = Vec::new();
                            client.read_to_end(&mut got).await.unwrap();
                            assert_eq!(got, b"bye", "{mode:?}");
                        }
                        End::Stall => {
                            client.write_all(PREFIX).await.unwrap();
                            tokio::spawn(async move {
                                // The app gets the prefix, then the reset or the close of the client.
                                let mut got = Vec::new();
                                let _ = app.read_to_end(&mut got).await;
                                let _ = client.read(&mut [0u8; 1]).await;
                                assert_eq!(got, PREFIX);
                            });
                        }
                    }
                }
                if matches!(end, End::Stall) && banner {
                    // A tunnel by now: the prefix went to the app, and no side closes.
                    f.shared.shutdown();
                    f.shared.drain(Duration::from_secs(3)).await;
                }
                served += CONNECTIONS;
                until(
                    "the connections, the sockets and the tasks are gone",
                    || {
                        let active = metric(
                            &f.metrics.encode(),
                            "mimic_proxy_active_connections",
                            &["inbound"],
                        );
                        active == 0.0 && open_files() <= base.0 && tasks() <= base.1
                    },
                )
                .await;
                let plain = metric(
                    &metrics.encode(),
                    "mimic_mesh_tls_connections_total",
                    &["inbound", "plain"],
                );
                assert_eq!(plain, served as f64, "{mode:?} {banner} {end:?}");
                let written = metric(
                    &f.metrics.encode(),
                    "mimic_proxy_connections_total",
                    &["inbound", "tcp"],
                );
                assert_eq!(written, served as f64, "{mode:?} {banner} {end:?}");
            }
        }
    }
}
