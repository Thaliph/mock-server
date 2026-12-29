//! A fake API server for the Secrets of the controller, which checks the `resourceVersion` as the
//! real one, and the tests of the client.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use http::Method;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use prometheus_client::registry::Registry;
use serde_json::{Value, json};

use super::Secrets;
use crate::cert_manager::{self, CertConfig, CertMetrics};
use crate::mesh::authority::{self, AuthorityConfig, AuthorityMetrics, RECORD};
use crate::tls::CertSlot;
use crate::tls_ca::{self, SeedMetrics, SeedSlot, TlsCaConfig};
use crate::webhook::tests::{Capture, capture_logs};

/// The Secret of the mesh authority.
pub(crate) const CA: &str = "mimic-mesh-ca";
/// The Secret of the TLS seed.
pub(crate) const SEED: &str = "mimic-tls-ca";

/// The Secret of the webhook certificates.
pub(crate) const WEBHOOK: &str = "mimic-webhook-tls";

pub(crate) type Data = BTreeMap<String, ByteString>;

#[derive(Clone)]
pub(crate) enum Fault {
    Status(u16),
    Hang,
    /// The task that sends the request panics.
    Panic,
    /// `200` with this body.
    Body(String),
}

type Hook = Box<dyn FnOnce(&mut Server) + Send>;

/// The Secrets of the namespace, and the requests in their order.
#[derive(Default)]
pub(crate) struct Server {
    pub secrets: BTreeMap<String, Secret>,
    version: u64,
    seen: Vec<String>,
    pub conflicts: usize,
    pub faults: BTreeMap<String, Fault>,
    /// Another client: each entry runs before the server answers the request that it names.
    before: VecDeque<(String, Hook)>,
}

impl Server {
    pub fn put(&mut self, name: &str, mut secret: Secret) {
        self.version += 1;
        secret.metadata.name = Some(name.to_string());
        secret.metadata.resource_version = Some(self.version.to_string());
        self.secrets.insert(name.to_string(), secret);
    }

    fn answer(&mut self, method: &Method, name: &str, body: &[u8]) -> (u16, Value) {
        let failure = |code: u16| {
            let status = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                "message": "no", "reason": "no", "code": code});
            (code, status)
        };
        if let Some(Fault::Status(code)) = self.faults.get(&format!("{method} {name}")) {
            return failure(*code);
        }
        let Some(stored) = self.secrets.get(name) else {
            return failure(404);
        };
        if method == Method::PUT {
            let secret: Secret = serde_json::from_slice(body).unwrap();
            if secret.metadata.resource_version != stored.metadata.resource_version {
                self.conflicts += 1;
                return failure(409);
            }
            self.put(name, secret);
        }
        (200, serde_json::to_value(&self.secrets[name]).unwrap())
    }
}

#[derive(Clone)]
pub(crate) struct Cluster(Arc<Mutex<Server>>);

impl Cluster {
    /// The three Secrets as the chart renders them: with no data.
    pub fn new() -> Cluster {
        let mut server = Server::default();
        server.put(CA, Secret::default());
        server.put(SEED, Secret::default());
        server.put(WEBHOOK, Secret::default());
        Cluster(Arc::new(Mutex::new(server)))
    }

    pub fn with(ca: Data, record: Option<&str>) -> Cluster {
        let cluster = Cluster::new();
        cluster.set_ca(ca);
        cluster.set_record(record);
        cluster
    }

    pub fn lock(&self) -> MutexGuard<'_, Server> {
        self.0.lock().unwrap()
    }

    pub fn set_ca(&self, data: Data) {
        let mut server = self.lock();
        let mut secret = server.secrets.get(CA).cloned().unwrap_or_default();
        secret.data = Some(data);
        server.put(CA, secret);
    }

    pub fn ca(&self) -> Data {
        self.lock().secrets[CA].data.clone().unwrap_or_default()
    }

    pub fn seed(&self) -> Option<Data> {
        self.lock().secrets[SEED].data.clone()
    }

    pub fn set_seed(&self, data: Data) {
        let mut server = self.lock();
        let mut secret = server.secrets[SEED].clone();
        secret.data = Some(data);
        server.put(SEED, secret);
    }

    pub fn set_record(&self, record: Option<&str>) {
        let mut server = self.lock();
        let mut secret = server.secrets[SEED].clone();
        secret.metadata.annotations =
            record.map(|record| BTreeMap::from([(RECORD.to_string(), record.to_string())]));
        server.put(SEED, secret);
    }

    pub fn record(&self) -> Option<String> {
        let server = self.lock();
        let annotations = server.secrets[SEED].metadata.annotations.as_ref()?;
        annotations.get(RECORD).cloned()
    }

    pub fn fault(&self, request: &str, fault: Fault) {
        self.lock().faults.insert(request.to_string(), fault);
    }

    pub fn before(&self, request: &str, hook: impl FnOnce(&mut Server) + Send + 'static) {
        let entry: (String, Hook) = (request.to_string(), Box::new(hook));
        self.lock().before.push_back(entry);
    }

    /// The requests since the last call.
    pub fn seen(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().seen)
    }

    pub fn client(&self) -> kube::Client {
        let cluster = self.clone();
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let cluster = cluster.clone();
            async move {
                let method = request.method().clone();
                let path = request.uri().path().to_string();
                // The webhook configuration does not exist: only the Secrets are of interest.
                let name = path
                    .strip_prefix("/api/v1/namespaces/mimic-system/secrets/")
                    .or_else(|| path.strip_prefix("/apis/admissionregistration.k8s.io/v1/"))
                    .unwrap_or_else(|| panic!("a request to {path}"))
                    .to_string();
                let bytes = request.into_body().collect_bytes().await.unwrap();
                // The requests of two replicas alternate.
                tokio::task::yield_now().await;
                let line = format!("{method} {name}");
                let fault = {
                    let mut server = cluster.lock();
                    server.seen.push(line.clone());
                    if server.before.front().is_some_and(|(on, _)| *on == line) {
                        let (_, hook) = server.before.pop_front().unwrap();
                        hook(&mut server);
                    }
                    server.faults.get(&line).cloned()
                };
                let (status, body) = match fault {
                    Some(Fault::Hang) => std::future::pending().await,
                    Some(Fault::Panic) => panic!("a panic of the test"),
                    Some(Fault::Body(body)) => (200, body),
                    _ => {
                        let (status, body) = cluster.lock().answer(&method, &name, &bytes);
                        (status, body.to_string())
                    }
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(body.into_bytes()))
                        .unwrap(),
                )
            }
        });
        kube::Client::new(service, "default")
    }
}

pub(crate) fn raw(capture: &Capture) -> String {
    String::from_utf8(capture.0.lock().unwrap().clone()).unwrap()
}

/// No form of a key of `data` is in `text`: PEM, base64 of the Secret, or a list of bytes.
pub(crate) fn assert_no_key(text: &str, data: &Data) {
    use base64::Engine;
    let pem = String::from_utf8(data["ca.key"].0.clone()).unwrap();
    for part in pem.lines().filter(|l| !l.starts_with("-----")) {
        assert!(!text.contains(part), "a line of the PEM of the key");
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&data["ca.key"].0);
    assert!(!text.contains(&encoded[..40]), "the key of the Secret");
    // `-----` as a list of bytes, as the debug output of a Secret gives it.
    assert!(!text.contains("45, 45, 45, 45, 45"), "the bytes of a PEM");
    assert!(!text.contains("PRIVATE KEY"), "the header of a key");
}

/// An answer `200` that does not parse as a Secret, and that holds a key.
fn broken(canary: &str) -> Fault {
    let body = json!({"apiVersion": "v1", "kind": "Secret", "metadata": 1,
        "data": {"ca.key": canary, "tls.key": canary, "seed": canary}});
    Fault::Body(body.to_string())
}

#[tokio::test(start_paused = true)]
async fn mtl_06_no_line_holds_an_answer_with_one_of_the_three_secrets() {
    const CANARY: &str = "Y2FuYXJ5LW9mLWEtcHJpdmF0ZS1rZXk";
    for (name, target) in [
        (WEBHOOK, "mimic_controller::cert_manager"),
        (SEED, "mimic_controller::tls_ca"),
        (CA, "mimic_controller::mesh::authority"),
    ] {
        for method in ["GET", "PUT"] {
            let (capture, _guard) = capture_logs();
            let cluster = Cluster::new();
            cluster.fault(&format!("{method} {name}"), broken(CANARY));
            let (client, mut registry) = (cluster.client(), Registry::default());
            let namespace = "mimic-system".to_string();
            let task = match name {
                WEBHOOK => tokio::spawn(cert_manager::manage(
                    client,
                    CertConfig {
                        namespace,
                        service: "mimic".into(),
                        secret: name.into(),
                        configuration: "mimic-injector".into(),
                    },
                    Arc::new(CertSlot::new()),
                    CertMetrics::register(&mut registry),
                )),
                SEED => tokio::spawn(tls_ca::manage(
                    client,
                    TlsCaConfig {
                        namespace,
                        secret: name.into(),
                    },
                    Arc::new(SeedSlot::new()),
                    SeedMetrics::register(&mut registry),
                )),
                _ => tokio::spawn(authority::manage(
                    client,
                    AuthorityConfig {
                        namespace,
                        secret: name.into(),
                        record: SEED.into(),
                    },
                    Arc::default(),
                    AuthorityMetrics::register(&mut registry),
                )),
            };
            tokio::time::sleep(Duration::from_secs(5)).await;
            task.abort();
            assert!(
                cluster.seen().contains(&format!("{method} {name}")),
                "{method} {name}"
            );
            let logs = raw(&capture);
            assert!(
                !logs.contains(CANARY),
                "a line holds the key: {method} {name}"
            );
            // The failure is in a line of the task itself.
            assert!(logs.contains(target), "{method} {name}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mtl_06_a_request_for_a_secret_has_one_of_four_results() {
    let cluster = Cluster::new();
    let secrets = Secrets::new(cluster.client(), "mimic-system");
    let first = secrets.read(CA).await.unwrap().unwrap();
    assert_eq!(secrets.replace(CA, &first).await, Ok(true));
    // The `resourceVersion` of `first` is not the last one.
    assert_eq!(secrets.replace(CA, &first).await, Ok(false));
    assert_eq!(secrets.read("other").await, Ok(None));
    assert_eq!(
        secrets.replace("other", &first).await,
        Err("write of the Secret other: status 404".to_string())
    );
    let started = tokio::time::Instant::now();
    for (fault, cause) in [
        (Fault::Status(403), "status 403"),
        (Fault::Status(500), "status 500"),
        (Fault::Hang, "no answer in 10 s"),
        (broken("key"), "the answer does not parse"),
    ] {
        cluster.fault("GET mimic-mesh-ca", fault.clone());
        cluster.fault("PUT mimic-mesh-ca", fault.clone());
        assert_eq!(
            secrets.read(CA).await,
            Err(format!("read of the Secret mimic-mesh-ca: {cause}"))
        );
        // The answer of a write is not read: the status is the result.
        let written = match fault {
            Fault::Body(_) => Ok(true),
            _ => Err(format!("write of the Secret mimic-mesh-ca: {cause}")),
        };
        assert_eq!(secrets.replace(CA, &first).await, written);
    }
    assert_eq!(started.elapsed().as_secs(), 20);
}
