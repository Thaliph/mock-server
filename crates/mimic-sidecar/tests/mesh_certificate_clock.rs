//! The certificate client of the sidecar (spec §7.13 "Renewal") when the clock jumps. The client
//! runs in the process of the test, with a clock that the test changes.

#[path = "common/certificate_api.rs"]
mod certificate_api;
#[path = "common/mod.rs"]
mod common;
#[path = "common/mesh_api.rs"]
mod mesh_api;

use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use certificate_api::{
    Answer, Authority, CertificateApi, IDENTITY, at, certificate_api, leaf, unix_now,
};
use common::{Logs, capture_logs};
use mimic_core::mesh::tls::TlsMode;
use mimic_runtime::metrics::Metrics;
use mimic_sidecar::discovery::Target;
use mimic_sidecar::mesh::MeshConfig;
use mimic_sidecar::mesh::certificate::{CertificateClient, CertificateState};
use rcgen::CertificateParams;
use tokio::time::{Instant, sleep};

const HOUR: u64 = 3600;
const LOADED: &str = "mesh certificate loaded";
const EXPIRED: &str = "mesh certificate expired";
const FAILED: &str = "mesh certificate request failed";
const JUMP: u64 = 48 * HOUR;

/// A certificate of 24 h from a clock that is `ahead` seconds ahead.
fn leaf_ahead(ahead: u64) -> CertificateParams {
    let mut params = leaf(IDENTITY, 0);
    params.not_before = at(unix_now() + ahead - HOUR);
    params.not_after = at(unix_now() + ahead + 24 * HOUR);
    params
}

struct Rig {
    api: CertificateApi,
    state: CertificateState,
    /// Seconds between the clock of the client and the clock of the controller.
    offset: Arc<AtomicI64>,
    metrics: Metrics,
    logs: Logs,
    _token: tempfile::TempDir,
}

impl Rig {
    async fn start(answer: impl Fn(usize, &[u8]) -> Answer + Send + Sync + 'static) -> Rig {
        let logs = capture_logs();
        let api = certificate_api(answer).await;
        let token = tempfile::tempdir().unwrap();
        let token_file = token.path().join("token");
        std::fs::write(&token_file, "token").unwrap();
        let config = MeshConfig {
            enabled: true,
            target: Some(Target {
                url: format!("https://{}", api.addr),
                ca: api.ca_pem.clone(),
                server_name: None,
                token_file,
                workload: "pay".to_string(),
            }),
            ..MeshConfig::default()
        };
        let state = CertificateState::new(TlsMode::Permissive);
        let mut metrics = Metrics::new("sidecar", "test");
        state.register(&mut metrics);
        let offset = Arc::new(AtomicI64::new(0));
        let ahead = offset.clone();
        let clock = move || {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let ahead = ahead.load(Ordering::Relaxed);
            let by = Duration::from_secs(ahead.unsigned_abs());
            if ahead < 0 { now - by } else { now + by }
        };
        let client = CertificateClient::new(&config, state.clone())
            .unwrap()
            .unwrap()
            .with_clock(Arc::new(clock), Duration::from_millis(50));
        tokio::spawn(client.run(pending()));
        Rig {
            api,
            state,
            offset,
            metrics,
            logs,
            _token: token,
        }
    }

    async fn requests(&self, count: usize, within: Duration) {
        let end = Instant::now() + within;
        while self.api.requests().len() < count {
            assert!(Instant::now() < end, "no request {count} in {within:?}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn not_after(&self) -> u64 {
        for _ in 0..250 {
            if let Some(held) = self.state.current() {
                return held.validity().not_after;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("no certificate");
    }
}

#[tokio::test]
async fn mtl_09_a_clock_that_jumps_past_the_end_gives_one_line_and_a_renewal() {
    let authority = Authority::new();
    let rig = Rig::start(move |n, spki| {
        // The clock of the controller had the later time before.
        let ahead = if n > 0 { JUMP } else { 0 };
        authority.answer(&leaf_ahead(ahead), spki)
    })
    .await;
    let first = rig.not_after().await;
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.api.requests().len(), 1, "the renewal is hours away");
    rig.offset.store(JUMP as i64, Ordering::Relaxed);
    rig.requests(2, Duration::from_secs(2)).await;
    sleep(Duration::from_millis(500)).await;
    assert!(rig.not_after().await > first + 24 * HOUR);
    assert_eq!(rig.logs.messages(EXPIRED).await.len(), 1);
    // The new certificate has its own renewal time.
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(rig.api.requests().len(), 2);
}

#[tokio::test]
async fn mtl_09_a_clock_that_goes_past_the_renewal_time_gives_one_renewal_and_no_error() {
    let authority = Authority::new();
    let rig = Rig::start(move |_, spki| authority.answer(&leaf(IDENTITY, 24 * HOUR), spki)).await;
    rig.not_after().await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.api.requests().len(), 1, "the renewal is hours away");
    // 4 h before `notAfter`: later than each renewal time.
    rig.offset.store(20 * HOUR as i64, Ordering::Relaxed);
    rig.requests(2, Duration::from_secs(2)).await;
    // The new certificate has its own renewal time: 1 h 10 min or more from now.
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(rig.api.requests().len(), 2);
    assert_eq!(rig.logs.messages(LOADED).await.len(), 2);
    assert_eq!(rig.logs.messages(EXPIRED).await.len(), 0);
    assert_eq!(rig.logs.messages(FAILED).await.len(), 0);
}

#[tokio::test]
async fn mtl_09_a_clock_that_is_wrong_for_good_gives_no_request_storm() {
    let authority = Authority::new();
    let rig = Rig::start(move |_, spki| authority.answer(&leaf(IDENTITY, 24 * HOUR), spki)).await;
    let first = rig.not_after().await;
    rig.offset.store(48 * HOUR as i64, Ordering::Relaxed);
    rig.requests(2, Duration::from_secs(3)).await;
    // The answers are refused: the retries come after 0.5 s, 1 s and 2 s at the least.
    sleep(Duration::from_millis(3300)).await;
    let count = rig.api.requests().len();
    assert!((3..=4).contains(&count), "{count} requests");
    assert_eq!(rig.not_after().await, first, "the certificate stays");
    assert!(rig.state.ready());
    assert_eq!(rig.logs.messages(EXPIRED).await.len(), 1);
    let failed = rig.logs.messages(FAILED).await;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["error"], "answer refused: expired");
}

#[tokio::test]
async fn mtl_09_a_clock_that_goes_back_changes_nothing() {
    let authority = Authority::new();
    let rig = Rig::start(move |_, spki| authority.answer(&leaf(IDENTITY, 24 * HOUR), spki)).await;
    let first = rig.not_after().await;
    rig.offset.store(-48 * HOUR as i64, Ordering::Relaxed);
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(rig.api.requests().len(), 1);
    assert_eq!(rig.not_after().await, first);
    assert_eq!(rig.logs.messages(EXPIRED).await.len(), 0);
}

#[tokio::test]
async fn mtl_46_each_streak_has_its_lines_and_an_old_root_leaves_the_metric() {
    let (old, new) = (Authority::new(), Authority::new());
    let (first, second) = (old.root.clone(), new.root.clone());
    let rig = Rig::start(move |n, spki| match n {
        0 => old.answer(&leaf_ahead(0), spki),
        // Each jump gives a failure, then a certificate.
        2 => new.answer(&leaf_ahead(JUMP), spki),
        4 => new.answer(&leaf_ahead(2 * JUMP), spki),
        _ => Answer::Status(503, None),
    })
    .await;
    let mut held = rig.not_after().await;
    let roots = |rig: &Rig| {
        let metrics = rig.metrics.encode();
        let roots = [&first, &second];
        roots.map(|root| metrics.contains(&format!("mimic_mesh_trust_root{{root=\"{root}\"}} 1")))
    };
    assert_eq!(roots(&rig), [true, false]);
    for jump in 1..=2 {
        rig.offset.store((jump * JUMP) as i64, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(5);
        while rig.not_after().await == held {
            assert!(Instant::now() < end, "no certificate after jump {jump}");
            sleep(Duration::from_millis(20)).await;
        }
        held = rig.not_after().await;
        assert_eq!(rig.api.requests().len() as u64, 1 + 2 * jump);
        assert_eq!(rig.logs.messages(EXPIRED).await.len() as u64, jump);
        assert_eq!(rig.logs.messages(FAILED).await.len() as u64, jump);
        assert_eq!(roots(&rig), [false, true]);
    }
}
