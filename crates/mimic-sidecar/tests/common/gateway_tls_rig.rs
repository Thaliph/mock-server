//! A gateway in the test process with one `HTTPS` and one `HTTP` listener (GW-133 to GW-138),
//! its HTTP/2 client over TLS, and backends that record what they receive: a raw HTTP/1.1 one
//! that keeps the bytes, and an HTTP/2 one with prior knowledge.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use hyper::http::request::Parts;
use hyper::{HeaderMap, Request, Response};
use mimic_core::gateway::view::GatewayView;
use mimic_core::mesh::policy::defaults;
use mimic_core::mesh::view::FORMAT;
use mimic_runtime::admin;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::gateway::config::{GatewayConfig, GatewayController};
use mimic_sidecar::gateway::follow::GatewayFollower;
use mimic_sidecar::gateway::serve::Gateway;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tower::ServiceExt;

use crate::common::gateway_rig::free_port;
use crate::common::{metric, until};
use crate::mesh_api::{MeshApi, mesh_api_live};

pub const TIMEOUT: Duration = Duration::from_secs(5);

/// A Service port 80 whose pods are `pods`; `app_protocol` as the view writes it.
pub fn service(pods: &[SocketAddr], app_protocol: Option<&str>, retries: u32) -> Value {
    let mut policy = defaults();
    policy.retries = retries;
    let mut port = json!({"name": "http", "targetPort": 80});
    if let Some(value) = app_protocol {
        port["appProtocol"] = value.into();
    }
    let endpoints: Vec<Value> = pods
        .iter()
        .map(|a| json!({"ip": a.ip(), "port": a.port(), "ready": true}))
        .collect();
    json!({
        "endpoints": {"80": endpoints}, "generations": {}, "ips": [],
        "policy": policy, "ports": {"80": port},
    })
}

/// A rule that sends the paths under `prefix` to port 80 of `service`.
pub fn rule(prefix: &str, service: &str) -> Value {
    json!({
        "backends": [{"port": 80, "service": service, "weight": 1}],
        "matches": [{"path": {"type": "PathPrefix", "value": prefix}}],
    })
}

/// A listener of the view; on the `HTTPS` port `certificate` names its Secret.
pub fn listener(name: &str, host: &str, certificate: Option<&str>, rules: &[Value]) -> Value {
    let mut out = json!({
        "hostname": host, "name": name,
        "routes": [{"hostnames": [host], "name": format!("shop/{name}"), "rules": rules}],
    });
    if let Some(secret) = certificate {
        out["certificates"] = json!([secret]);
    }
    out
}

pub struct Rig {
    pub gateway: Arc<Gateway>,
    pub https: SocketAddr,
    pub http: SocketAddr,
    pub metrics: Arc<Metrics>,
    ca: CertificateDer<'static>,
    view: watch::Sender<(String, String)>,
    revision: AtomicUsize,
    _api: MeshApi,
    _dir: tempfile::TempDir,
}

fn view_json(https: u16, http: u16, tls: &[Value], plain: &[Value], services: &Value) -> String {
    let view = json!({
        "format": FORMAT, "gateway": "shop/web-gw", "generations": {},
        "listeners": {https.to_string(): tls, http.to_string(): plain},
        "services": services,
    });
    // The canonical bytes: what the controller sends.
    GatewayView::from_json(&view.to_string())
        .expect("a gateway view")
        .to_json()
}

impl Rig {
    /// Starts the gateway; `redirect` dials the pods of the view at the backends of the test.
    /// The certificate `web-tls` covers `names`.
    pub async fn start(
        names: &[&str],
        (tls, plain): (&[Value], &[Value]),
        services: Value,
        redirect: BTreeMap<SocketAddr, SocketAddr>,
    ) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let ca = write_certificate(&dir.path().join("certs/web-tls"), names);
        let auth_file = dir.path().join("auth-cred");
        fs::write(&auth_file, "gw-test-cred").unwrap();
        let (https, http) = (free_port(), free_port());
        let json = view_json(https, http, tls, plain, &services);
        let (api, view) = mesh_api_live((json, "\"1-0\"".into()), TIMEOUT).await;
        let config = GatewayConfig {
            ports: vec![https, http],
            https_ports: BTreeSet::from([https]),
            cert_dir: dir.path().join("certs"),
            cert_poll: Duration::from_millis(100),
            controller: Some(GatewayController {
                url: format!("https://{}", api.addr),
                ca: api.ca_pem.clone(),
                server_name: None,
                token_file: auth_file,
                gateway_name: "web-gw".into(),
            }),
            redirect,
            ..GatewayConfig::default()
        };
        let gateway = Gateway::new(config.clone());
        let follower = GatewayFollower::new(&config, gateway.state().clone())
            .unwrap()
            .unwrap();
        let bound = gateway.bind(false).unwrap();
        let at = |port: u16| bound.iter().find(|b| b.1.port() == port).unwrap().1;
        let (https, http) = (at(https), at(http));
        gateway.spawn(bound);
        let mut metrics = Metrics::new("gateway", "test");
        gateway.state().register(&mut metrics);
        let metrics = Arc::new(metrics);
        let router = admin::router(metrics.clone(), gateway.readiness());
        tokio::spawn(follower.run(std::future::pending()));
        tokio::spawn(gateway.state().clone().run_age(std::future::pending()));
        tokio::spawn(gateway.state().certs().clone().run(std::future::pending()));
        loop {
            let req = axum::http::Request::get("/readyz")
                .body(axum::body::Body::empty())
                .unwrap();
            if router.clone().oneshot(req).await.unwrap().status() == 200 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        until("the certificate is loaded", || {
            metric(
                &metrics.encode(),
                "mimic_gateway_certificates",
                &["state=\"loaded\""],
            ) >= 1.0
        })
        .await;
        Rig {
            gateway,
            https,
            http,
            metrics,
            ca,
            view,
            revision: AtomicUsize::new(1),
            _api: api,
            _dir: dir,
        }
    }

    /// Sends a new view.
    pub fn publish(&self, tls: &[Value], plain: &[Value], services: &Value) {
        let n = self.revision.fetch_add(1, Ordering::SeqCst);
        let json = view_json(self.https.port(), self.http.port(), tls, plain, services);
        self.view.send((json, format!("\"1-{n}\""))).unwrap();
    }

    /// A TLS connection for `sni` with the ALPN names of `alpn`.
    pub async fn connect(&self, sni: &str, alpn: &[&str]) -> TlsStream<TcpStream> {
        let mut roots = RootCertStore::empty();
        roots.add(self.ca.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
        let tcp = TcpStream::connect(self.https).await.unwrap();
        let name = ServerName::try_from(sni.to_string()).unwrap();
        TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .expect("a TLS handshake")
    }

    /// An HTTP/2 connection over TLS (ALPN `h2`).
    pub async fn h2(&self, sni: &str) -> H2 {
        let tls = self.connect(sni, &["h2"]).await;
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        H2::over(tls).await
    }
}

/// Writes a new CA's certificate for `names` in the layout of the kubelet; returns the CA.
fn write_certificate(slot: &std::path::Path, names: &[&str]) -> CertificateDer<'static> {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, "gw ca");
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let ca = params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_params(&params, &ca_key);
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf = CertificateParams::new(names)
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    let version = slot.join("..v1");
    fs::create_dir_all(&version).unwrap();
    fs::write(version.join("tls.crt"), leaf.pem()).unwrap();
    fs::write(version.join("tls.key"), leaf_key.serialize_pem()).unwrap();
    symlink("..v1", slot.join("..data")).unwrap();
    symlink("..data/tls.crt", slot.join("tls.crt")).unwrap();
    symlink("..data/tls.key", slot.join("tls.key")).unwrap();
    ca.der().clone()
}

/// A whole answer on HTTP/2.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub trailers: Option<HeaderMap>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub async fn read(response: Response<h2::RecvStream>) -> Result<Answer, h2::Error> {
        let (head, mut stream) = response.into_parts();
        let mut body = Vec::new();
        while let Some(chunk) = stream.data().await {
            let chunk = chunk?;
            stream.flow_control().release_capacity(chunk.len())?;
            body.extend_from_slice(&chunk);
        }
        Ok(Answer {
            status: head.status.as_u16(),
            headers: head.headers,
            body: body.into(),
            trailers: stream.trailers().await?,
        })
    }
}

/// An HTTP/2 client that sends what it is told: it does not check `content-length`.
pub struct H2 {
    pub send: h2::client::SendRequest<Bytes>,
    pub connection: tokio::task::JoinHandle<Result<(), h2::Error>>,
}

impl H2 {
    pub async fn over<T>(io: T) -> H2
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (send, connection) = h2::client::handshake(io).await.expect("an HTTP/2 preface");
        H2 {
            send,
            connection: tokio::spawn(connection),
        }
    }

    /// Sends `req`; with `body`, its chunks in `DATA` frames, then END_STREAM (or `trailers`).
    pub async fn call(
        &self,
        req: Request<()>,
        body: Option<&[&[u8]]>,
        trailers: Option<HeaderMap>,
    ) -> Result<Answer, h2::Error> {
        let work = async {
            let mut send = self.send.clone().ready().await?;
            let (response, mut stream) = send.send_request(req, body.is_none())?;
            if let Some(chunks) = body {
                for chunk in chunks {
                    stream.send_data(Bytes::copy_from_slice(chunk), false)?;
                }
                match trailers {
                    Some(trailers) => stream.send_trailers(trailers)?,
                    None => stream.send_data(Bytes::new(), true)?,
                }
            }
            Answer::read(response.await?).await
        };
        tokio::time::timeout(TIMEOUT, work)
            .await
            .expect("an answer in time")
    }

    pub async fn get(&self, url: &str) -> Answer {
        self.call(Request::get(url).body(()).unwrap(), None, None)
            .await
            .expect("an answer")
    }
}

/// One request as the raw HTTP/1.1 backend read it.
#[derive(Debug, Clone)]
pub struct Raw {
    /// The number of the backend connection, from 0.
    pub conn: usize,
    /// The bytes of the head, without the empty line.
    pub head: String,
    /// The body, decoded.
    pub body: Vec<u8>,
    /// False when the connection closed before the end of the body.
    pub complete: bool,
}

impl Raw {
    /// The values of the field `name`.
    pub fn fields(&self, name: &str) -> Vec<&str> {
        self.head
            .split("\r\n")
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
            .collect()
    }

    pub fn line(&self) -> &str {
        self.head.split("\r\n").next().unwrap_or_default()
    }
}

/// An HTTP/1.1 backend that keeps the bytes it reads. Its answer depends on the path:
/// `/chunked`, `/204`, `/304`, `/switch` (a `101`), `/refuse-once` (a trusted refusal, then a
/// `200`), `/hold` (none); otherwise `200` with the path as the body.
#[derive(Clone)]
pub struct RawBackend {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Vec<Raw>>>,
    pub connections: Arc<AtomicUsize>,
    pub closed: Arc<AtomicUsize>,
}

impl RawBackend {
    /// `pod` is the address of the backend in the view.
    pub async fn start(pod: SocketAddr) -> RawBackend {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = RawBackend {
            addr: listener.local_addr().unwrap(),
            seen: Arc::default(),
            connections: Arc::default(),
            closed: Arc::default(),
        };
        let served = backend.clone();
        let refused = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let conn = served.connections.fetch_add(1, Ordering::SeqCst);
                let (served, refused) = (served.clone(), refused.clone());
                tokio::spawn(async move {
                    served.serve(tcp, conn, pod, &refused).await;
                    served.closed.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        backend
    }

    pub fn requests(&self) -> Vec<Raw> {
        self.seen.lock().unwrap().clone()
    }

    pub fn last(&self) -> Raw {
        self.requests().pop().expect("a request")
    }

    async fn serve(&self, mut tcp: TcpStream, conn: usize, pod: SocketAddr, refused: &AtomicUsize) {
        let mut buf = Vec::new();
        loop {
            let Some(raw) = read_request(&mut tcp, &mut buf, conn).await else {
                return;
            };
            self.seen.lock().unwrap().push(raw.clone());
            if !raw.complete {
                return;
            }
            let target = raw.line().split(' ').nth(1).unwrap_or_default().to_string();
            let sized = |status: &str, extra: &str, body: &str| {
                format!(
                    "HTTP/1.1 {status}\r\n{extra}content-length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            let answer = match target.as_str() {
                "/chunked" => "HTTP/1.1 200 OK\r\nconnection: keep-alive, x-hop\r\nx-hop: 1\r\n\
                     keep-alive: timeout=5\r\ntransfer-encoding: chunked\r\n\r\n\
                     3\r\none\r\n3\r\ntwo\r\n0\r\n\r\n"
                    .to_string(),
                "/204" => "HTTP/1.1 204 No Content\r\n\r\n".to_string(),
                "/304" => "HTTP/1.1 304 Not Modified\r\netag: \"1\"\r\n\r\n".to_string(),
                "/switch" => "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\n\
                     upgrade: websocket\r\n\r\n"
                    .to_string(),
                "/refuse-once" if refused.fetch_add(1, Ordering::SeqCst) == 0 => sized(
                    "503 Service Unavailable",
                    &format!("x-mimic-error: overloaded\r\nx-mimic-endpoint: {pod}\r\n"),
                    "",
                ),
                "/hold" => {
                    let _ = tcp.read(&mut [0u8; 1]).await;
                    return;
                }
                _ if raw.line().starts_with("HEAD ") => {
                    "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n".to_string()
                }
                path => sized("200 OK", "", path),
            };
            if tcp.write_all(answer.as_bytes()).await.is_err() {
                return;
            }
        }
    }
}

/// Reads one request; `None` when the connection closes before a whole head.
async fn read_request(tcp: &mut TcpStream, buf: &mut Vec<u8>, conn: usize) -> Option<Raw> {
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if tcp.read_buf(buf).await.ok()? == 0 {
            return None;
        }
    };
    let mut raw = Raw {
        conn,
        head: String::from_utf8_lossy(&buf[..end]).into_owned(),
        body: Vec::new(),
        complete: true,
    };
    buf.drain(..end + 4);
    if raw.fields("transfer-encoding") == ["chunked"] {
        loop {
            let line = loop {
                if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                if !matches!(tcp.read_buf(buf).await, Ok(n) if n > 0) {
                    raw.complete = false;
                    return Some(raw);
                }
            };
            let size =
                usize::from_str_radix(std::str::from_utf8(&buf[..line]).ok()?.trim(), 16).ok()?;
            while buf.len() < line + 2 + size + 2 {
                if !matches!(tcp.read_buf(buf).await, Ok(n) if n > 0) {
                    raw.complete = false;
                    return Some(raw);
                }
            }
            raw.body.extend_from_slice(&buf[line + 2..line + 2 + size]);
            buf.drain(..line + 2 + size + 2);
            if size == 0 {
                return Some(raw);
            }
        }
    }
    let size: usize = raw
        .fields("content-length")
        .first()
        .map_or(0, |v| v.parse().unwrap());
    while buf.len() < size {
        if !matches!(tcp.read_buf(buf).await, Ok(n) if n > 0) {
            raw.complete = false;
            break;
        }
    }
    raw.body = buf.drain(..size.min(buf.len())).collect();
    Some(raw)
}

/// A request that a backend read: its head and its body.
pub type Seen = (Arc<Parts>, Bytes);

/// An HTTP/2 backend with prior knowledge: `200` with the body it read, then the trailer
/// `grpc-status: 0`.
#[derive(Clone)]
pub struct H2Backend {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl H2Backend {
    pub async fn start() -> H2Backend {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = H2Backend {
            addr: listener.local_addr().unwrap(),
            seen: Arc::default(),
        };
        let seen = backend.seen.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut connection = h2::server::handshake(tcp).await?;
                    while let Some(accepted) = connection.accept().await {
                        let (request, respond) = accepted?;
                        tokio::spawn(answer_h2(request, respond, seen.clone()));
                    }
                    Ok::<_, h2::Error>(())
                });
            }
        });
        backend
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn answer_h2(
    request: Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    seen: Arc<Mutex<Vec<Seen>>>,
) -> Result<(), h2::Error> {
    let (head, mut stream) = request.into_parts();
    let mut body = Vec::new();
    while let Some(chunk) = stream.data().await {
        let chunk = chunk?;
        stream.flow_control().release_capacity(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    let body = Bytes::from(body);
    seen.lock().unwrap().push((Arc::new(head), body.clone()));
    let response = Response::builder()
        .header("content-type", "application/grpc")
        .body(())
        .unwrap();
    let mut out = respond.send_response(response, false)?;
    out.send_data(body, false)?;
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", "0".parse().unwrap());
    out.send_trailers(trailers)
}
