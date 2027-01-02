//! DCP-05 to DCP-10 on the real `mimic-controller` binary: the local mode of Docker Compose
//! (spec §7.12), with no Kubernetes API in the environment.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use mimic_runtime::testing::{Process, http_get, run, wait_status};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_mimic-controller");
const WAIT: Duration = Duration::from_secs(15);
/// The files of `MIMIC_LOCAL_DIR` and their modes.
const FILES: [(&str, u32); 4] = [
    ("state/seed", 0o600),
    ("state/server-ca.pem", 0o600),
    ("shared/ca.pem", 0o644),
    ("shared/token", 0o640),
];

fn item(name: &str, mode: &str) -> Value {
    json!({
        "apiVersion": "mimic.platform.io/v1alpha1",
        "kind": "MimicWorkload",
        "metadata": {"name": name},
        "spec": {"deployment": name, "mode": mode},
    })
}

/// A workloads file and a local directory that does not exist yet.
struct Project {
    dir: tempfile::TempDir,
    webhook: String,
}

impl Project {
    fn new() -> Project {
        let project = Project {
            dir: tempfile::tempdir().unwrap(),
            webhook: free_addr().to_string(),
        };
        project.workloads(
            json!({"items": [item("front", "mock"), item("back", "discovery")]}).to_string(),
        );
        project
    }

    fn workloads(&self, content: impl AsRef<[u8]>) {
        // A rename: the controller can read the file at each moment.
        let new = self.dir.path().join("workloads.new");
        fs::write(&new, content).unwrap();
        fs::rename(new, self.dir.path().join("workloads.json")).unwrap();
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.path().join("local").join(file)
    }

    fn env(&self, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut env = BTreeMap::from(
            [
                ("MIMIC_PLATFORM", "local"),
                ("MIMIC_VALKEY_URL", "redis://127.0.0.1:1"),
                ("MIMIC_ADMIN_ADDR", "127.0.0.1:0"),
                ("MIMIC_UI_ADDR", "127.0.0.1:0"),
                ("MIMIC_SIDECAR_API_ADDR", "127.0.0.1:0"),
                ("MIMIC_WEBHOOK_ADDR", &self.webhook),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        for (var, path) in [
            ("MIMIC_WORKLOADS_FILE", "workloads.json"),
            ("MIMIC_LOCAL_DIR", "local"),
        ] {
            let path = self.dir.path().join(path).to_str().unwrap().to_string();
            env.insert(var.to_string(), path);
        }
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        env.into_iter().collect()
    }

    fn spawn(&self, extra: &[(&str, &str)]) -> Process {
        let env = self.env(extra);
        Process::spawn(BIN, &pairs(&env))
    }

    fn run(&self, extra: &[(&str, &str)]) -> (ExitStatus, String, String) {
        let env = self.env(extra);
        run(BIN, &[], &pairs(&env))
    }

    /// Starts the controller until it is ready, stops it, and returns its log lines.
    fn start_once(&self) -> Vec<Value> {
        let mut controller = self.spawn(&[]);
        wait_status(controller.admin_addr(), "/readyz", 200, WAIT);
        controller.terminate();
        assert_eq!(controller.wait_exit(WAIT).code(), Some(0));
        controller.logs()
    }

    /// The bytes of the four files.
    fn state(&self) -> BTreeMap<&'static str, Vec<u8>> {
        FILES
            .iter()
            .map(|(file, _)| (*file, fs::read(self.path(file)).unwrap()))
            .collect()
    }

    fn mode(&self, file: &str) -> u32 {
        fs::metadata(self.path(file)).unwrap().permissions().mode() & 0o7777
    }

    fn assert_modes(&self) {
        for (file, mode) in FILES
            .into_iter()
            .chain([("state", 0o700), ("shared", 0o750)])
        {
            assert_eq!(self.mode(file), mode, "{file}");
        }
    }
}

fn pairs(env: &[(String, String)]) -> Vec<(&str, &str)> {
    env.iter().map(|(k, v)| (&**k, &**v)).collect()
}

fn free_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// The `files` of each `local state created` line.
fn created(logs: &[Value]) -> Vec<&str> {
    logs.iter()
        .filter(|line| line["message"] == "local state created")
        .map(|line| line["files"].as_str().unwrap())
        .collect()
}

/// Makes a FIFO: an open of it with no writer never returns.
fn mkfifo(path: &Path) {
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// The `file` of each `local state mode corrected` line.
fn corrected(logs: &[Value]) -> Vec<&str> {
    logs.iter()
        .filter(|line| line["message"] == "local state mode corrected")
        .inspect(|line| assert_eq!(line["level"], "WARN"))
        .map(|line| line["file"].as_str().unwrap())
        .collect()
}

fn addr_of(controller: &mut Process, message: &str) -> SocketAddr {
    let line = controller.wait_log(WAIT, |line| line["message"] == message);
    line["addr"].as_str().unwrap().parse().unwrap()
}

#[test]
fn dcp_05_local_mode_starts_with_no_cluster_and_serves_the_workloads_file() {
    let project = Project::new();
    let valkey = std::env::var("MIMIC_TEST_VALKEY_URL").expect("MIMIC_TEST_VALKEY_URL is set");
    let mut controller = project.spawn(&[("MIMIC_VALKEY_URL", &valkey)]);
    wait_status(controller.admin_addr(), "/readyz", 200, WAIT);

    // `MIMIC_SIDECAR_API_ADDR` has the local listener (DCP-07).
    assert!(
        TcpStream::connect(&project.webhook).is_err(),
        "a listener on MIMIC_WEBHOOK_ADDR"
    );
    let ui = addr_of(&mut controller, "read api listening");
    let (status, body) = http_get(ui, "/v1/resources");
    assert_eq!(status, 200);
    let kind = "MimicWorkload";
    let mut body: Value = serde_json::from_str(&body).unwrap();
    // The first status pass can be over, or not (DCP-09).
    for workload in body["workloads"].as_array_mut().unwrap() {
        let resource = workload["resources"][0].as_object_mut().unwrap();
        resource.remove("status");
    }
    assert_eq!(
        body,
        json!({"workloads": [
            {"namespace": "local", "deployment": "back", "mode": "discovery",
             "resources": [{"kind": kind, "name": "back"}]},
            {"namespace": "local", "deployment": "front", "mode": "mock",
             "resources": [{"kind": kind, "name": "front"}]},
        ]})
    );
    let (status, body) = http_get(ui, "/v1/workloads/local/front/resources");
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["resources"][0]["metadata"]["generation"], 1);
    controller.wait_log(WAIT, |line| line["message"] == "valkey reachable");
    let warned: Vec<_> = controller
        .logs()
        .into_iter()
        .filter(|line| line["level"] != "INFO" || line["message"] == "webhook configured")
        .collect();
    assert_eq!(warned, Vec::<Value>::new());
}

#[test]
fn dcp_05_readiness_does_not_depend_on_valkey() {
    let project = Project::new();
    let mut controller = project.spawn(&[]);
    let admin = controller.admin_addr();
    controller.wait_log(WAIT, |line| line["message"] == "valkey unreachable");
    assert_eq!(http_get(admin, "/readyz").0, 200);
}

#[test]
fn dcp_05_invalid_local_settings_exit_2_before_listening() {
    let project = Project::new();
    for (var, value) in [
        ("MIMIC_PLATFORM", "cluster"),
        ("MIMIC_MESH", "on"),
        ("MIMIC_MESH", "of"),
        ("MIMIC_LOAD_MAX_RUNS", "1"),
        ("MIMIC_GATEWAY_NAMESPACES", "a"),
        ("MIMIC_VM_API_ADDR", "0.0.0.0:8445"),
        ("MIMIC_LOCAL_SERVER_NAME", "Not_A_Name"),
        ("MIMIC_LOCAL_SERVER_NAME", &"a.".repeat(127)),
    ] {
        let (status, stdout, stderr) = project.run(&[(var, value)]);
        assert_eq!(status.code(), Some(2), "{var}={value}");
        assert!(stderr.contains(var), "{var}={value}: {stderr}");
        assert_eq!(stdout, "", "{var}={value}");
        assert!(!project.path("").exists(), "{var}={value}: state written");
    }
}

#[test]
fn dcp_05_a_workloads_file_that_is_refused_exits_2_with_its_reason() {
    let project = Project::new();
    let refused = |want: &[&str], never: &[&str]| {
        let (status, stdout, stderr) = project.run(&[]);
        assert_eq!(status.code(), Some(2), "{want:?}");
        for part in want.iter().chain(&["MIMIC_WORKLOADS_FILE"]) {
            assert!(stderr.contains(part), "{part}: {stderr}");
        }
        for part in never {
            assert!(!stderr.contains(part), "{part:?}: {stderr}");
        }
        assert_eq!(stdout, "", "{want:?}");
    };
    let file = |second: Value| json!({"items": [item("front", "none"), second]}).to_string();

    project.workloads(file(item("back", "Mock")));
    refused(&["invalid", "item 1", "spec.mode"], &["Mock"]);

    // A key is text of the file: no control character of it reaches the terminal.
    let mut unknown = item("back", "none");
    unknown["spec"]["a\u{1b}[31m\u{202e}\n"] = json!(1);
    project.workloads(file(unknown));
    refused(
        &["invalid", "item 1", "spec.a\\u{1b}[31m\\u{202e}\\n"],
        &["\u{1b}", "\u{202e}"],
    );

    project.workloads("[]");
    refused(&["invalid"], &["item", "field"]);
    project.workloads(b"\xff{}");
    refused(&["invalid"], &["item", "field"]);
    // A cut in the middle of a character is still `too_large`.
    project.workloads("é".repeat(1 << 20));
    refused(&["too_large"], &["item", "field"]);

    fs::remove_file(project.dir.path().join("workloads.json")).unwrap();
    refused(&["unreadable"], &["item", "field"]);
    fs::create_dir(project.dir.path().join("workloads.json")).unwrap();
    refused(&["unreadable"], &["item", "field"]);
    fs::remove_dir(project.dir.path().join("workloads.json")).unwrap();
    mkfifo(&project.dir.path().join("workloads.json"));
    refused(&["unreadable"], &["item", "field"]);
}

#[test]
fn dcp_05_without_local_mode_the_cluster_variables_are_still_required() {
    let project = Project::new();
    for platform in ["", "kubernetes"] {
        let (status, _, stderr) = project.run(&[("MIMIC_PLATFORM", platform)]);
        assert_eq!(status.code(), Some(2), "{platform:?}");
        assert!(stderr.contains("MIMIC_NAMESPACE is required"), "{stderr}");
    }
}

#[test]
fn dcp_06_the_first_start_makes_the_four_files() {
    let project = Project::new();
    let before = SystemTime::now();
    let logs = project.start_once();
    project.assert_modes();

    let state: Vec<&str> = logs
        .iter()
        .filter_map(|line| line["message"].as_str())
        .filter(|message| message.starts_with("local state"))
        .collect();
    assert_eq!(state, ["local state created", "local state loaded"]);
    assert_eq!(corrected(&logs), Vec::<&str>::new());
    assert_eq!(created(&logs), ["seed,server-ca.pem,ca.pem,token"]);

    let files = project.state();
    let seed: Value = serde_json::from_slice(&files["state/seed"]).unwrap();
    assert_eq!(seed.as_object().unwrap().len(), 2);
    assert!(
        STANDARD
            .decode(seed["seed"].as_str().unwrap())
            .is_ok_and(|bytes| bytes.len() == 32),
        "the seed is not 32 bytes of base64"
    );
    let since = |at: SystemTime| at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
    let made = seed["created"].as_u64().unwrap();
    assert!((since(before)..=since(SystemTime::now())).contains(&made));

    assert_eq!(files["shared/token"].len(), 43);
    assert!(
        URL_SAFE_NO_PAD
            .decode(&files["shared/token"])
            .is_ok_and(|bytes| bytes.len() == 32),
        "the token is not 32 bytes of base64url"
    );

    let (server_ca, ca) = (&files["state/server-ca.pem"], &files["shared/ca.pem"]);
    assert!(server_ca.starts_with(ca), "ca.pem is not the certificate");
    let ca = String::from_utf8(ca.clone()).unwrap();
    assert_eq!(ca.matches("-----BEGIN ").count(), 1);
    assert!(!ca.contains("PRIVATE"), "ca.pem has a key");
    let (_, pem) = x509_parser::pem::parse_x509_pem(ca.as_bytes()).unwrap();
    let certificate = pem.parse_x509().unwrap();
    assert!(certificate.is_ca());
    let lifetime = certificate.validity().not_after.timestamp() as u64 - made;
    assert!(lifetime.abs_diff(10 * 365 * 24 * 3600) < 60, "{lifetime}");
}

#[test]
fn dcp_06_the_modes_do_not_depend_on_the_umask() {
    for umask in ["000", "077"] {
        let project = Project::new();
        let env = project.env(&[]);
        let script = format!("umask {umask}; exec {BIN}");
        let mut controller = Process::spawn_args("/bin/sh", &["-c", &script], &pairs(&env));
        wait_status(controller.admin_addr(), "/readyz", 200, WAIT);
        project.assert_modes();
    }
}

#[test]
fn dcp_06_the_second_start_changes_no_file() {
    let project = Project::new();
    project.start_once();
    let first = project.state();
    // A mode that somebody made wider is corrected, with no change of the bytes.
    for file in ["state", "state/seed", "shared/ca.pem", "shared/token"] {
        fs::set_permissions(project.path(file), fs::Permissions::from_mode(0o777)).unwrap();
    }
    let logs = project.start_once();
    assert!(first == project.state(), "a file changed");
    assert_eq!(created(&logs), ["ca.pem"]);
    assert_eq!(corrected(&logs), ["state", "seed", "ca.pem", "token"]);
    project.assert_modes();
}

#[test]
fn dcp_06_a_deleted_state_makes_a_new_ca_and_keeps_the_token() {
    let project = Project::new();
    project.start_once();
    let first = project.state();
    fs::remove_dir_all(project.path("state")).unwrap();
    let logs = project.start_once();
    let second = project.state();
    assert_eq!(created(&logs), ["seed,server-ca.pem,ca.pem"]);
    for file in ["state/seed", "state/server-ca.pem", "shared/ca.pem"] {
        assert!(first[file] != second[file], "{file} did not change");
    }
    assert!(second["state/server-ca.pem"].starts_with(&second["shared/ca.pem"]));
    assert!(first["shared/token"] == second["shared/token"]);

    fs::write(project.path("shared/ca.pem"), "other").unwrap();
    // What a controller that stopped between the write and the rename leaves.
    fs::write(project.path("shared/.ca.pem.tmp"), "partial").unwrap();
    let logs = project.start_once();
    assert_eq!(created(&logs), ["ca.pem"]);
    assert!(second == project.state(), "ca.pem is not the certificate");
    assert_eq!(fs::read_dir(project.path("shared")).unwrap().count(), 2);
}

#[test]
fn dcp_06_an_invalid_state_file_exits_1_and_stays() {
    let project = Project::new();
    project.start_once();
    let good = project.state();
    let other = Project::new();
    other.start_once();
    let other = other.state();
    let text = |file: &str| String::from_utf8(good[file].clone()).unwrap();
    let certificate = text("shared/ca.pem");
    let key = text("state/server-ca.pem").replace(&certificate, "");
    let foreign = [
        &other["shared/ca.pem"][..],
        key.as_bytes(), // the key of another certificate
    ]
    .concat();
    let seed: Value = serde_json::from_slice(&good["state/seed"]).unwrap();
    let seed_with = |name: &str, value: Value| {
        let mut seed = seed.clone();
        seed[name] = value;
        seed.to_string().into_bytes()
    };
    for (file, bytes) in [
        ("state/seed", b"not json".to_vec()),
        ("state/seed", Vec::new()),
        ("state/seed", seed_with("seed", json!("AAAA"))),
        ("state/seed", seed_with("created", json!("now"))),
        // The dates of the roots would overflow.
        ("state/seed", seed_with("created", json!(1_u64 << 32))),
        ("state/server-ca.pem", certificate.clone().into_bytes()),
        ("state/server-ca.pem", key.clone().into_bytes()),
        // A naive cut would copy the lines of a key before the certificate to `shared/ca.pem`.
        (
            "state/server-ca.pem",
            [key.split_once('\n').unwrap().1, &certificate, &key]
                .concat()
                .into_bytes(),
        ),
        ("state/server-ca.pem", foreign),
        ("shared/token", b"0123456789".to_vec()),
        ("shared/token", [&good["shared/token"][..], b"\n"].concat()),
        ("shared/token", vec![b'!'; 43]),
        ("shared/token", vec![0xff; 43]),
    ] {
        fs::write(project.path(file), &bytes).unwrap();
        let (status, stdout, _) = project.run(&[]);
        assert_eq!(status.code(), Some(1), "{file}");
        let invalid: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["message"] == "local state invalid")
            .collect();
        assert_eq!(invalid.len(), 1, "{file}");
        assert_eq!(invalid[0]["level"], "ERROR");
        let name = file.split('/').next_back().unwrap();
        assert_eq!(invalid[0]["file"], name);
        assert!(!stdout.contains("listening"), "{file}: a listener is open");
        for (other, content) in &good {
            let want = if other == &file { &bytes } else { content };
            assert!(&fs::read(project.path(other)).unwrap() == want, "{other}");
        }
        fs::write(project.path(file), &good[file]).unwrap();
    }
}

#[test]
fn dcp_06_a_state_file_that_is_not_a_regular_file_is_not_valid() {
    let project = Project::new();
    project.start_once();
    let target = project.dir.path().join("target");
    fs::write(&target, fs::read(project.path("shared/token")).unwrap()).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let token = project.path("shared/token");
    let link = || std::os::unix::fs::symlink(&target, &token).unwrap();
    let fifo = || mkfifo(&token);
    for make in [&link as &dyn Fn(), &fifo] {
        fs::remove_file(&token).unwrap();
        make();
        let (status, stdout, _) = project.run(&[]);
        assert_eq!(status.code(), Some(1));
        let line = stdout
            .lines()
            .find(|line| line.contains("local state invalid"));
        assert!(line.unwrap().contains(r#""file":"token""#));
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the target of the link changed");
    }
}

#[test]
fn dcp_06_a_second_controller_on_one_directory_exits_1() {
    let project = Project::new();
    let mut first = project.spawn(&[]);
    wait_status(first.admin_addr(), "/readyz", 200, WAIT);
    let state = project.state();
    let (status, stdout, _) = project.run(&[]);
    assert_eq!(status.code(), Some(1));
    assert!(stdout.contains("another controller"));
    assert!(!stdout.contains("listening"), "a listener is open");
    assert!(state == project.state(), "a file changed");
    drop(first);
    project.start_once();
}

#[test]
fn dcp_06_no_output_holds_the_token_the_seed_or_a_key() {
    let project = Project::new();
    // The admin address is taken: the controller exits after it loads its state, so the test
    // reads the two streams to their end.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let admin = taken.local_addr().unwrap().to_string();
    let settings = [("MIMIC_ADMIN_ADDR", &*admin), ("MIMIC_LOG", "trace")];
    let mut output = String::new();
    let mut read = |code| {
        let (status, stdout, stderr) = project.run(&settings);
        assert_eq!(status.code(), Some(code));
        output += &stdout;
        output += &stderr;
    };
    read(1);
    read(1);
    let good = project.state();
    let text = |file: &str| String::from_utf8(good[file].clone()).unwrap();
    let seed = serde_json::from_str::<Value>(&text("state/seed")).unwrap();
    let mut secrets = vec![
        text("shared/token"),
        seed["seed"].as_str().unwrap().to_string(),
    ];
    secrets.extend(
        text("state/server-ca.pem")
            .replace(&text("shared/ca.pem"), "")
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .map(str::to_string),
    );
    assert!(secrets.len() >= 4 && secrets.iter().all(|secret| secret.len() > 10));
    // A file that is not valid holds most of the secret still.
    for file in ["state/seed", "state/server-ca.pem", "shared/token"] {
        fs::write(project.path(file), [&good[file][..], b"}"].concat()).unwrap();
        read(1);
        fs::write(project.path(file), &good[file]).unwrap();
    }
    assert!(output.contains("local state loaded"));
    assert!(output.contains("local state invalid"));
    for (index, secret) in secrets.iter().enumerate() {
        assert!(!output.contains(secret.as_str()), "secret {index} is out");
    }
}

/// The answer to a request of a fake sidecar: the status, the head in lower case and the body.
struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

/// A fake sidecar: it trusts `shared/ca.pem` and sends `shared/token`, as the real one does.
struct Sidecar<'a> {
    project: &'a Project,
    addr: SocketAddr,
    server_name: &'static str,
}

impl Sidecar<'_> {
    fn send(&self, method: &str, path: &str, body: &[u8]) -> std::io::Result<Answer> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, ServerName};

        let mut roots = rustls::RootCertStore::empty();
        let ca = fs::read(self.project.path("shared/ca.pem")).unwrap();
        roots
            .add(CertificateDer::from_pem_slice(&ca).unwrap())
            .unwrap();
        let provider = Arc::new(mimic_mesh_tls::ring_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(self.server_name).unwrap();
        let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let tcp = TcpStream::connect_timeout(&self.addr, Duration::from_secs(2))?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut tls = rustls::StreamOwned::new(connection, tcp);
        let token = fs::read_to_string(self.project.path("shared/token")).unwrap();
        write!(
            tls,
            "{method} {path} HTTP/1.1\r\nHost: mimic\r\nConnection: close\r\n\
             Authorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )?;
        tls.write_all(body)?;
        let mut answer = Vec::new();
        // The end of the stream can come with no `close_notify`.
        if let Err(e) = tls.read_to_end(&mut answer)
            && answer.is_empty()
        {
            return Err(e);
        }
        let end = answer
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .expect("a whole head");
        let head = String::from_utf8(answer[..end].to_vec()).unwrap();
        Ok(Answer {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: answer[end + 4..].to_vec(),
        })
    }

    /// The `root` for `front`.
    fn root(&self) -> String {
        use rcgen::PublicKeyData;

        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let body = json!({
            "deployment": "front",
            "public_key": STANDARD.encode(key.subject_public_key_info()),
        });
        let answer = self
            .send("POST", "/v1/tls/intermediate", body.to_string().as_bytes())
            .unwrap();
        assert_eq!(answer.status, 200);
        let answer: Value = serde_json::from_slice(&answer.body).unwrap();
        answer["root"].as_str().unwrap().to_string()
    }
}

/// The public key (DER) of a certificate.
fn public_key(pem: &str) -> Vec<u8> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).unwrap();
    pem.parse_x509().unwrap().public_key().raw.to_vec()
}

#[test]
fn dcp_07_the_listener_has_the_name_and_the_ca_of_the_project_and_keeps_its_roots() {
    let project = Project::new();
    let mut roots = Vec::new();
    for (extra, name, other) in [
        (vec![], "mimic-controller", "mimic.local"),
        (
            vec![("MIMIC_LOCAL_SERVER_NAME", "mimic.local")],
            "mimic.local",
            "mimic-controller",
        ),
    ] {
        let mut controller = project.spawn(&extra);
        let addr = addr_of(&mut controller, "sidecar api listening");
        let sidecar = |server_name| Sidecar {
            project: &project,
            addr,
            server_name,
        };
        roots.push(public_key(&sidecar(name).root()));
        assert!(
            sidecar(other).send("GET", "/", b"").is_err(),
            "the certificate is also valid for {other}"
        );
    }
    assert!(roots[0] == roots[1], "the root changed");
}

#[test]
fn dcp_10_invalid_ui_peers_exit_2() {
    let project = Project::new();
    for (peers, platform) in [
        ("any", "kubernetes"),
        ("all", "local"),
        ("all", "kubernetes"),
    ] {
        let (status, stdout, stderr) = project.run(&[
            ("MIMIC_UI_PEERS", peers),
            ("MIMIC_PLATFORM", platform),
            // What a cluster needs: only the peers are not valid.
            ("MIMIC_NAMESPACE", "mimic-system"),
            ("MIMIC_WEBHOOK_SERVICE", "mimic"),
            ("MIMIC_WEBHOOK_SECRET", "mimic-webhook-tls"),
            ("MIMIC_WEBHOOK_CONFIGURATION", "mimic-injector"),
            ("MIMIC_TLS_CA_SECRET", "mimic-tls-ca"),
            ("MIMIC_MESH_CA_SECRET", "mimic-mesh-ca"),
            ("MIMIC_INJECT_SIDECAR_IMAGE", "mimic-sidecar:test"),
            ("MIMIC_INJECT_INIT_IMAGE", "mimic-init:test"),
        ]);
        assert_eq!(status.code(), Some(2), "{peers} {platform}");
        assert!(stderr.contains("MIMIC_UI_PEERS"), "{stderr}");
        assert_eq!(stdout, "", "{peers} {platform}");
    }
}

#[test]
fn dcp_10_the_ui_of_the_binary_accepts_the_peers_of_its_setting() {
    // A UDP connect sends nothing: it gives the address that the host uses for a remote peer.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket
        .connect("192.0.2.1:9")
        .expect("the host has a route to a non-loopback address");
    let host = socket.local_addr().unwrap().ip();
    for (extra, status) in [(vec![], 403), (vec![("MIMIC_UI_PEERS", "any")], 200)] {
        let project = Project::new();
        let ui = SocketAddr::new(host, 0).to_string();
        let mut controller = project.spawn(&[&extra[..], &[("MIMIC_UI_ADDR", &ui)]].concat());
        let ui = addr_of(&mut controller, "read api listening");
        let mut stream = TcpStream::connect(ui).unwrap();
        write!(
            stream,
            "GET /v1/resources HTTP/1.1\r\nHost: localhost:8080\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{answer}"
        );
    }
}

/// Waits until `condition` holds, for at most `within`.
fn until(within: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !condition() {
        assert!(Instant::now() < deadline, "not within {within:?}: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A deployment whose store keys no other test uses: the namespace is always `local`.
fn unique(prefix: &str) -> String {
    let bytes: [u8; 6] = rand::random();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

fn file(items: &[Value]) -> String {
    json!({"items": items}).to_string()
}

fn logged(controller: &mut Process, message: &str) -> Vec<Value> {
    let mut logs = controller.logs();
    logs.retain(|line| line["message"] == message);
    logs
}

fn get(ui: SocketAddr, path: &str) -> Value {
    let (status, body) = http_get(ui, path);
    assert_eq!(status, 200, "{path}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn dcp_08_the_file_is_followed_and_a_refused_file_keeps_the_last_set() {
    let front = unique("front");
    let project = Project::new();
    project.workloads(file(&[item(&front, "discovery")]));
    let valkey = std::env::var("MIMIC_TEST_VALKEY_URL").expect("MIMIC_TEST_VALKEY_URL is set");
    let mut controller = project.spawn(&[("MIMIC_VALKEY_URL", &valkey)]);
    let ui = addr_of(&mut controller, "read api listening");
    let sidecar = Sidecar {
        project: &project,
        addr: addr_of(&mut controller, "sidecar api listening"),
        server_name: "mimic-controller",
    };
    let egress = format!("/v1/workloads/{front}/egress?format=1");
    // The status, and the mode of a `200`.
    let pull = || {
        let answer = sidecar.send("GET", &egress, b"").unwrap();
        let mode = answer.head.split("mimic-mode: ").nth(1);
        let mode = mode.map(|rest| rest.split("\r\n").next().unwrap().to_string());
        (answer.status, mode.unwrap_or_default())
    };
    let is_mock = || pull() == (200, "mock".to_string());
    let generation = || {
        get(ui, &format!("/v1/workloads/local/{front}/resources"))["resources"][0]["metadata"]
            ["generation"]
            .clone()
    };
    assert_eq!(pull(), (200, "discovery".to_string()));
    assert_eq!(generation(), 1);

    let mock = file(&[item(&front, "mock")]);
    project.workloads(&mock);
    until(Duration::from_secs(4), "the mode is mock", is_mock);
    assert_eq!(generation(), 2);
    let loaded = logged(&mut controller, "workloads file loaded");
    let digest: String = Sha256::digest(&mock)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0]["level"], "INFO");
    assert_eq!(loaded[0]["items"], 1);
    assert_eq!(loaded[0]["sha256"], digest);

    // A change of `status` is a new file with the same `spec`.
    let mut with_status = item(&front, "mock");
    with_status["status"] = json!({"observedGeneration": 7});
    project.workloads(file(&[with_status]));
    until(Duration::from_secs(4), "the file is loaded", || {
        logged(&mut controller, "workloads file loaded").len() == 2
    });
    assert_eq!(generation(), 2);

    let mut refusals = 0;
    let mut refused = |controller: &mut Process| {
        refusals += 1;
        let message = "workloads file refused";
        until(Duration::from_secs(4), message, || {
            logged(controller, message).len() == refusals
        });
        // Two more reads of the same file.
        std::thread::sleep(Duration::from_millis(4500));
        let mut lines = logged(controller, message);
        assert_eq!(lines.len(), refusals, "a second line for the same content");
        assert!(is_mock(), "the last valid set is lost");
        lines.pop().unwrap()
    };
    project.workloads(file(&[item(&front, "discovery"), item("back", "Mock")]));
    let line = refused(&mut controller);
    assert_eq!(line["level"], "WARN");
    assert_eq!(line["reason"], "invalid");
    assert_eq!(line["item"], 1);
    assert_eq!(line["field"], "spec.mode");

    fs::remove_file(project.dir.path().join("workloads.json")).unwrap();
    let line = refused(&mut controller);
    assert_eq!(line["reason"], "unreadable");
    assert!(line.get("item").is_none() && line.get("field").is_none());

    project.workloads(vec![b' '; 2 << 20]);
    assert_eq!(refused(&mut controller)["reason"], "too_large");

    project.workloads(file(&[item("back", "none")]));
    until(Duration::from_secs(4), "front is refused", || {
        pull().0 == 403
    });
    let (_, body) = http_get(ui, "/v1/resources");
    assert!(!body.contains(&front), "{front} is still shown");
}

/// The body of a push of one inbound exchange.
fn report() -> Vec<u8> {
    use mimic_core::discovery::observed::Observation;
    use mimic_core::discovery::redact::Redactor;
    use mimic_core::discovery::report::{Direction, Exchange, Limits, Report};

    let limits = Limits {
        max_literals: 32,
        max_endpoints: 256,
        max_authorities: 64,
        sample_budget: 1 << 20,
    };
    let mut report = Report::new(Some("front".into()));
    report.record(
        &limits,
        &Redactor::default(),
        &Exchange {
            direction: Direction::Inbound,
            port: 8080,
            method: "GET",
            path: "/v1/items",
            status: 200,
            head_ms: 3,
            host: Some("front"),
            grpc: false,
            grpc_schema: None,
            observation: Observation::default(),
        },
    );
    let report: Value = serde_json::from_str(&report.to_json().unwrap()).unwrap();
    json!({"session": "0123456789abcdef0123456789abcdef", "sequence": 1, "report": report})
        .to_string()
        .into_bytes()
}

#[test]
fn dcp_09_the_status_is_that_of_an_external_workload_with_no_kubernetes_request() {
    let front = unique("front");
    let project = Project::new();
    project.workloads(file(&[item(&front, "discovery")]));
    // A client of the controller, if it made one, would find this API server.
    let api_server = TcpListener::bind("127.0.0.1:0").unwrap();
    api_server.set_nonblocking(true).unwrap();
    let kubeconfig = project.dir.path().join("kubeconfig");
    let server = format!("http://{}", api_server.local_addr().unwrap());
    let config = json!({
        "apiVersion": "v1", "kind": "Config", "current-context": "c",
        "contexts": [{"name": "c", "context": {"cluster": "c", "user": "u"}}],
        "clusters": [{"name": "c", "cluster": {"server": server}}],
        "users": [{"name": "u", "user": {}}],
    });
    fs::write(&kubeconfig, config.to_string()).unwrap();
    let valkey = std::env::var("MIMIC_TEST_VALKEY_URL").expect("MIMIC_TEST_VALKEY_URL is set");
    let mut controller = project.spawn(&[
        ("MIMIC_VALKEY_URL", &valkey),
        ("MIMIC_STATUS_INTERVAL", "1s"),
        ("MIMIC_STATUS_POD_WINDOW", "4s"),
        // Each run leaves a deployment in the namespace `local` of the test Valkey.
        ("MIMIC_STORE_MAX_DEPLOYMENTS", "100000"),
        ("KUBECONFIG", kubeconfig.to_str().unwrap()),
    ]);
    let ui = addr_of(&mut controller, "read api listening");
    let sidecar = Sidecar {
        project: &project,
        addr: addr_of(&mut controller, "sidecar api listening"),
        server_name: "mimic-controller",
    };
    let send = |method: &str, route: &str, body: &[u8]| {
        let path = format!("/v1/workloads/{front}/{route}");
        assert_eq!(sidecar.send(method, &path, body).unwrap().status, 200);
    };
    let shown = || {
        let answer = get(ui, "/v1/resources");
        assert_eq!(answer["workloads"][0]["deployment"], front.as_str());
        let resource = answer["workloads"][0]["resources"][0].clone();
        assert_eq!(resource["kind"], "MimicWorkload");
        resource["status"].clone()
    };
    let applied = |status: &Value| {
        let condition = &status["conditions"][0];
        assert_eq!(condition["type"], "ModeApplied");
        (condition["status"].clone(), condition["reason"].clone())
    };
    let shows = |want: &str| {
        let status = shown();
        !status.is_null() && applied(&status).0 == want
    };
    send("POST", "report", &report());
    until(Duration::from_secs(4), "the mode is applied", || {
        send("GET", "egress?format=1", b"");
        shows("True")
    });
    let status = shown();
    assert_eq!(status["mode"]["instances"], 1);
    assert_eq!(status["mode"]["otherInstances"], 0);
    assert_eq!(status["mode"]["readyReplicas"], 0);
    assert_eq!(status["discovery"]["pods"], 1);
    assert_eq!(status["observedGeneration"], 1);

    until(Duration::from_secs(10), "no instance pulls", || {
        shows("False")
    });
    assert_eq!(applied(&shown()).1, "NoInstancePulls");
    // The resource view reads the conditions here.
    let view = get(ui, &format!("/v1/workloads/local/{front}/resources"));
    let condition = &view["resources"][0]["conditions"][0];
    assert_eq!(condition["reason"], "NoInstancePulls");
    assert!(api_server.accept().is_err(), "a request to the API server");
}
