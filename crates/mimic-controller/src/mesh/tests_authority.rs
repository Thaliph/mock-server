//! MTL-05, MTL-06 and the part of MTL-46 for the authority: the two Secrets of the mesh authority
//! on the fake API server of `crate::secrets::tests`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use mimic_core::mesh::identity::Identity;
use mimic_mesh_tls::{Credentials, MeshKey};
use prometheus_client::registry::Registry;
use serde_json::{Value, json};

use super::authority::{
    Authority, AuthorityConfig, AuthorityMetrics, AuthoritySlot, Keeper, RECORD, State, manage,
};
use super::tests_authority_form::{Pki, data};
use crate::secrets::tests::{CA, Cluster, Data, Fault, SEED, assert_no_key, raw};
use crate::tls_ca::{self, Seed, SeedMetrics, SeedSlot, TlsCaConfig};
use crate::webhook::tests::{Capture, capture_logs};

const MINUTE: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(2);

pub(super) fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

impl Cluster {
    fn keeper(&self) -> Keeper {
        Keeper::new(
            self.client(),
            config(),
            Arc::default(),
            AuthorityMetrics::register(&mut Registry::default()),
        )
    }

    /// A replica that signs with the authority `pki` of the Secret and of the record.
    async fn signing(pki: &Pki) -> (Cluster, Keeper) {
        let cluster = Cluster::with(data(pki, &[pki]), Some(&pki.sha256()));
        let mut keeper = cluster.keeper();
        assert_eq!(keeper.pass(now()).await, MINUTE);
        assert_eq!(state(&keeper), Ok(pki.sha256()[..16].to_string()));
        cluster.seen();
        (cluster, keeper)
    }
}

fn config() -> AuthorityConfig {
    AuthorityConfig {
        namespace: "mimic-system".into(),
        secret: CA.into(),
        record: SEED.into(),
    }
}

/// The signing root, or the reason why the controller does not sign. The two gauges agree, and
/// the certificate route has the authority only while the controller signs.
fn state(keeper: &Keeper) -> Result<String, &'static str> {
    let served = keeper.slot.get().map(|a| a.short_root().to_string());
    let gauges = (keeper.metrics.ready.get(), keeper.metrics.expiry.get());
    match &keeper.state {
        State::Signs(authority) => {
            assert_eq!(gauges, (1, authority.not_after() as i64));
            assert_eq!(served.as_deref(), Some(authority.short_root()));
            Ok(authority.short_root().to_string())
        }
        State::Stopped(reason) => {
            assert_eq!((gauges, served), ((0, 0), None));
            Err(reason.label())
        }
        State::Starting => {
            assert_eq!(served, None);
            Err("no pass")
        }
    }
}

/// The authority that the certificate route uses.
fn signer(keeper: &Keeper) -> Arc<Authority> {
    keeper.slot.get().expect("the controller signs")
}

/// A sidecar accepts a certificate of `authority` with the trusted `roots`.
pub(super) fn assert_signs(authority: &Authority, roots: &str) {
    const ID: &str = "spiffe://cluster.local/ns/shop/app/cart";
    let key = MeshKey::generate().unwrap();
    let identity = Identity::parse(ID).unwrap();
    let leaf = authority.sign(key.public_key(), &identity, now()).unwrap();
    let seconds = now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    match Credentials::accept(&key, &leaf.pem(), roots, seconds) {
        Ok(own) => assert_eq!(own.identity().to_string(), ID),
        Err(refusal) => panic!("the sidecar refuses the certificate: {refusal}"),
    }
}

fn text(data: &Data, key: &str) -> String {
    String::from_utf8(data[key].0.clone()).unwrap()
}

/// The lines about the authority: the level, the message, and the reason or the root.
fn lines(capture: &Capture) -> Vec<(String, String, String)> {
    raw(capture)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|v| {
            v["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("mesh authority"))
        })
        .map(|v| {
            // MTL-46: only the fields of the spec.
            let fields: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
            let expected: &[&str] = match v["message"].as_str().unwrap() {
                "mesh authority created" | "mesh authority loaded" => &["root"],
                "mesh authority not ready" => &["error", "reason"],
                "mesh authority not read" => &["error"],
                other => panic!("the line {other:?} is not in the spec"),
            };
            let common = ["level", "message", "target", "timestamp"];
            let extra: Vec<_> = fields
                .iter()
                .filter(|f| !common.contains(&f.as_str()))
                .collect();
            assert_eq!(extra, expected, "{v}");
            let detail = if v["root"].is_string() {
                &v["root"]
            } else {
                &v["reason"]
            };
            (
                v["level"].as_str().unwrap().to_string(),
                v["message"].as_str().unwrap()["mesh authority ".len()..].to_string(),
                detail.as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn line(level: &str, message: &str, detail: &str) -> (String, String, String) {
    (level.into(), message.into(), detail.into())
}

#[tokio::test]
async fn mtl_05_two_replicas_that_start_together_share_one_authority() {
    let (capture, _guard) = capture_logs();
    let cluster = Cluster::new();
    let seed = Seed::generate(now()).to_data();
    cluster.lock().secrets.get_mut(SEED).unwrap().data = Some(seed.clone());
    let (mut a, mut b) = (cluster.keeper(), cluster.keeper());
    assert_eq!(tokio::join!(a.pass(now()), b.pass(now())), (MINUTE, MINUTE));

    // The two created an authority, and one write of the Secret won.
    let seen = cluster.seen();
    let creations = seen.iter().filter(|r| *r == "PUT mimic-mesh-ca").count();
    assert_eq!(creations, 2, "{seen:?}");
    assert!(cluster.lock().conflicts >= 1);
    let root = state(&a).unwrap();
    assert_eq!(state(&b).unwrap(), root);
    let ca = cluster.ca();
    assert_eq!(
        ca.keys().collect::<Vec<_>>(),
        ["ca.crt", "ca.key", "roots.pem"]
    );
    assert_eq!(ca["ca.crt"], ca["roots.pem"]);
    for keeper in [&a, &b] {
        assert_signs(&signer(keeper), &text(&ca, "roots.pem"));
    }
    let record = cluster.record().unwrap();
    assert_eq!((record.len(), &record[..16]), (64, root.as_str()));
    assert_eq!(cluster.seed(), Some(seed));

    // One creation in the log, of the replica that won.
    let lines = lines(&capture);
    let created = line("INFO", "created", &root);
    let loaded = line("INFO", "loaded", &root);
    assert_eq!(lines.iter().filter(|l| **l == created).count(), 1);
    assert_eq!(lines.iter().filter(|l| **l == loaded).count(), 2);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_no_key(&raw(&capture), &ca);
}

#[tokio::test]
async fn mtl_05_the_secret_is_written_then_read_back_then_recorded() {
    let cluster = Cluster::new();
    let mut keeper = cluster.keeper();
    keeper.pass(now()).await;
    assert_eq!(
        cluster.seen(),
        [
            "GET mimic-mesh-ca",
            "GET mimic-tls-ca",
            "PUT mimic-mesh-ca",
            "GET mimic-mesh-ca",
            "GET mimic-tls-ca",
            "PUT mimic-tls-ca",
        ]
    );
    // Then only reads.
    let (ca, record) = (cluster.ca(), cluster.record());
    assert_eq!(keeper.pass(now()).await, MINUTE);
    assert_eq!(cluster.seen(), ["GET mimic-mesh-ca", "GET mimic-tls-ca"]);
    assert_eq!((cluster.ca(), cluster.record()), (ca, record));
}

#[tokio::test]
async fn mtl_05_a_stop_between_the_two_writes_gives_no_second_authority() {
    let (capture, _guard) = capture_logs();
    let cluster = Cluster::new();
    cluster.fault("PUT mimic-tls-ca", Fault::Status(500));
    let mut stopped = cluster.keeper();
    assert_eq!(stopped.pass(now()).await, RETRY);
    // It does not sign before the record exists.
    assert_eq!(state(&stopped), Err("unread"));
    let ca = cluster.ca();
    assert!(ca.contains_key("ca.key"));
    assert_eq!(cluster.record(), None);

    // A new process writes the record only.
    cluster.lock().faults.clear();
    cluster.seen();
    let mut next = cluster.keeper();
    assert_eq!(next.pass(now()).await, MINUTE);
    assert_eq!(
        cluster.seen(),
        ["GET mimic-mesh-ca", "GET mimic-tls-ca", "PUT mimic-tls-ca"]
    );
    assert_eq!(cluster.ca(), ca);
    let root = state(&next).unwrap();
    assert_eq!(cluster.record().unwrap()[..16], root);
    assert_eq!(
        lines(&capture),
        [
            line("INFO", "created", &root),
            line("ERROR", "not ready", "unread"),
            line("INFO", "loaded", &root),
        ]
    );
}

#[tokio::test]
async fn mtl_05_a_new_authority_is_not_used_when_it_is_not_in_the_secret() {
    let cluster = Cluster::new();
    // Another client empties the Secret after the write.
    cluster.before("PUT mimic-mesh-ca", |_| ());
    cluster.before("GET mimic-mesh-ca", |server| {
        server.put(CA, Secret::default());
    });
    let mut keeper = cluster.keeper();
    assert_eq!(keeper.pass(now()).await, RETRY);
    assert_eq!(state(&keeper), Err("unread"));
    assert!(cluster.seen().contains(&"PUT mimic-mesh-ca".to_string()));
    assert_eq!(cluster.record(), None);
}

#[tokio::test]
async fn mtl_05_a_write_that_another_client_wins_is_done_again_at_most_5_times() {
    let pki = Pki::new();
    // `conflicts` writes of another client, each one just before the write of the record.
    let pass = async |conflicts: usize| {
        let cluster = Cluster::with(data(&pki, &[&pki]), None);
        for _ in 0..conflicts {
            cluster.before("PUT mimic-tls-ca", |server| {
                let secret = server.secrets[SEED].clone();
                server.put(SEED, secret);
            });
        }
        let mut keeper = cluster.keeper();
        let wait = keeper.pass(now()).await;
        assert_eq!(cluster.lock().conflicts, conflicts);
        (wait, state(&keeper), cluster.record())
    };
    let (wait, state, record) = pass(5).await;
    assert_eq!((wait, state.is_ok()), (MINUTE, true));
    assert_eq!(record, Some(pki.sha256()));
    let (wait, state, record) = pass(6).await;
    assert_eq!((wait, state, record), (RETRY, Err("unread"), None));
}

#[tokio::test]
async fn mtl_05_a_seed_written_before_the_record_stays() {
    let cluster = Cluster::new();
    let seed = Seed::generate(now()).to_data();
    // Between the read and the write of the record.
    let written = Secret {
        data: Some(seed.clone()),
        ..Secret::default()
    };
    cluster.before("PUT mimic-tls-ca", move |server| server.put(SEED, written));
    let mut keeper = cluster.keeper();
    assert_eq!(keeper.pass(now()).await, MINUTE);
    assert_eq!(cluster.lock().conflicts, 1);
    assert_eq!(cluster.seed(), Some(seed));
    assert_eq!(cluster.record().unwrap()[..16], state(&keeper).unwrap());
}

#[tokio::test(start_paused = true)]
async fn mtl_05_a_new_seed_keeps_the_record() {
    let cluster = Cluster::new();
    let record = "0a".repeat(32);
    // Between the read and the write of the seed.
    let mut written = Secret::default();
    written.metadata.annotations = Some(BTreeMap::from([(RECORD.to_string(), record.clone())]));
    cluster.before("PUT mimic-tls-ca", move |server| server.put(SEED, written));
    let slot = Arc::new(SeedSlot::new());
    tokio::spawn(tls_ca::manage(
        cluster.client(),
        TlsCaConfig {
            namespace: "mimic-system".into(),
            secret: SEED.into(),
        },
        slot.clone(),
        SeedMetrics::register(&mut Registry::default()),
    ));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(cluster.lock().conflicts, 1);
    let first = cluster.seed();
    assert!(slot.is_loaded() && Seed::from_data(first.as_ref()).is_some());
    assert_eq!(cluster.record(), Some(record.clone()));

    // Also when it replaces a seed that is not valid.
    let mut broken = cluster.lock().secrets[SEED].clone();
    broken.data = Some(BTreeMap::from([("seed".into(), ByteString(vec![1; 3]))]));
    cluster.lock().put(SEED, broken);
    tokio::time::sleep(MINUTE).await;
    let second = cluster.seed();
    assert!(Seed::from_data(second.as_ref()).is_some());
    assert_ne!(second, first);
    assert_eq!(cluster.record(), Some(record));
}

#[tokio::test(start_paused = true)]
async fn mtl_06_a_panic_stops_the_signature_and_the_controller_tries_again() {
    let (capture, _guard) = capture_logs();
    let metrics = AuthorityMetrics::register(&mut Registry::default());
    let (ready, expiry) = (metrics.ready.clone(), metrics.expiry.clone());
    let slot = Arc::new(AuthoritySlot::default());
    let cluster = Cluster::new();
    tokio::spawn(manage(cluster.client(), config(), slot.clone(), metrics));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(ready.get(), 1);
    let (ca, record) = (cluster.ca(), cluster.record());
    let root = record.clone().unwrap()[..16].to_string();

    cluster.fault("GET mimic-mesh-ca", Fault::Panic);
    cluster.seen();
    tokio::time::sleep(MINUTE + Duration::from_secs(4)).await;
    assert_eq!((ready.get(), expiry.get()), (0, 0));
    // One pass at 60 s, then one each 2 s.
    assert_eq!(cluster.seen(), ["GET mimic-mesh-ca"; 3]);

    cluster.lock().faults.clear();
    tokio::time::sleep(RETRY).await;
    assert_eq!(ready.get(), 1);
    assert_eq!((cluster.ca(), cluster.record()), (ca.clone(), record));
    // One ERROR line for the streak.
    assert_eq!(
        lines(&capture),
        [
            line("INFO", "created", &root),
            line("INFO", "loaded", &root),
            line("ERROR", "not ready", "unread"),
            line("INFO", "loaded", &root),
        ]
    );
    assert_no_key(&raw(&capture), &ca);
}

/// The Secrets that stop the signature, with their reason: the data of the Secret (`None`: the
/// Secret does not exist), and whether the record is present.
fn stops(own: &Pki) -> Vec<(&'static str, Option<Data>, bool, &'static str)> {
    let other = Pki::new();
    let expired = Pki::with(|params| params.not_after = super::tests_authority_form::at(now()));
    let mut wrong_key = data(own, &[own]);
    wrong_key.insert("ca.key".into(), data(&other, &[&other])["ca.key"].clone());
    vec![
        ("absent", None, true, "missing"),
        ("absent, no record", None, false, "missing"),
        ("no data", Some(BTreeMap::new()), true, "missing"),
        ("another key", Some(wrong_key), true, "invalid"),
        (
            "not in roots.pem",
            Some(data(own, &[&other])),
            true,
            "invalid",
        ),
        (
            "expired",
            Some(data(&expired, &[&expired, own])),
            true,
            "invalid",
        ),
        (
            "an empty ca.crt",
            Some(BTreeMap::from([("ca.crt".into(), ByteString::default())])),
            false,
            "invalid",
        ),
        (
            "another authority",
            Some(data(&other, &[&other])),
            true,
            "unknown_root",
        ),
    ]
}

#[tokio::test]
async fn mtl_06_a_lost_or_wrong_secret_stops_the_signature_and_is_never_replaced() {
    let own = Pki::new();
    let root = own.sha256()[..16].to_string();
    let count = stops(&own).len();
    for index in 0..count {
        let (name, ca, record, reason) = stops(&own).remove(index);
        let (cluster, mut running) = Cluster::signing(&own).await;
        let (capture, _guard) = capture_logs();
        match ca.clone() {
            Some(data) => cluster.set_ca(data),
            None => drop(cluster.lock().secrets.remove(CA)),
        }
        if !record {
            cluster.set_record(None);
        }
        let record = cluster.record();
        let mut started = cluster.keeper();
        for keeper in [&mut running, &mut started] {
            // One line for the streak.
            for _ in 0..3 {
                assert_eq!(keeper.pass(now()).await, MINUTE, "{name}");
                assert_eq!(state(keeper), Err(reason), "{name}");
            }
        }
        let not_ready = line("ERROR", "not ready", reason);
        assert_eq!(lines(&capture), [not_ready.clone(), not_ready], "{name}");
        assert_no_key(&raw(&capture), &data(&own, &[&own]));

        // The controller wrote nothing.
        assert!(
            cluster.seen().iter().all(|r| r.starts_with("GET ")),
            "{name}"
        );
        assert_eq!(cluster.record(), record, "{name}");
        assert_eq!(
            cluster
                .lock()
                .secrets
                .get(CA)
                .map(|s| s.data.clone().unwrap()),
            ca,
            "{name}"
        );

        // The first Secret is back: the first root signs again, with one line.
        if ca.is_none() {
            cluster.lock().put(CA, Secret::default());
        }
        cluster.set_ca(data(&own, &[&own]));
        assert_eq!(running.pass(now()).await, MINUTE, "{name}");
        assert_eq!(state(&running), Ok(root.clone()), "{name}");
        assert_signs(&signer(&running), &own.pem);
        assert_eq!(lines(&capture)[2..], [line("INFO", "loaded", &root)]);
    }
}

#[tokio::test]
async fn mtl_06_a_new_reason_starts_a_new_streak() {
    let (capture, _guard) = capture_logs();
    let (own, other) = (Pki::new(), Pki::new());
    let cluster = Cluster::with(BTreeMap::new(), Some(&own.sha256()));
    let mut keeper = cluster.keeper();
    keeper.pass(now()).await;
    cluster.set_ca(data(&other, &[&other]));
    keeper.pass(now()).await;
    keeper.pass(now()).await;
    assert_eq!(
        lines(&capture),
        [
            line("ERROR", "not ready", "missing"),
            line("ERROR", "not ready", "unknown_root"),
        ]
    );
}

#[tokio::test]
async fn mtl_06_another_replica_that_writes_between_the_two_reads_gives_no_error() {
    let (capture, _guard) = capture_logs();
    let pki = Pki::new();
    let cluster = Cluster::new();
    // The Secret is read with no data. Then another replica creates the authority.
    let (new, record) = (data(&pki, &[&pki]), pki.sha256());
    cluster.before("GET mimic-tls-ca", move |server| {
        let mut ca = server.secrets[CA].clone();
        ca.data = Some(new);
        server.put(CA, ca);
        let mut seed = server.secrets[SEED].clone();
        seed.metadata.annotations = Some(BTreeMap::from([(RECORD.to_string(), record)]));
        server.put(SEED, seed);
    });
    let mut keeper = cluster.keeper();
    assert_eq!(keeper.pass(now()).await, MINUTE);
    let root = pki.sha256()[..16].to_string();
    assert_eq!(state(&keeper), Ok(root.clone()));
    assert_eq!(lines(&capture), [line("INFO", "loaded", &root)]);
}

#[tokio::test(start_paused = true)]
async fn mtl_06_a_failed_read_keeps_the_state_and_creates_nothing() {
    let own = Pki::new();
    let root = own.sha256()[..16].to_string();
    let requests = ["GET mimic-mesh-ca", "GET mimic-tls-ca"];
    // `kube` logs an answer that does not parse: this one holds the key.
    let key = text(&data(&own, &[&own]), "ca.key");
    let body = json!({"apiVersion": "v1", "kind": "Secret", "data": {"ca.key": key}});
    let faults = [
        Fault::Status(403),
        Fault::Status(500),
        Fault::Hang,
        Fault::Body(body.to_string()),
        Fault::Body("no JSON".into()),
    ];
    for (request, fault) in requests
        .iter()
        .flat_map(|r| faults.iter().map(move |f| (*r, f.clone())))
    {
        let (cluster, mut running) = Cluster::signing(&own).await;
        let (capture, _guard) = capture_logs();
        cluster.fault(request, fault);
        let started_at = tokio::time::Instant::now();
        for _ in 0..3 {
            assert_eq!(running.pass(now()).await, RETRY, "{request}");
            assert_eq!(state(&running), Ok(root.clone()), "{request}");
        }
        assert!(started_at.elapsed() <= Duration::from_secs(31), "{request}");
        // Also with a Secret that has no data and with no record: this is not a first install.
        cluster.set_ca(BTreeMap::new());
        cluster.set_record(None);
        let mut started = cluster.keeper();
        for _ in 0..3 {
            assert_eq!(started.pass(now()).await, RETRY, "{request}");
            assert_eq!(state(&started), Err("unread"), "{request}");
        }
        assert_eq!(
            lines(&capture),
            [
                line("WARN", "not read", ""),
                line("ERROR", "not ready", "unread"),
            ],
            "{request}"
        );
        assert_no_key(&raw(&capture), &data(&own, &[&own]));
        assert!(cluster.seen().iter().all(|r| r.starts_with("GET ")));

        // The end of the failure: a new streak has a new line.
        cluster.set_ca(data(&own, &[&own]));
        cluster.lock().faults.clear();
        assert_eq!(running.pass(now()).await, MINUTE);
        cluster.fault(request, Fault::Status(500));
        assert_eq!(running.pass(now()).await, RETRY);
        assert_eq!(lines(&capture)[2..], [line("WARN", "not read", "")]);
    }
}

#[tokio::test]
async fn mtl_06_without_the_secret_of_the_seed_the_state_stays() {
    let own = Pki::new();
    let (cluster, mut running) = Cluster::signing(&own).await;
    cluster.lock().secrets.remove(SEED);
    assert_eq!(running.pass(now()).await, RETRY);
    assert!(state(&running).is_ok());
    for ca in [data(&own, &[&own]), BTreeMap::new()] {
        cluster.set_ca(ca.clone());
        let mut started = cluster.keeper();
        assert_eq!(started.pass(now()).await, RETRY);
        assert_eq!(state(&started), Err("unread"));
        assert_eq!(cluster.ca(), ca);
    }
    assert!(cluster.seen().iter().all(|r| r.starts_with("GET ")));
}

#[tokio::test]
async fn mtl_06_a_signing_root_that_expires_during_a_failure_stops_the_signature() {
    let (capture, _guard) = capture_logs();
    let end = now() + Duration::from_secs(90);
    let own = Pki::with(|params| params.not_after = super::tests_authority_form::at(end));
    let (cluster, mut keeper) = Cluster::signing(&own).await;
    cluster.fault("GET mimic-mesh-ca", Fault::Status(500));
    assert_eq!(keeper.pass(end - Duration::from_secs(1)).await, RETRY);
    assert!(state(&keeper).is_ok());
    for _ in 0..2 {
        assert_eq!(keeper.pass(end).await, RETRY);
        assert_eq!(state(&keeper), Err("invalid"));
    }
    assert_eq!(
        lines(&capture)[1..],
        [
            line("WARN", "not read", ""),
            line("ERROR", "not ready", "invalid"),
        ]
    );
}

#[tokio::test]
async fn mtl_06_a_change_of_the_authority_updates_the_record_at_each_phase() {
    let (capture, _guard) = capture_logs();
    let (old, new) = (Pki::new(), Pki::new());
    let (cluster, mut keeper) = Cluster::signing(&old).await;
    let both = {
        let mut both = [old.sha256(), new.sha256()];
        both.sort();
        both.join(",")
    };
    for (ca, record, root) in [
        (data(&old, &[&old, &new]), &both, &old),
        (data(&new, &[&old, &new]), &both, &new),
        (data(&new, &[&new]), &new.sha256(), &new),
    ] {
        cluster.set_ca(ca.clone());
        cluster.seen();
        assert_eq!(keeper.pass(now()).await, MINUTE);
        assert_eq!(cluster.record().as_ref(), Some(record));
        assert_eq!(state(&keeper), Ok(root.sha256()[..16].to_string()));
        assert_signs(&signer(&keeper), &text(&ca, "roots.pem"));
        assert_eq!(cluster.ca(), ca);
        assert!(!cluster.seen().contains(&"PUT mimic-mesh-ca".to_string()));
    }
    // One line at the start and one for each change, also when only the trusted roots change.
    let (old, new) = (&old.sha256()[..16], &new.sha256()[..16]);
    let roots = [old, old, new, new].map(|root| line("INFO", "loaded", root));
    assert_eq!(lines(&capture), roots);
}

#[tokio::test]
async fn mtl_06_a_record_with_another_text_is_a_record() {
    let own = Pki::new();
    for record in ["", "junk", &own.sha256().to_uppercase()] {
        for (ca, reason) in [
            (BTreeMap::new(), "missing"),
            (data(&own, &[&own]), "unknown_root"),
        ] {
            let cluster = Cluster::with(ca, Some(record));
            let mut keeper = cluster.keeper();
            assert_eq!(keeper.pass(now()).await, MINUTE);
            assert_eq!(state(&keeper), Err(reason), "{record:?}");
            assert_eq!(cluster.record().as_deref(), Some(record));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mtl_06_each_60_s_the_controller_reads_the_secret_again() {
    let mut registry = Registry::default();
    let metrics = AuthorityMetrics::register(&mut registry);
    let ready = metrics.ready.clone();
    let slot = Arc::new(AuthoritySlot::default());
    let cluster = Cluster::new();
    tokio::spawn(manage(cluster.client(), config(), slot.clone(), metrics));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(ready.get(), 1);
    let ca = cluster.ca();
    cluster.set_ca(BTreeMap::new());
    tokio::time::sleep(MINUTE).await;
    assert_eq!(ready.get(), 0);
    cluster.set_ca(ca.clone());
    tokio::time::sleep(MINUTE).await;
    assert_eq!(ready.get(), 1);

    // MTL-46: the two metrics, with no label and with no key.
    let mut text = String::new();
    prometheus_client::encoding::text::encode(&mut text, &registry).unwrap();
    let samples: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    let answers = [
        "forbidden",
        "invalid",
        "ok",
        "rate_limited",
        "unauthorized",
        "unavailable",
    ]
    .map(|result| format!("mesh_certificates_total{{result=\"{result}\"}}"));
    let mut samples = samples;
    samples.sort_unstable();
    let gauges = ["mesh_ca_expiry_timestamp_seconds", "mesh_ca_ready"];
    let answers = answers.iter().map(String::as_str);
    assert_eq!(
        samples,
        gauges.into_iter().chain(answers).collect::<Vec<_>>()
    );
    assert_no_key(&text, &ca);
}
