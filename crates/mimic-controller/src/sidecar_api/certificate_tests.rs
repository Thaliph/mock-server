//! MTL-02 to MTL-04, MTL-06, MTL-13, MTL-46 and MTL-57: `POST /v1/mesh/certificate` (spec §7.13),
//! in-process, with a fake `TokenReview` and a pod cache that the test fills.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::Request;
use base64::engine::general_purpose::STANDARD;
use http_body_util::BodyExt;
use mimic_core::gateway::objects;
use mimic_core::mesh::certificate::MAX_REQUEST;
use mimic_core::mesh::identity::TrustDomain;
use mimic_mesh_tls::{Credentials, MeshKey, certificates};
use mimic_runtime::metrics::Metrics;
use serde_json::Value;
use tower::ServiceExt;
use x509_parser::certificate::X509Certificate;
use x509_parser::prelude::FromDer;

use super::tests::{Reviews, api};
use super::vm_tests::{unique, valkey_url};
use super::*;
use crate::certs;
use crate::mesh::authority::{Authority, AuthoritySlot};
use crate::mesh::tests_authority_form::{Pki, at, data, key_ids};
use crate::mesh::{Event, Hub, MeshConfig, MeshMetrics, Pod};
use crate::store::{StoreConfig, StoreMetrics};
use crate::tls_ca::Seed;

const URI: &str = "/v1/mesh/certificate";
const HOUR: u64 = 3600;
const NO_REVIEW: usize = 0;

struct Setup {
    api: SidecarApi,
    hub: Arc<Hub>,
    slot: Arc<AuthoritySlot>,
    metrics: Metrics,
    reviews: Reviews,
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_secs()
}

fn unix(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

/// A root that ends at `end`, in Unix seconds.
fn root(end: u64) -> Pki {
    Pki::with(|params| {
        params.not_before = at(unix(end - 48 * HOUR));
        params.not_after = at(unix(end));
    })
}

/// The authority with the signing root `roots[0]`, as the controller read it at `read`.
fn authority(roots: &[&Pki], read: u64) -> Arc<Authority> {
    let read = Authority::from_data(&data(roots[0], roots), unix(read));
    Arc::new(read.unwrap_or_else(|error| panic!("{error}")))
}

/// The gateways are in `shop` and `mimic-system`. The controller signs, and its list of pods is complete.
fn setup() -> Setup {
    let (mut api, mut metrics, reviews) = api(Arc::default(), ReviewLimiter::default());
    let hub = Hub::new(MeshConfig::default(), MeshMetrics::default());
    hub.feed_pods(Event::Init);
    hub.feed_pods(Event::InitDone);
    let slot = Arc::new(AuthoritySlot::default());
    slot.set(Some(authority(&[&root(now() + 100 * HOUR)], now())));
    api.certificates = Some(Certificates {
        hub: hub.clone(),
        authority: slot.clone(),
        trust_domain: TrustDomain::new("mesh.example").unwrap(),
        gateway_namespaces: ["shop", "mimic-system"].map(str::to_string).into(),
        metrics: CertificateMetrics::register(metrics.registry_mut()),
    });
    Setup {
        api,
        hub,
        slot,
        metrics,
        reviews,
    }
}

/// A pod as the webhook marks it, with the owner `owner` of the Deployment.
fn pod(uid: &str, application: Option<&str>, owner: &str) -> Pod {
    let hash = owner.rsplit('-').next().unwrap();
    let mut meta = json!({
        "namespace": "any", "name": "any", "uid": uid,
        "labels": {"pod-template-hash": hash, "mimic.platform.io/application": "label"},
        "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": owner,
                             "uid": "r", "controller": true}],
    });
    if let Some(name) = application {
        meta["annotations"] = json!({"mimic.platform.io/mesh-application": name});
    }
    Pod::of(meta)
}

fn put(s: &Setup, namespace: &str, name: &str, pod: Pod) {
    let key = (namespace.to_string(), name.to_string());
    s.hub.feed_pods(Event::Apply(key, pod));
}

/// The token of a pod. Each one has its own `TokenReview`.
fn token(namespace: &str, pod: &str, uid: &str) -> String {
    format!("ns|{namespace}|{pod}|t|{uid}")
}

fn body(key: &MeshKey) -> String {
    json!({"public_key": STANDARD.encode(key.public_key())}).to_string()
}

struct Answer {
    status: u16,
    retry: Option<String>,
    allow: Option<String>,
    text: String,
}

async fn send(router: &Router, method: Method, token: Option<&str>, body: String) -> Answer {
    let mut request = Request::builder().method(method).uri(URI);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request_to(router, request.body(Body::from(body)).unwrap()).await
}

async fn request_to(router: &Router, mut request: Request<Body>) -> Answer {
    let peer = Peer("10.1.1.1".parse().unwrap());
    request.extensions_mut().insert(peer);
    let response = router.clone().oneshot(request).await.unwrap();
    let header = |name: &str| {
        let value = response.headers().get(name)?;
        Some(value.to_str().unwrap().to_string())
    };
    let (retry, allow) = (header("retry-after"), header("allow"));
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        retry,
        allow,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

struct Rig {
    router: Router,
    hub: Arc<Hub>,
    slot: Arc<AuthoritySlot>,
    metrics: Metrics,
    reviews: Reviews,
}

impl Rig {
    fn of(s: Setup) -> Rig {
        Rig {
            router: router(Arc::new(s.api)),
            hub: s.hub,
            slot: s.slot,
            metrics: s.metrics,
            reviews: s.reviews,
        }
    }

    async fn post(&self, token: &str, body: String) -> Answer {
        send(&self.router, Method::POST, Some(token), body).await
    }

    /// The status and `Retry-After` of a good request with `token`.
    async fn refusal(&self, token: &str) -> (u16, Option<String>) {
        let answer = self.post(token, body(&MeshKey::generate().unwrap())).await;
        assert!(answer.status == 200 || answer.text.is_empty(), "no text");
        (answer.status, answer.retry)
    }

    /// The certificate for `token`: what the sidecar keeps of it.
    async fn certificate(&self, token: &str) -> Issued {
        let key = MeshKey::generate().unwrap();
        let answer = self.post(token, body(&key)).await;
        assert_eq!(answer.status, 200);
        Issued::of(&key, &answer.text)
    }

    async fn identity(&self, token: &str) -> String {
        self.certificate(token).await.identity
    }
}

struct Issued {
    identity: String,
    not_before: u64,
    not_after: u64,
    serial: Vec<u8>,
    leaf: String,
    roots: String,
}

impl Issued {
    /// The check of the sidecar on the answer: the form, the only SAN, the key and the chain.
    fn of(key: &MeshKey, answer: &str) -> Issued {
        let answer: Value = serde_json::from_str(answer).unwrap();
        let fields: Vec<&String> = answer.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["certificate", "roots"]);
        let text = |name: &str| answer[name].as_str().unwrap().to_string();
        let (leaf, roots) = (text("certificate"), text("roots"));
        let own = match Credentials::accept(key, &leaf, &roots, now()) {
            Ok(own) => own,
            Err(refusal) => panic!("the sidecar refuses the answer: {refusal}"),
        };
        let der = certificates(&leaf, 1).unwrap();
        let (_, cert) = X509Certificate::from_der(&der[0]).unwrap();
        Issued {
            identity: own.identity().to_string(),
            not_before: own.validity().not_before,
            not_after: own.validity().not_after,
            serial: cert.raw_serial().to_vec(),
            leaf,
            roots,
        }
    }
}

#[tokio::test]
async fn mtl_02_a_pod_gets_a_certificate_of_its_application() {
    let s = setup();
    let own = Pki::with(|params| {
        params.not_after = at(unix(now() + 100 * HOUR));
        params.key_identifier_method = rcgen::KeyIdMethod::PreSpecified(vec![7; 20]);
    });
    let old = root(now() - HOUR);
    // The first root signs. The answer has each trusted root, also an expired one.
    s.slot.set(Some(authority(&[&own, &old], now())));
    put(&s, "shop", "cart-1-a", pod("a", Some("cart"), "cart-1"));
    put(&s, "shop", "cart-1-b", pod("b", Some("cart"), "cart-1"));
    put(&s, "shop", "pay-1-c", pod("c", Some("pay"), "pay-1"));
    let rig = Rig::of(s);
    let before = now();
    let a = rig.certificate(&token("shop", "cart-1-a", "a")).await;
    let after = now();
    assert_eq!(a.identity, "spiffe://mesh.example/ns/shop/app/cart");
    assert!((before..=after).contains(&(a.not_before + HOUR)));
    assert_eq!(a.not_after - a.not_before, 25 * HOUR);
    assert_eq!(a.roots, format!("{}{}", own.pem, old.pem));
    assert_eq!(a.serial.len(), 16);
    // The root of an operator can have a Subject Key Identifier of any form: the leaf names it.
    let (of_root, _) = key_ids(&own.pem);
    let (of_leaf, authority) = key_ids(&a.leaf);
    assert_eq!(of_root, vec![7; 20]);
    assert_eq!(authority, Some(of_root));
    assert_eq!(of_leaf.len(), 20);

    // Another pod of the application, then one of another application. Each one has the service
    // account `default`.
    let b = rig.certificate(&token("shop", "cart-1-b", "b")).await;
    assert_eq!(b.identity, a.identity);
    assert_ne!(b.serial, a.serial);
    let pay = rig.identity(&token("shop", "pay-1-c", "c")).await;
    assert_eq!(pay, "spiffe://mesh.example/ns/shop/app/pay");

    // No other authority made it: not a root of §5, not the one of the webhook, and not another mesh
    // authority.
    let seed = Seed::generate(SystemTime::now());
    let of_seed = derive_root(&seed, "shop", "cart").unwrap();
    let webhook = certs::issue(
        &certs::Stored::default(),
        certs::Decision::NewCa,
        "mimic.example",
        SystemTime::now(),
    )
    .unwrap();
    let webhook = String::from_utf8(webhook.ca_crt).unwrap();
    let other = root(now() + 100 * HOUR);
    let der = certificates(&a.leaf, 1).unwrap();
    let (_, leaf) = X509Certificate::from_der(&der[0]).unwrap();
    for (pem, signed) in [
        (own.pem.as_str(), true),
        (of_seed.certificate_pem(), false),
        (webhook.as_str(), false),
        (other.pem.as_str(), false),
    ] {
        let der = certificates(pem, 1).unwrap();
        let (_, root) = X509Certificate::from_der(&der[0]).unwrap();
        let verified = leaf.verify_signature(Some(root.public_key())).is_ok();
        assert_eq!(verified, signed);
    }
}

#[tokio::test]
async fn mtl_02_a_certificate_never_ends_after_the_signing_root() {
    let s = setup();
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let rig = Rig::of(s);
    for (left, lifetime) in [(HOUR, HOUR), (23 * HOUR, 23 * HOUR), (25 * HOUR, 24 * HOUR)] {
        let end = now() + left;
        rig.slot.set(Some(authority(&[&root(end)], now())));
        let issued = rig.certificate(&token("shop", "p", "a")).await;
        let latest = now() + lifetime;
        assert!((latest - 5..=latest).contains(&issued.not_after), "{left}");
        assert!(issued.not_after <= end, "{left}");
        if left < 24 * HOUR {
            assert_eq!(issued.not_after, end);
        }
    }
}

#[tokio::test]
async fn mtl_03_the_request_cannot_choose_the_identity() {
    let s = setup();
    // The mark decides. The name of the pod, its owner and its label say another application.
    let mut marked = pod("a", Some("cart"), "pay-1");
    marked.gateway = Some("web".to_string());
    put(&s, "shop", "pay-1-x", marked);
    put(&s, "risk", "pay-1-x", pod("b", Some("scoring"), "pay-1"));
    let rig = Rig::of(s);
    let (shop, risk) = (token("shop", "pay-1-x", "a"), token("risk", "pay-1-x", "b"));
    let cart = "spiffe://mesh.example/ns/shop/app/cart";
    assert_eq!(rig.identity(&shop).await, cart);
    assert_eq!(
        rig.identity(&risk).await,
        "spiffe://mesh.example/ns/risk/app/scoring"
    );

    let key = MeshKey::generate().unwrap();
    let public_key = STANDARD.encode(key.public_key());
    for (field, value) in [
        ("namespace", "risk"),
        ("application", "pay"),
        ("identity", "spiffe://mesh.example/ns/risk/app/pay"),
        ("csr", "MIIB"),
    ] {
        let mut body = json!({"public_key": public_key});
        body[field] = json!(value);
        let answer = rig.post(&shop, body.to_string()).await;
        assert_eq!((answer.status, answer.text.as_str()), (400, ""), "{field}");
    }

    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{URI}?namespace=risk&application=pay"))
        .header("authorization", format!("Bearer {shop}"))
        .header("host", "pay.risk.svc")
        .header("x-mimic-application", "pay")
        .header("x-mimic-namespace", "risk")
        .body(Body::from(body(&key)))
        .unwrap();
    let answer = request_to(&rig.router, request).await;
    assert_eq!(answer.status, 200);
    assert_eq!(Issued::of(&key, &answer.text).identity, cart);
}

#[tokio::test]
async fn mtl_04_each_refusal_has_its_answer() {
    let s = setup();
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let rig = Rig::of(s);
    let good = token("shop", "p", "a");
    let one = Some("1".to_string());
    assert_eq!(rig.refusal(&good).await, (200, None));

    // The token. `wrong-audience` is a token for another audience, as the one of a load generator.
    for (bad, status) in [("bad", 401), ("wrong-audience", 401)] {
        assert_eq!(rig.refusal(bad).await, (status, None), "{bad}");
    }
    let reviews = rig.reviews.lock().unwrap().len();
    let none = send(&rig.router, Method::POST, None, String::new()).await;
    assert_eq!(none.status, 401);
    assert_eq!(rig.reviews.lock().unwrap().len(), reviews, "no review");
    // A token without a pod, as the one that is bound to a Secret, and claims with no UID.
    for bad in ["no-claim", "ns|shop|p|t"] {
        assert_eq!(rig.refusal(bad).await, (403, None), "{bad}");
    }
    // The body is not read for these callers.
    let unread = "x".repeat(MAX_REQUEST + 1);
    assert_eq!(rig.post("bad", unread.clone()).await.status, 401);
    assert_eq!(rig.post("no-claim", unread.clone()).await.status, 403);

    // The body and the key.
    let mut key = MeshKey::generate().unwrap().public_key().to_vec();
    key[90] ^= 1;
    let off_curve = json!({"public_key": STANDARD.encode(key)}).to_string();
    let p384 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
    let p384 = rcgen::PublicKeyData::subject_public_key_info(&p384);
    let p384 = json!({"public_key": STANDARD.encode(p384)}).to_string();
    for bad in [String::new(), "{}".to_string(), off_curve, p384] {
        let answer = rig.post(&good, bad).await;
        assert_eq!((answer.status, answer.text.as_str()), (400, ""));
    }
    let whole = body(&MeshKey::generate().unwrap());
    let padded = |len: usize| format!("{whole}{}", " ".repeat(len - whole.len()));
    assert_eq!(rig.post(&good, padded(MAX_REQUEST)).await.status, 200);
    assert_eq!(rig.post(&good, padded(MAX_REQUEST + 1)).await.status, 413);

    for method in [Method::GET, Method::PUT, Method::DELETE, Method::HEAD] {
        let answer = send(&rig.router, method, Some(&good), String::new()).await;
        assert_eq!(answer.status, 405);
        assert_eq!(answer.allow.as_deref(), Some("POST"));
    }

    // The `TokenReview` fails.
    assert_eq!(rig.refusal("boom").await, (503, one));
}

#[tokio::test]
async fn mtl_04_a_root_that_expired_after_the_last_read_does_not_sign() {
    let s = setup();
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let rig = Rig::of(s);
    let good = token("shop", "p", "a");
    let ended = root(now() - 1);
    rig.slot.set(Some(authority(&[&ended], now() - 60)));
    assert_eq!(rig.refusal(&good).await, (503, Some("30".to_string())));
}

#[tokio::test]
async fn mtl_06_a_controller_that_does_not_sign_answers_503_with_30_s() {
    let s = setup();
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let rig = Rig::of(s);
    let good = token("shop", "p", "a");
    let signs = rig.slot.get();
    rig.slot.set(None);
    assert_eq!(rig.refusal(&good).await, (503, Some("30".to_string())));
    rig.slot.set(signs);
    assert_eq!(rig.refusal(&good).await, (200, None));
}

#[tokio::test]
async fn mtl_04_over_a_limit_there_is_no_token_review() {
    // The rate of the source: a burst of 2, also for a token that is in the cache.
    let mut s = setup();
    s.api.rate = RateLimiter::new(1);
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let rig = Rig::of(s);
    let good = token("shop", "p", "a");
    let mut answers = Vec::new();
    for bad in [good.as_str(), "bad", "bad-2", good.as_str()] {
        answers.push(rig.refusal(bad).await);
    }
    let over = (429, Some("1".to_string()));
    assert_eq!(answers, [(200, None), (401, None), over.clone(), over]);
    assert_eq!(rig.reviews.lock().unwrap().len(), 2);

    // The budget of the reviews.
    let mut s = setup();
    s.api.limiter = ReviewLimiter::new((1, 1), (100, 100), 16);
    let rig = Rig::of(s);
    assert_eq!(rig.refusal("bad").await, (401, None));
    assert_eq!(rig.refusal("bad-2").await, (503, Some("1".to_string())));
    assert_eq!(rig.reviews.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mtl_04_the_route_exists_on_the_pod_listener_with_the_mesh_on_only() {
    let good = token("shop", "p", "a");
    let key = body(&MeshKey::generate().unwrap());
    let mut off = setup();
    off.api.certificates = None;
    let reviews = off.reviews.clone();
    let mut routers = vec![("off", router(Arc::new(off.api)), reviews, good.clone())];

    // The other two listeners do not have the route, also if the API has what it needs.
    let vm = setup();
    put(&vm, "shop", "p", pod("a", Some("cart"), "cart-1"));
    let mut api = vm.api;
    let Listener::Pod(reviewer) = api.listener else {
        panic!("a pod listener");
    };
    api.listener = Listener::Vm(reviewer);
    routers.push(("vm", vm::router(Arc::new(api)), vm.reviews, good));
    let mut local = setup();
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7_u8; 32]);
    local.api.listener = Listener::Local(LocalToken::parse(secret.as_bytes()).unwrap());
    let router = vm::router(Arc::new(local.api));
    routers.push(("local", router, local.reviews, secret));
    for (name, router, reviews, token) in routers {
        for method in [Method::POST, Method::GET] {
            let answer = send(&router, method, Some(&token), key.clone()).await;
            assert_eq!(answer.status, 404, "{name}");
        }
        assert_eq!(reviews.lock().unwrap().len(), NO_REVIEW, "{name}");
    }
}

#[tokio::test]
async fn mtl_57_the_pod_is_found_by_namespace_name_and_uid() {
    let mut s = setup();
    // A new controller: its first list of pods is not complete.
    s.hub = Hub::new(MeshConfig::default(), MeshMetrics::default());
    s.api.certificates.as_mut().unwrap().hub = s.hub.clone();
    let rig = Rig::of(s);
    let first = token("shop", "db-0", "first");
    let late = (503, Some("1".to_string()));
    let key = ("shop".to_string(), "db-0".to_string());
    rig.hub.feed_pods(Event::Init);
    let cached = pod("first", Some("db"), "cart-1");
    rig.hub.feed_pods(Event::InitApply(key.clone(), cached));
    assert_eq!(rig.refusal(&first).await, late, "the list is not complete");
    rig.hub.feed_pods(Event::InitDone);
    assert_eq!(rig.refusal(&first).await, (200, None));

    // A new pod with the name of the deleted pod is another pod, for each of the two tokens.
    let second = token("shop", "db-0", "second");
    assert_eq!(rig.refusal(&second).await, late, "another UID");
    rig.hub.feed_pods(Event::Delete(key.clone()));
    assert_eq!(rig.refusal(&first).await, late, "deleted");
    let new = pod("second", Some("db"), "cart-1");
    rig.hub.feed_pods(Event::Apply(key, new));
    assert_eq!(rig.refusal(&second).await, (200, None));
    assert_eq!(rig.refusal(&first).await, late, "its name is in use again");
    // Another namespace, and another name.
    assert_eq!(rig.refusal(&token("risk", "db-0", "second")).await, late);
    assert_eq!(rig.refusal(&token("shop", "db-1", "second")).await, late);
}

#[tokio::test]
async fn mtl_57_a_pod_with_no_application_is_forbidden() {
    let s = setup();
    let no = (403, None);
    for (at, mark) in [
        ("none", None),
        ("invalid", Some("Not_A_Name")),
        // The reserved name of the load generators.
        ("load", Some("mimic_load")),
    ] {
        put(&s, "shop", at, pod(at, mark, "cart-1"));
    }
    let rig = Rig::of(s);
    for name in ["none", "invalid", "load"] {
        assert_eq!(rig.refusal(&token("shop", name, name)).await, no, "{name}");
    }
}

#[tokio::test]
async fn mtl_57_a_gateway_pod_gets_the_name_of_its_deployment() {
    let mut s = setup();
    // One review for each pod is more than the burst of a source.
    s.api.limiter = ReviewLimiter::new((100, 100), (100, 100), 16);
    let gateway = |gateway: &str, owner: &str, change: &dyn Fn(&mut Pod)| {
        let mut pod = pod("g", None, owner);
        pod.gateway = Some(gateway.to_string());
        change(&mut pod);
        pod
    };
    let long = "g".repeat(63);
    let of_long = format!("{}-7d9f", objects::name(&long));
    let same = |_: &mut Pod| {};
    put(&s, "shop", "web", gateway("web", "web-mimic-7d9f", &same));
    put(&s, "shop", "long", gateway(&long, &of_long, &same));
    // The owner is a Deployment that is not the one of the Gateway.
    put(&s, "shop", "other", gateway("web", "web-7d9f", &same));
    put(&s, "shop", "api", gateway("web", "api-mimic-7d9f", &same));
    put(&s, "shop", "lost", {
        gateway("web", "web-mimic-7d9f", &|pod| pod.owner = None)
    });
    put(&s, "shop", "set", {
        let set = json!({"namespace": "shop", "name": "set", "uid": "g",
            "labels": {"pod-template-hash": "7d9f", "mimic.platform.io/gateway": "web"},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "StatefulSet", "uid": "r",
                                 "name": "web-mimic-7d9f", "controller": true}]});
        Pod::of(set)
    });
    put(&s, "shop", "hash", {
        gateway("web", "web-mimic-7d9f", &|pod| pod.template_hash = None)
    });
    put(&s, "shop", "plain", {
        gateway("web", "web-mimic-7d9f", &|pod| pod.gateway = None)
    });
    // An invalid mark is no mark, and so is each mark in a namespace that the webhook excludes.
    for (namespace, mark) in [("shop", "Not_A_Name"), ("mimic-system", "pay")] {
        let marked = json!({"namespace": namespace, "name": "marked", "uid": "g",
            "labels": {"pod-template-hash": "7d9f", "mimic.platform.io/gateway": "web"},
            "annotations": {"mimic.platform.io/mesh-application": mark},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "uid": "r",
                                 "name": "web-mimic-7d9f", "controller": true}]});
        put(&s, namespace, "marked", Pod::of(marked));
    }
    put(&s, "risk", "web", gateway("web", "web-mimic-7d9f", &same));
    let rig = Rig::of(s);
    for (namespace, name, application) in [
        ("shop", "web", "web-mimic".to_string()),
        ("shop", "marked", "web-mimic".to_string()),
        ("mimic-system", "marked", "web-mimic".to_string()),
        ("shop", "long", objects::name(&long)),
    ] {
        let want = format!("spiffe://mesh.example/ns/{namespace}/app/{application}");
        assert_eq!(rig.identity(&token(namespace, name, "g")).await, want);
    }
    for name in ["other", "api", "lost", "set", "hash", "plain"] {
        let token = token("shop", name, "g");
        assert_eq!(rig.refusal(&token).await, (403, None), "{name}");
    }
    // `risk` is not in `MIMIC_GATEWAY_NAMESPACES`.
    let token = token("risk", "web", "g");
    assert_eq!(rig.refusal(&token).await, (403, None));
}

#[tokio::test]
async fn mtl_46_each_answer_has_one_line_and_one_count() {
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let mut s = setup();
    s.api.rate = RateLimiter::new(4);
    put(&s, "shop", "p", pod("a", Some("cart"), "cart-1"));
    put(&s, "shop", "none", pod("a", None, "cart-1"));
    let rig = Rig::of(s);
    // Each series exists before the first answer, and no answer makes another one.
    let counts = || {
        let text = rig.metrics.encode();
        let series = text.lines().filter_map(|line| {
            let line = line.strip_prefix("mimic_mesh_certificates_total{result=\"")?;
            let (result, count) = line.split_once("\"} ")?;
            Some((result.to_string(), count.parse::<u64>().unwrap()))
        });
        series.collect::<BTreeMap<_, _>>()
    };
    let results = [
        ("ok", 1),
        ("invalid", 2),
        ("unauthorized", 1),
        ("forbidden", 1),
        ("unavailable", 3),
        ("rate_limited", 1),
    ];
    let expected = results.map(|(result, n)| (result.to_string(), n));
    assert_eq!(counts(), expected.clone().map(|(name, _)| (name, 0)).into());
    let good = token("shop", "p", "a");
    assert_eq!(rig.refusal(&good).await.0, 200);
    let empty = String::new();
    assert_eq!(rig.post(&good, "{}".to_string()).await.status, 400);
    let large = "x".repeat(MAX_REQUEST + 1);
    assert_eq!(rig.post(&good, large).await.status, 413);
    assert_eq!(rig.post("bad", empty.clone()).await.status, 401);
    assert_eq!(rig.refusal(&token("shop", "none", "a")).await.0, 403);
    assert_eq!(rig.refusal(&token("shop", "p", "b")).await.0, 503);
    rig.slot.set(None);
    assert_eq!(rig.refusal(&good).await.0, 503);
    rig.slot
        .set(Some(authority(&[&root(now() - 1)], now() - 60)));
    assert_eq!(rig.refusal(&good).await.0, 503);
    assert_eq!(rig.refusal(&good).await.0, 429);

    let raw = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let mut got = Vec::new();
    for line in raw.lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        assert_eq!(line["target"], "sidecar_api", "no other line");
        assert_eq!(line["endpoint"], URI);
        assert_eq!(line.get("deployment"), None);
        let part = |name: &str| line[name].as_str().unwrap_or("-").to_string();
        got.push(
            [
                "level",
                "namespace",
                "pod",
                "application",
                "result",
                "reason",
                "error",
            ]
            .map(part)
            .join(" "),
        );
    }
    let want = [
        "INFO shop p cart ok - -",
        "INFO shop p - invalid malformed -",
        "INFO shop p - too_large - -",
        "INFO   - unauthenticated - -",
        "INFO shop none - forbidden - -",
        "INFO shop p - unavailable - the pod is not in the pod cache",
        "INFO shop p cart unavailable - the mesh authority is not ready",
        "INFO shop p cart unavailable - ca.crt expired",
        "DEBUG   - rate_limited - -",
    ];
    // The filter of the test can leave out DEBUG.
    assert_eq!(got[..got.len().min(8)], want[..8]);
    assert!(got.len() == 8 || got[8..] == want[8..], "{got:?}");

    assert_eq!(counts(), expected.into());
    let text = rig.metrics.encode();
    let requests =
        format!("mimic_sidecar_api_requests_total{{endpoint=\"{URI}\",result=\"ok\"}} 1");
    assert!(text.lines().any(|l| l == requests));
}

/// Each value in Valkey, with its key. Other tests write there at the same time.
async fn stored() -> String {
    let client = redis::Client::open(valkey_url().as_str()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg("*")
        .query_async(&mut conn)
        .await
        .unwrap();
    let mut text = keys.join("\n");
    for key in keys {
        for read in [
            &["GET"][..],
            &["HGETALL"],
            &["SMEMBERS"],
            &["ZRANGE", "0", "-1"],
            &["LRANGE", "0", "-1"],
        ] {
            let mut command = redis::cmd(read[0]);
            command.arg(&key).arg(&read[1..]);
            // An error is another type, or a key that ended.
            if let Ok(value) = command.query_async::<redis::Value>(&mut conn).await {
                let mut flat: Vec<Vec<u8>> = Vec::new();
                flatten(value, &mut flat);
                for part in flat {
                    text += &String::from_utf8_lossy(&part);
                    text.push('\n');
                }
                break;
            }
        }
    }
    text
}

fn flatten(value: redis::Value, into: &mut Vec<Vec<u8>>) {
    match value {
        redis::Value::BulkString(bytes) => into.push(bytes),
        redis::Value::Array(items) | redis::Value::Set(items) => {
            items.into_iter().for_each(|item| flatten(item, into));
        }
        redis::Value::Map(items) => items.into_iter().for_each(|(key, value)| {
            flatten(key, into);
            flatten(value, into);
        }),
        _ => {}
    }
}

#[tokio::test]
async fn mtl_13_no_secret_and_no_certificate_leaves_the_answer() {
    const CANARY: &str = "canary-token-c41b77e0";
    let (capture, _guard) = crate::webhook::tests::capture_logs();
    let mut s = setup();
    let ns = unique("shop");
    s.api.store = Store::new(
        redis::Client::open(valkey_url().as_str()).unwrap(),
        StoreConfig {
            ttl: Duration::from_secs(600),
            limits: mimic_core::discovery::report::Limits {
                max_literals: 32,
                max_endpoints: 256,
                max_authorities: 64,
                sample_budget: 1 << 20,
            },
            max_deployments: 50,
            max_assets: 8,
        },
        StoreMetrics::register(&mut Registry::default()),
    );
    let seed = Seed::generate(SystemTime::now());
    s.api
        .seed
        .set(Seed::from_data(Some(&seed.to_data())).unwrap());
    let own = root(now() + 100 * HOUR);
    let secret = data(&own, &[&own]);
    s.slot.set(Some(authority(&[&own], now())));
    put(&s, &ns, "cart-1-a", pod("a", Some("cart"), "cart-1"));
    put(&s, &ns, "none", pod("a", None, "cart-1"));
    let (store, hub) = (s.api.store.clone(), s.hub.clone());
    let rig = Rig::of(s);

    // A report with the same token: the store works, and holds something of this namespace.
    let good = token(&ns, "cart-1-a", "a") + "|" + CANARY;
    let report = json!({"session": "0123456789abcdef0123456789abcdef", "sequence": 1,
        "report": serde_json::from_str::<Value>(&Report::new(None).to_json().unwrap()).unwrap()});
    let push = report.to_string();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/workloads/cart/report")
        .header(
            "authorization",
            format!("Bearer {}", token(&ns, "cart-7d9f8b6c4d-x2k9p", CANARY)),
        )
        .header("content-length", push.len())
        .body(Body::from(push))
        .unwrap();
    assert_eq!(request_to(&rig.router, request).await.status, 200);

    // Requests that succeed and that fail, for each cause that the route knows.
    let key = MeshKey::generate().unwrap();
    let mut issued = Vec::new();
    for _ in 0..2 {
        let answer = rig.post(&good, body(&key)).await;
        assert_eq!(answer.status, 200);
        issued.push(Issued::of(&key, &answer.text));
    }
    let canary = json!({"public_key": CANARY}).to_string();
    for (token, body, status) in [
        (good.clone(), canary.clone(), 400),
        (good.clone(), json!({ CANARY: 1 }).to_string(), 400),
        (good.clone(), CANARY.repeat(300), 413),
        (format!("bad-{CANARY}"), canary.clone(), 401),
        (token(&ns, "none", "a") + "|" + CANARY, body(&key), 403),
        (token(&ns, "gone", "a") + "|" + CANARY, body(&key), 503),
    ] {
        let answer = rig.post(&token, body).await;
        assert_eq!((answer.status, answer.text.as_str()), (status, ""));
    }
    rig.slot
        .set(Some(authority(&[&root(now() - 1)], now() - 60)));
    assert_eq!(rig.refusal(&good).await.0, 503);
    rig.slot.set(None);
    assert_eq!(rig.refusal(&good).await.0, 503);

    let logs = capture.0.lock().unwrap().clone();
    let logs = String::from_utf8(logs).unwrap();
    let mut texts = vec![logs, rig.metrics.encode(), stored().await];
    assert!(texts[2].contains(&ns), "the report is in Valkey");
    let ui = crate::ui::router_full(
        store,
        crate::ui::UiMetrics::register(&mut Registry::default()),
        crate::resources::ResourceCache::new(),
        Some(hub),
        4 << 20,
        None,
    );
    let peer = axum::extract::ConnectInfo("127.0.0.1:1".parse::<std::net::SocketAddr>().unwrap());
    for path in [
        "/v1/workloads".to_string(),
        "/v1/resources".to_string(),
        "/v1/features".to_string(),
        "/v1/map".to_string(),
        format!("/v1/workloads/{ns}/cart"),
        format!("/v1/workloads/{ns}/cart/report"),
        format!("/v1/workloads/{ns}/cart/resources"),
    ] {
        let request = Request::builder()
            .uri(&path)
            .header("host", "localhost")
            .extension(peer)
            .body(Body::empty())
            .unwrap();
        let answer = request_to(&ui, request).await;
        assert_eq!(answer.status, 200, "{path}");
        texts.push(answer.text);
    }
    let seed = &seed.to_data()["seed"].0;
    let mut canaries = vec![CANARY.to_string(), STANDARD.encode(seed)];
    canaries.push(STANDARD.encode(key.public_key()));
    // One line of the PEM is a secret, or a part of a certificate that no other text has.
    let key_pem = String::from_utf8(secret["ca.key"].0.clone()).unwrap();
    for pem in [&key_pem, &issued[0].leaf, &issued[1].leaf, &issued[0].roots] {
        canaries.extend(pem.lines().filter(|l| l.len() == 64).map(str::to_string));
    }
    assert!(canaries.len() > 20);
    for text in &texts {
        for canary in &canaries {
            assert!(!text.contains(canary), "a canary left the answer");
        }
        assert!(!text.contains("BEGIN"), "a PEM left the answer");
    }
}
