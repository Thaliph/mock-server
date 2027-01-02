//! GW-111, GW-112, GW-126 unit tests for `gateway::certs`.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{Arc, Mutex};

use mimic_runtime::metrics::Metrics;
use rcgen::{
    CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_ED25519,
};

use super::certs::{CertStore, MAX_CERT_BYTES};
use super::config::GatewayConfig;

#[derive(Clone, Default)]
struct LogSink(Arc<Mutex<Vec<String>>>);

impl LogSink {
    fn text(&self) -> String {
        self.0.lock().unwrap().join("\n")
    }
}

struct FieldVisitor(Vec<(String, String)>);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .push((field.name().to_string(), format!("{value:?}")));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push((field.name().to_string(), value.to_string()));
    }
}

impl tracing::Subscriber for LogSink {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        *meta.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = FieldVisitor(Vec::new());
        event.record(&mut visitor);
        let level = event.metadata().level().as_str();
        let fields: serde_json::Map<String, serde_json::Value> = visitor
            .0
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        let line = serde_json::json!({"level": level, "fields": fields}).to_string();
        self.0.lock().unwrap().push(line);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

fn gen_ecdsa_pair(san: &str) -> (String, String) {
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = CertificateParams::new(vec![san.into()])
        .unwrap()
        .self_signed(&kp)
        .unwrap();
    (cert.pem(), kp.serialize_pem())
}

fn store_at(dir: &Path) -> (CertStore, Metrics) {
    let cfg = GatewayConfig {
        cert_dir: dir.to_path_buf(),
        ..GatewayConfig::default()
    };
    let mut metrics = Metrics::new("gateway", "test");
    let store = CertStore::new(&cfg);
    store.register(&mut metrics);
    (store, metrics)
}

fn write_kubelet_version(secret_dir: &Path, ver: &str, crt_pem: &str, prv_pem: Option<&str>) {
    let vdir = secret_dir.join(ver);
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("tls.crt"), crt_pem).unwrap();
    if let Some(prv) = prv_pem {
        fs::write(vdir.join("tls.key"), prv).unwrap();
    }
}

fn set_dot_data(secret_dir: &Path, ver: &str) {
    let tmp = secret_dir.join("..data_tmp");
    let _ = fs::remove_file(&tmp);
    symlink(ver, &tmp).unwrap();
    fs::rename(&tmp, secret_dir.join("..data")).unwrap();
    for file in ["tls.crt", "tls.key"] {
        let link = secret_dir.join(file);
        if !link.exists() && fs::symlink_metadata(&link).is_err() {
            let _ = symlink(format!("..data/{file}"), &link);
        }
    }
}

fn ed448_pkcs8_pem() -> String {
    use base64::Engine;
    // RFC 8410 ASN.1 DER PrivateKeyInfo for OID 1.3.101.113 (Ed448).
    let mut der = vec![
        0x30, 0x47, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x71, 0x04, 0x3b, 0x04,
        0x39,
    ];
    der.extend_from_slice(&[0x42; 57]);
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN PRIVATE KEY-----\n{b64}\n-----END PRIVATE KEY-----\n")
}

#[test]
fn gw_126_dot_data_swap_between_reads_gives_consistent_pair_without_warn() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("a-tls");
    let (crt1, prv1) = gen_ecdsa_pair("p1.example");
    let (crt2, prv2) = gen_ecdsa_pair("p2.example");
    write_kubelet_version(&sdir, "..v1", &crt1, Some(&prv1));
    write_kubelet_version(&sdir, "..v2", &crt2, Some(&prv2));
    set_dot_data(&sdir, "..v1");

    let sink = LogSink::default();
    let _guard = tracing::subscriber::set_default(sink.clone());
    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["a-tls".to_string()]));

    let mut swapped = false;
    store.poll_with_hook(&mut |version_path| {
        if !swapped && version_path.ends_with("..v1") {
            swapped = true;
            set_dot_data(&sdir, "..v2");
            let _ = fs::remove_dir_all(sdir.join("..v1"));
        }
    });

    assert!(swapped);
    let loaded = store.get("a-tls").expect("retried and loaded P2");
    assert_eq!(store.counts()["loaded"], 1);
    assert_eq!(store.counts()["stale"], 0);
    assert!(!loaded.cert.is_empty());
    let logs = sink.text();
    assert!(!logs.contains("WARN"));
    assert!(logs.contains("gateway certificate loaded"));
}

#[test]
fn gw_126_three_consecutive_swaps_keep_state_and_write_no_line_then_quiet_poll_loads() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("a-tls");
    let (crt1, prv1) = gen_ecdsa_pair("p1.example");
    let (crt2, prv2) = gen_ecdsa_pair("p2.example");
    write_kubelet_version(&sdir, "..v1", &crt1, Some(&prv1));
    write_kubelet_version(&sdir, "..v2", &crt2, Some(&prv2));
    set_dot_data(&sdir, "..v1");

    let sink = LogSink::default();
    let _guard = tracing::subscriber::set_default(sink.clone());
    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["a-tls".to_string()]));

    let mut swaps = 0usize;
    store.poll_with_hook(&mut |_| {
        swaps += 1;
        let next = if swaps % 2 == 1 { "..v2" } else { "..v1" };
        set_dot_data(&sdir, next);
    });
    assert_eq!(swaps, 3, "must try at most 3 times");
    assert!(store.get("a-tls").is_none());
    let logs_contended = sink.text();
    assert!(logs_contended.is_empty(), "contended poll writes no line");

    // Next quiet poll loads the pair.
    store.poll_once();
    assert!(store.get("a-tls").is_some());
    assert_eq!(store.counts()["loaded"], 1);
}

#[test]
fn gw_126_missing_key_with_unchanged_link_gives_missing_first_try_without_retry() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("a-tls");
    let (crt1, _) = gen_ecdsa_pair("p1.example");
    write_kubelet_version(&sdir, "..v1", &crt1, None);
    set_dot_data(&sdir, "..v1");

    let sink = LogSink::default();
    let _guard = tracing::subscriber::set_default(sink.clone());
    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["a-tls".to_string()]));

    let mut tries = 0usize;
    store.poll_with_hook(&mut |_| {
        tries += 1;
    });
    assert_eq!(
        tries, 1,
        "unchanged ..data must return missing on first try"
    );
    assert_eq!(store.counts()["missing"], 1);
    let logs = sink.text();
    assert!(logs.contains("gateway certificate not loaded"));
    assert!(logs.contains(r#""reason":"missing""#));
}

#[test]
fn gw_126_without_dot_data_reads_directory_directly() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("direct-tls");
    fs::create_dir_all(&sdir).unwrap();
    let (crt, prv) = gen_ecdsa_pair("direct.example");
    fs::write(sdir.join("tls.crt"), crt).unwrap();
    fs::write(sdir.join("tls.key"), prv).unwrap();

    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["direct-tls".to_string()]));
    store.poll_once();
    assert!(store.get("direct-tls").is_some());
    assert_eq!(store.counts()["loaded"], 1);
}

#[test]
fn gw_126_dot_data_rejects_unsafe_targets_and_non_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("bad-target");
    let (crt, prv) = gen_ecdsa_pair("target.example");
    write_kubelet_version(&sdir, "a/b", &crt, Some(&prv));
    fs::write(sdir.join("tls.crt"), &crt).unwrap();
    fs::write(sdir.join("tls.key"), &prv).unwrap();

    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["bad-target".to_string()]));

    for target in [".", "a/b", "../outside"] {
        set_dot_data(&sdir, target);
        store.poll_once();
        assert!(store.get("bad-target").is_none(), "target {target}");
        assert_eq!(store.counts()["invalid"], 1, "target {target}");
    }

    // Non-regular tls.key (a directory) is rejected as invalid without reading.
    let _ = fs::remove_file(sdir.join("..data"));
    let nonreg = dir.path().join("nonreg-tls");
    fs::create_dir_all(nonreg.join("tls.key")).unwrap();
    fs::write(nonreg.join("tls.crt"), &crt).unwrap();
    store.set_names(BTreeSet::from(["nonreg-tls".to_string()]));
    store.poll_once();
    assert!(store.get("nonreg-tls").is_none());
    assert_eq!(store.counts()["invalid"], 1);
}

#[test]
fn gw_112_invalid_and_missing_reasons_streaks_boundaries_and_no_secret_leak() {
    let dir = tempfile::tempdir().unwrap();
    let marker = "CANARY_KEY_MARKER_7F9E2A";
    let sink = LogSink::default();
    let _guard = tracing::subscriber::set_default(sink.clone());
    let (store, metrics) = store_at(dir.path());
    store.set_names(BTreeSet::from(["sec-tls".to_string()]));
    let sdir = dir.path().join("sec-tls");

    // 1. Directory absent -> missing.
    store.poll_once();
    assert_eq!(store.counts()["missing"], 1);

    // 2. Empty directory -> missing (no second WARN for same reason).
    fs::create_dir_all(&sdir).unwrap();
    store.poll_once();
    assert_eq!(store.counts()["missing"], 1);

    // 3. Too large (> 64 KiB) with canary -> invalid gauge + WARN reason: too_large.
    let (crt, prv) = gen_ecdsa_pair("sec.example");
    let padded = format!("{crt}# {marker}\n{}", "x".repeat(MAX_CERT_BYTES));
    assert!(padded.len() > MAX_CERT_BYTES);
    fs::write(sdir.join("tls.crt"), &padded).unwrap();
    fs::write(sdir.join("tls.key"), format!("{prv}# {marker}\n")).unwrap();
    store.poll_once();
    assert_eq!(store.counts()["invalid"], 1);

    // Exact 64 KiB boundary still parses if valid PEM.
    let pad_len = MAX_CERT_BYTES - crt.len();
    let exact = format!("{crt}{}", "#".repeat(pad_len));
    assert_eq!(exact.len(), MAX_CERT_BYTES);
    fs::write(sdir.join("tls.crt"), exact).unwrap();
    fs::write(sdir.join("tls.key"), &prv).unwrap();
    store.poll_once();
    assert_eq!(store.counts()["loaded"], 1);

    // Remove and re-test malformed/encrypted/double-key/unsupported/mismatch on fresh store.
    drop(store);
    let dir2 = tempfile::tempdir().unwrap();
    let (store2, _) = store_at(dir2.path());
    store2.set_names(BTreeSet::from(["bad-tls".to_string()]));
    let bdir = dir2.path().join("bad-tls");
    fs::create_dir_all(&bdir).unwrap();

    // No certificate in tls.crt -> invalid.
    fs::write(bdir.join("tls.crt"), format!("# {marker}\nnot pem\n")).unwrap();
    fs::write(bdir.join("tls.key"), &prv).unwrap();
    store2.poll_once();
    assert_eq!(store2.counts()["invalid"], 1);

    // Same reason -> no extra WARN.
    fs::write(bdir.join("tls.crt"), &crt).unwrap();
    fs::write(bdir.join("tls.key"), format!("{prv}{prv}")).unwrap();
    store2.poll_once();

    // Encrypted PKCS#8 -> invalid.
    fs::write(
        bdir.join("tls.key"),
        format!(
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\n{marker}\n-----END ENCRYPTED PRIVATE KEY-----\n"
        ),
    )
    .unwrap();
    store2.poll_once();

    // Reason changes from invalid -> unsupported_key (Ed448).
    fs::write(bdir.join("tls.key"), ed448_pkcs8_pem()).unwrap();
    store2.poll_once();

    // Reason changes to key_mismatch.
    let (_, other_prv) = gen_ecdsa_pair("other.example");
    fs::write(bdir.join("tls.key"), other_prv).unwrap();
    store2.poll_once();

    // Reason changes to missing.
    fs::remove_file(bdir.join("tls.key")).unwrap();
    store2.poll_once();
    assert_eq!(store2.counts()["missing"], 1);

    let logs = sink.text();
    let warns: Vec<&str> = logs
        .lines()
        .filter(|l| l.contains("gateway certificate not loaded"))
        .collect();
    // sec-tls: missing, too_large; bad-tls: invalid (1), unsupported_key, key_mismatch, missing = 6 WARNs.
    assert_eq!(warns.len(), 6, "warns: {warns:?}");
    assert!(!logs.contains(marker), "canary must never appear in logs");
    assert!(
        !logs.contains("PRIVATE KEY"),
        "key PEM must never appear in logs"
    );
    assert!(
        !logs.contains("CERTIFICATE"),
        "cert PEM must never appear in logs"
    );
    let encoded = metrics.encode();
    assert!(!encoded.contains(marker));
    assert!(!encoded.contains("sec-tls"));
}

#[test]
fn gw_111_rotation_stale_retention_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("a-tls");
    // Rotate to P-384 + Ed25519 pair A2.
    let (crt1, prv1) = gen_ecdsa_pair("a1.example");
    let kp2 = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
    let cert2 = CertificateParams::new(vec!["a2.example".into()])
        .unwrap()
        .self_signed(&kp2)
        .unwrap();
    write_kubelet_version(&sdir, "..v1", &crt1, Some(&prv1));
    set_dot_data(&sdir, "..v1");

    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["a-tls".to_string()]));
    store.poll_once();
    let k1 = store.get("a-tls").unwrap();
    assert_eq!(store.counts()["loaded"], 1);

    // Rotate to pair A2.
    write_kubelet_version(&sdir, "..v2", &cert2.pem(), Some(&kp2.serialize_pem()));
    set_dot_data(&sdir, "..v2");
    fs::remove_dir_all(sdir.join("..v1")).unwrap();
    store.poll_once();
    let k2 = store.get("a-tls").unwrap();
    assert_ne!(k2.cert, k1.cert);
    assert_eq!(store.counts()["loaded"], 1);

    // Bad rotation keeps A2 and enters stale.
    write_kubelet_version(&sdir, "..v3", &cert2.pem(), Some(&prv1));
    set_dot_data(&sdir, "..v3");
    store.poll_once();
    assert_eq!(store.get("a-tls").unwrap().cert, k2.cert);
    assert_eq!(store.counts()["stale"], 1);
    assert_eq!(store.counts()["loaded"], 0);

    // Recover with Ed25519 pair + leaf-first 2-cert chain (A3).
    let ca_kp = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let mut ca_params = CertificateParams::new(vec!["ca.example".into()]).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
    let leaf_kp = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let leaf_cert = CertificateParams::new(vec!["a3.example".into()])
        .unwrap()
        .signed_by(&leaf_kp, &rcgen::Issuer::new(ca_params, &ca_kp))
        .unwrap();
    let chain = format!("{}{}", leaf_cert.pem(), ca_cert.pem());
    write_kubelet_version(&sdir, "..v4", &chain, Some(&leaf_kp.serialize_pem()));
    set_dot_data(&sdir, "..v4");
    store.poll_once();
    let k3 = store.get("a-tls").unwrap();
    assert_eq!(k3.cert.len(), 2);
    assert_eq!(store.counts()["loaded"], 1);
    assert_eq!(store.counts()["stale"], 0);

    // Remove Secret directory -> still stale retaining A3.
    fs::remove_dir_all(&sdir).unwrap();
    store.poll_once();
    assert_eq!(store.get("a-tls").unwrap().cert, k3.cert);
    assert_eq!(store.counts()["stale"], 1);

    // Removing Secret from view removes pair and clears gauge.
    store.set_names(BTreeSet::new());
    assert!(store.get("a-tls").is_none());
    assert_eq!(store.counts()["stale"], 0);
}

#[test]
fn gw_111_concurrent_reads_and_50_rapid_swaps() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let sdir = dir.path().join("swap-tls");
    let (crt1, prv1) = gen_ecdsa_pair("swap1.example");
    let (crt2, prv2) = gen_ecdsa_pair("swap2.example");
    write_kubelet_version(&sdir, "..v0", &crt1, Some(&prv1));
    set_dot_data(&sdir, "..v0");

    let (store, _) = store_at(dir.path());
    store.set_names(BTreeSet::from(["swap-tls".to_string()]));
    store.poll_once();
    let initial = store.get("swap-tls").unwrap();
    let der1 = initial.cert[0].clone();

    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader_store = store.clone();
    let reader = std::thread::spawn(move || {
        let mut reads = 0usize;
        while !reader_stop.load(Ordering::Relaxed) {
            let loaded = reader_store
                .get("swap-tls")
                .expect("loaded secret must not drop during rapid swaps");
            assert!(loaded.keys_match().is_ok());
            assert_eq!(loaded.cert.len(), 1);
            reads += 1;
        }
        reads
    });

    for idx in 1..=50usize {
        let ver = format!("..v{idx}");
        let prev = format!("..v{}", idx - 1);
        let (crt, prv) = if idx % 2 == 0 {
            (&crt1, &prv1)
        } else {
            (&crt2, &prv2)
        };
        write_kubelet_version(&sdir, &ver, crt, Some(prv));
        set_dot_data(&sdir, &ver);
        let _ = fs::remove_dir_all(sdir.join(&prev));
        store.poll_once();
    }

    stop.store(true, Ordering::Relaxed);
    let reads = reader.join().unwrap();
    assert!(reads > 0);
    let final_key = store.get("swap-tls").unwrap();
    assert_eq!(final_key.cert[0], der1);
    assert!(final_key.keys_match().is_ok());
}
