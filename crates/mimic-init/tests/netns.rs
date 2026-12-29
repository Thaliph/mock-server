//! DCP-02 on the real `mimic-init` binary with `MIMIC_REDIRECT_TARGET=netns` and a fake `nft`
//! command on `PATH` (spec §7.12, §10.4, §12.52). `scripts/check-init-image.sh` checks the real
//! rules and the capabilities of each thread.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use mimic_core::redirect::{RedirectConfig, netns_rules};
use mimic_runtime::testing::{Process, run};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_mimic-init");

/// A fake `nft` that appends its arguments and its stdin to files, runs `then` and exits with `code`.
fn fake_nft(dir: &Path, then: &str, code: i32) {
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> \"{d}/nft.args\"\n/bin/cat >> \"{d}/nft.stdin\"\n{then}\nexit {code}\n",
        d = dir.display(),
    );
    let path = dir.join("nft");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn path_env(dir: &Path) -> String {
    format!("{}:/usr/bin:/bin", dir.display())
}

fn logs(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("every stdout line is JSON"))
        .collect()
}

fn netns<'a>(path: &'a str, action: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("PATH", path),
        ("MIMIC_REDIRECT_TARGET", "netns"),
        ("MIMIC_REDIRECT_ACTION", action),
        ("MIMIC_EXCLUDE_INBOUND_PORTS", "9090, 8081"),
        ("MIMIC_PROXY_UID", "2000"),
    ]
}

/// `nft -f -` ran once, with the rules for the variables of [`netns`].
fn assert_one_install(dir: &Path) {
    let args = fs::read_to_string(dir.join("nft.args")).unwrap();
    assert_eq!(args, "-f -\n");
    let stdin = fs::read_to_string(dir.join("nft.stdin")).unwrap();
    assert_eq!(
        stdin,
        netns_rules(&RedirectConfig {
            inbound_port: 15006,
            outbound_port: 15001,
            proxy_uid: 2000,
            exclude_inbound_ports: [8081, 9090].into(),
        })
    );
}

fn assert_installed_line(entries: &[Value]) {
    let installed: Vec<&Value> = entries
        .iter()
        .filter(|v| v["message"] == "redirection installed")
        .collect();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0]["level"], "INFO");
    assert_eq!(installed[0]["target"], "netns");
    assert_eq!(installed[0]["exclude_inbound_ports"], "8081,9090");
}

#[test]
fn dcp_02_install_runs_nft_once_with_the_netns_rules_and_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    fake_nft(dir.path(), "", 0);
    let path = path_env(dir.path());
    let (status, stdout, stderr) = run(BIN, &[], &netns(&path, "install"));
    assert_eq!(status.code(), Some(0), "stdout={stdout} stderr={stderr}");
    assert_one_install(dir.path());
    let entries = logs(&stdout);
    assert_installed_line(&entries);
    assert!(entries.iter().all(|v| v["message"] != "holding"));
}

#[test]
fn dcp_02_hold_installs_the_rules_then_waits_for_sigterm_and_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    fake_nft(dir.path(), "", 0);
    let path = path_env(dir.path());
    let mut process = Process::spawn(BIN, &netns(&path, "hold"));
    let holding = process.wait_log(Duration::from_secs(20), |v| v["message"] == "holding");
    assert_eq!(holding["level"], "INFO");
    assert_one_install(dir.path());
    assert_installed_line(&process.logs());

    std::thread::sleep(Duration::from_secs(2));
    // An ended child stays a zombie ("Z") until `wait_exit`.
    let status = fs::read_to_string(format!("/proc/{}/status", process.pid())).unwrap();
    assert!(status.contains("State:\tS"), "{status}");

    let sent = Instant::now();
    process.terminate();
    let status = process.wait_exit(Duration::from_secs(20));
    let took = sent.elapsed();
    assert_eq!(status.code(), Some(0));
    assert!(took < Duration::from_secs(1), "{took:?}");
}

// As PID 1, a process with no handler ignores SIGTERM: a stop during `nft` must not be lost.
#[test]
fn dcp_02_a_sigterm_during_the_installation_ends_hold_with_exit_0() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    fake_nft(
        dir.path(),
        &format!("echo > \"{}\"; sleep 1", started.display()),
        0,
    );
    let path = path_env(dir.path());
    let mut process = Process::spawn(BIN, &netns(&path, "hold"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !started.exists() {
        assert!(Instant::now() < deadline, "nft did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    process.terminate();
    let status = process.wait_exit(Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "{status}");
}

#[test]
fn dcp_02_a_failing_or_missing_nft_logs_one_error_and_exits_1() {
    for action in ["install", "hold"] {
        for missing in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = if missing {
                dir.path().display().to_string()
            } else {
                fake_nft(dir.path(), "", 1);
                path_env(dir.path())
            };
            // `run` fails the test if the process holds.
            let (status, stdout, _) = run(BIN, &[], &netns(&path, action));
            assert_eq!(status.code(), Some(1), "{action} {missing}: {stdout}");
            assert_eq!(dir.path().join("nft.args").exists(), !missing);
            let entries = logs(&stdout);
            assert_eq!(entries.len(), 1, "{action} {missing}: {stdout}");
            assert_eq!(entries[0]["level"], "ERROR");
            assert_eq!(entries[0]["target"], "netns");
            assert!(entries[0]["error"].as_str().unwrap().contains("nft"));
        }
    }
}

#[test]
fn dcp_02_the_error_holds_the_first_line_of_nft_cut_and_escaped() {
    let dir = tempfile::tempdir().unwrap();
    // 7 characters, one of them ESC, then 300 zeros: the line is cut to 200 characters.
    fake_nft(
        dir.path(),
        r"printf '\n Error:\033%0300d\nsecond line\n' 0 >&2",
        1,
    );
    let path = path_env(dir.path());
    let (status, stdout, _) = run(BIN, &[], &netns(&path, "hold"));
    assert_eq!(status.code(), Some(1));
    let entries = logs(&stdout);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["error"],
        format!(
            r"nft failed: exit status: 1: Error:\u{{1b}}{}",
            "0".repeat(193)
        )
    );
}

#[test]
fn dcp_02_invalid_variables_exit_2_before_nft_and_name_the_variable() {
    for (target, action, var, value) in [
        ("netns", "hold", "MIMIC_PROXY_UID", "0"),
        ("netns", "install", "MIMIC_PROXY_UID", "0"),
        ("netns", "hold", "MIMIC_PROXY_UID", "root"),
        ("netns", "hold", "MIMIC_APP_UIDS", "1000"),
        ("netns", "install", "MIMIC_APP_UIDS", "1000"),
        ("netns", "hold", "MIMIC_INBOUND_PORTS", "8080"),
        ("netns", "install", "MIMIC_INBOUND_PORTS", "8080"),
        ("netns", "hold", "MIMIC_EXCLUDE_INBOUND_PORTS", "80,0"),
        ("netns", "install", "MIMIC_EXCLUDE_INBOUND_PORTS", "65536"),
        ("netns", "remove", "MIMIC_REDIRECT_ACTION", "remove"),
        ("pod", "hold", "MIMIC_REDIRECT_ACTION", "hold"),
        ("host", "hold", "MIMIC_REDIRECT_ACTION", "hold"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fake_nft(dir.path(), "", 0);
        let path = path_env(dir.path());
        let mut env = vec![
            ("PATH", path.as_str()),
            ("MIMIC_REDIRECT_TARGET", target),
            ("MIMIC_REDIRECT_ACTION", action),
        ];
        // `Command::env` keeps the last value of a name.
        if target == "host" {
            env.extend([("MIMIC_PROXY_UID", "1337"), ("MIMIC_APP_UIDS", "1000")]);
        }
        env.push((var, value));
        let (status, stdout, stderr) = run(BIN, &[], &env);
        let case = format!("{target} {action} {var}={value}");
        assert_eq!(status.code(), Some(2), "{case}: {stderr}");
        assert!(
            stderr.contains(&format!("configuration: {var}")),
            "{case}: {stderr}"
        );
        assert!(stdout.is_empty(), "{case}: {stdout}");
        assert!(!dir.path().join("nft.args").exists(), "{case}");
    }
}

#[test]
fn dcp_27_check_runs_nft_in_check_mode_and_exits_0_without_holding() {
    let dir = tempfile::tempdir().unwrap();
    fake_nft(dir.path(), "", 0);
    let path = path_env(dir.path());
    let (status, stdout, stderr) = run(BIN, &[], &netns(&path, "check"));
    assert_eq!(status.code(), Some(0), "stdout={stdout} stderr={stderr}");
    assert_eq!(
        fs::read_to_string(dir.path().join("nft.args")).unwrap(),
        "-c -f -\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("nft.stdin")).unwrap(),
        netns_rules(&RedirectConfig {
            inbound_port: 15006,
            outbound_port: 15001,
            proxy_uid: 2000,
            exclude_inbound_ports: [8081, 9090].into(),
        })
    );
    let entries = logs(&stdout);
    assert_eq!(entries.len(), 1, "{stdout}");
    assert_eq!(entries[0]["level"], "INFO");
    assert_eq!(entries[0]["target"], "netns");
    assert_eq!(entries[0]["check"], "preflight");
    assert_eq!(entries[0]["nft_mode"], "check");
    assert_eq!(entries[0]["message"], "preflight passed");
}

#[test]
fn dcp_27_check_reports_missing_kernel_support_and_permissions_clearly() {
    let cases = [
        (
            "kernel",
            false,
            "netlink: Error: No such file or directory",
            "missing_nftables_kernel_support",
        ),
        (
            "perm",
            false,
            "Error: Operation not permitted",
            "missing_net_admin",
        ),
        ("missing_nft", true, "", "missing_nft_binary"),
    ];
    for (name, missing, stderr_text, expected_cause) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = if missing {
            dir.path().display().to_string()
        } else {
            fake_nft(
                dir.path(),
                &format!("printf '%s\\n' '{stderr_text}' >&2"),
                1,
            );
            path_env(dir.path())
        };
        let (status, stdout, _) = run(BIN, &[], &netns(&path, "check"));
        assert_eq!(status.code(), Some(1), "{name}: {stdout}");
        let entries = logs(&stdout);
        assert_eq!(entries.len(), 1, "{name}: {stdout}");
        assert_eq!(entries[0]["level"], "ERROR", "{name}: {stdout}");
        assert_eq!(entries[0]["target"], "netns", "{name}: {stdout}");
        assert_eq!(entries[0]["check"], "preflight", "{name}: {stdout}");
        assert_eq!(
            entries[0]["message"], "preflight failed",
            "{name}: {stdout}"
        );
        assert_eq!(entries[0]["cause"], expected_cause, "{name}: {stdout}");
        assert!(
            entries[0]["hint"].as_str().is_some_and(|h| !h.is_empty()),
            "{name}: missing hint"
        );
        assert!(
            entries[0]["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{name}: missing error"
        );
    }
}

#[test]
fn dcp_27_check_rejects_pod_and_host_targets_with_exit_2() {
    for target in ["pod", "host"] {
        let dir = tempfile::tempdir().unwrap();
        fake_nft(dir.path(), "", 0);
        let path = path_env(dir.path());
        let mut env = vec![
            ("PATH", path.as_str()),
            ("MIMIC_REDIRECT_TARGET", target),
            ("MIMIC_REDIRECT_ACTION", "check"),
        ];
        if target == "host" {
            env.extend([("MIMIC_PROXY_UID", "1337"), ("MIMIC_APP_UIDS", "1000")]);
        }
        let (status, stdout, stderr) = run(BIN, &[], &env);
        assert_eq!(status.code(), Some(2), "{target}: {stderr}");
        assert!(
            stderr.contains("configuration: MIMIC_REDIRECT_ACTION"),
            "{target}: {stderr}"
        );
        assert!(stdout.is_empty(), "{target}: {stdout}");
        assert!(!dir.path().join("nft.args").exists(), "{target}");
    }
}

#[test]
fn dcp_27_compose_preflight_script_validates_runtime_and_runs_readonly_check() {
    use std::path::PathBuf;

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/docker-compose/preflight.sh");
    let make_stub = |dir: &Path, os_type: &str, compose_ok: bool, run_code: i32, run_out: &str| {
        let stub = dir.join("fake-docker");
        let log = dir.join("docker.log");
        let compose_block = if compose_ok {
            "echo 2.30.0; exit 0"
        } else {
            "echo 'unknown shorthand flag' >&2; exit 1"
        };
        let body = format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1" in
  info) echo "{os_type}"; exit 0 ;;
  compose) {compose_block} ;;
  run)
    printf '%s\n' '{run_out}'
    exit {run_code}
    ;;
esac
exit 1
"#,
            log = log.display(),
            os_type = os_type,
            compose_block = compose_block,
            run_out = run_out.replace('\'', "'\\''"),
            run_code = run_code,
        );
        fs::write(&stub, body).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        (stub, log)
    };

    // 1. Pass case.
    let dir = tempfile::tempdir().unwrap();
    let (stub, log) = make_stub(
        dir.path(),
        "linux",
        true,
        0,
        r#"{"level":"INFO","message":"preflight passed"}"#,
    );
    let out = std::process::Command::new("bash")
        .arg(&script)
        .env("DOCKER_CMD", &stub)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = fs::read_to_string(&log).unwrap();
    let run_line = calls
        .lines()
        .find(|l| l.starts_with("run "))
        .expect("docker run called");
    for required in [
        "--rm",
        "--read-only",
        "--security-opt no-new-privileges:true",
        "--cap-drop ALL",
        "--cap-add NET_ADMIN",
        "MIMIC_REDIRECT_TARGET=netns",
        "MIMIC_REDIRECT_ACTION=check",
    ] {
        assert!(
            run_line.contains(required),
            "missing {required} in {run_line}"
        );
    }
    assert!(!run_line.contains("--privileged"));
    assert!(!run_line.contains("--network host"));

    // 2. Non-Linux runtime exits 1 before docker run.
    let dir2 = tempfile::tempdir().unwrap();
    let (stub2, log2) = make_stub(dir2.path(), "darwin", true, 0, "");
    let out2 = std::process::Command::new("bash")
        .arg(&script)
        .env("DOCKER_CMD", &stub2)
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(1));
    assert!(!fs::read_to_string(&log2).unwrap().contains("\nrun "));

    // 3. Missing docker compose exits 1 before docker run.
    let dir3 = tempfile::tempdir().unwrap();
    let (stub3, log3) = make_stub(dir3.path(), "linux", false, 0, "");
    let out3 = std::process::Command::new("bash")
        .arg(&script)
        .env("DOCKER_CMD", &stub3)
        .output()
        .unwrap();
    assert_eq!(out3.status.code(), Some(1));
    assert!(!fs::read_to_string(&log3).unwrap().contains("\nrun "));

    // 4. Failing mimic-init check exits 1 and surfaces diagnostic.
    let dir4 = tempfile::tempdir().unwrap();
    let (stub4, _) = make_stub(
        dir4.path(),
        "linux",
        true,
        1,
        r#"{"level":"ERROR","message":"preflight failed","cause":"missing_nftables_kernel_support"}"#,
    );
    let out4 = std::process::Command::new("bash")
        .arg(&script)
        .env("DOCKER_CMD", &stub4)
        .output()
        .unwrap();
    assert_eq!(out4.status.code(), Some(1));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out4.stdout),
        String::from_utf8_lossy(&out4.stderr)
    );
    assert!(combined.contains("missing_nftables_kernel_support"));
}
