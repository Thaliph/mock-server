//! VM-02 and VM-03 on the real `mimic-init` binary with `MIMIC_REDIRECT_TARGET=host` and a fake
//! `nft` command on `PATH` (spec §7.11, §10.4, §12.50).

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mimic_core::redirect::{HostRedirectConfig, host_rules};
use mimic_runtime::testing::run;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_mimic-init");

fn fake_nft(dir: &Path, code: i32, stderr_text: &str) {
    let script = format!(
        "#!/bin/sh\necho \"$@\" > \"{d}/nft.args\"\n/bin/cat > \"{d}/nft.stdin\"\nprintf '%s' '{stderr}' >&2\nexit {code}\n",
        d = dir.display(),
        stderr = stderr_text.replace('\'', "'\\''"),
    );
    let path = dir.join("nft");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn logs(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("every stdout line is JSON"))
        .collect()
}

fn path_env(dir: &Path) -> String {
    format!("{}:/usr/bin:/bin", dir.display())
}

fn host_base(path: &str) -> Vec<(&str, &str)> {
    vec![
        ("PATH", path),
        ("MIMIC_REDIRECT_TARGET", "host"),
        ("MIMIC_PROXY_UID", "1337"),
        ("MIMIC_APP_UIDS", "1000,1001"),
    ]
}

#[test]
fn vm_02_invalid_host_variables_exit_2_naming_var_without_value() {
    let uids_17 = (1000..1017)
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let ports_257 = (8000..8257)
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let cases: Vec<(&str, Option<&str>, &str)> = vec![
        ("MIMIC_APP_UIDS", None, ""),
        ("MIMIC_APP_UIDS", Some(""), ""),
        ("MIMIC_APP_UIDS", Some(&uids_17), "1016"),
        ("MIMIC_APP_UIDS", Some("0"), "0"),
        ("MIMIC_APP_UIDS", Some("1000,1337"), "1337"),
        ("MIMIC_APP_UIDS", Some("not-a-uid"), "not-a-uid"),
        ("MIMIC_PROXY_UID", None, ""),
        ("MIMIC_PROXY_UID", Some("0"), "0"),
        ("MIMIC_PROXY_UID", Some("bad-proxy"), "bad-proxy"),
        ("MIMIC_INBOUND_PORTS", Some(&ports_257), "8256"),
        ("MIMIC_INBOUND_PORTS", Some("0"), "0"),
        ("MIMIC_INBOUND_PORTS", Some("65536"), "65536"),
        ("MIMIC_INBOUND_PORTS", Some("15001"), "15001"),
        ("MIMIC_INBOUND_PORTS", Some("15006"), "15006"),
        ("MIMIC_INBOUND_PORTS", Some("15100"), "15100"),
        ("MIMIC_INBOUND_PORTS", Some("bad-port"), "bad-port"),
        (
            "MIMIC_REDIRECT_ACTION",
            Some("bogus-action"),
            "bogus-action",
        ),
        (
            "MIMIC_REDIRECT_TARGET",
            Some("bogus-target"),
            "bogus-target",
        ),
    ];

    for (var, val, forbidden_in_msg) in cases {
        let dir = tempfile::tempdir().unwrap();
        fake_nft(dir.path(), 0, "");
        let path = path_env(dir.path());
        let mut env = host_base(&path);
        env.retain(|(k, _)| *k != var);
        if let Some(v) = val {
            env.push((var, v));
        }
        let (status, stdout, stderr) = run(BIN, &[], &env);
        assert_eq!(status.code(), Some(2), "{var}: expected exit 2");
        assert!(stderr.contains(var), "{var}: stderr must name the variable");
        if !forbidden_in_msg.is_empty() {
            assert!(
                !stderr.contains(forbidden_in_msg),
                "{var}: stderr must not echo the value"
            );
        }
        assert!(
            !dir.path().join("nft.args").exists(),
            "{var}: must not invoke nft on invalid config"
        );
        assert!(stdout.is_empty(), "{var}: stdout must be empty on exit 2");
    }

    // MIMIC_REDIRECT_ACTION=remove with target pod exits 2.
    let dir = tempfile::tempdir().unwrap();
    fake_nft(dir.path(), 0, "");
    let path = path_env(dir.path());
    let (status, stdout, stderr) = run(
        BIN,
        &[],
        &[
            ("PATH", &path),
            ("MIMIC_REDIRECT_TARGET", "pod"),
            ("MIMIC_REDIRECT_ACTION", "remove"),
        ],
    );
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("MIMIC_REDIRECT_ACTION"));
    assert!(!stderr.contains("remove"));
    assert!(!dir.path().join("nft.args").exists());
    assert!(stdout.is_empty());
}

#[test]
fn vm_03_install_runs_nft_once_with_host_rules_and_logs_fields() {
    let dir = tempfile::tempdir().unwrap();
    fake_nft(dir.path(), 0, "");
    let path = path_env(dir.path());
    let mut env = host_base(&path);
    env.push(("MIMIC_INBOUND_PORTS", "9090, 8080"));
    env.push(("EXTRA_ENV_SECRET", "canary-env-9876"));

    let (status, stdout, stderr) = run(BIN, &[], &env);
    assert_eq!(status.code(), Some(0), "stdout={stdout} stderr={stderr}");
    assert!(!stdout.contains("canary-env-"));
    assert!(!stderr.contains("canary-env-"));

    let args = fs::read_to_string(dir.path().join("nft.args")).unwrap();
    assert_eq!(args.trim(), "-f -");
    let stdin = fs::read_to_string(dir.path().join("nft.stdin")).unwrap();
    let expected = host_rules(&HostRedirectConfig {
        inbound_port: 15006,
        outbound_port: 15001,
        inbound_ports: BTreeSet::from([8080, 9090]),
        app_uids: BTreeSet::from([1000, 1001]),
    });
    assert_eq!(stdin, expected);

    let entries = logs(&stdout);
    let installed: Vec<&Value> = entries
        .iter()
        .filter(|v| v["message"] == "redirection installed")
        .collect();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0]["level"], "INFO");
    assert_eq!(installed[0]["target"], "host");
    assert_eq!(installed[0]["inbound_ports"], "8080,9090");
    assert_eq!(installed[0]["app_uids"], "1000,1001");
}

#[test]
fn vm_03_remove_deletes_table_and_treats_absent_table_as_success() {
    for (code, err_text) in [
        (0, ""),
        (
            1,
            "Error: Could not process rule: No such file or directory\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fake_nft(dir.path(), code, err_text);
        let path = path_env(dir.path());
        let (status, stdout, stderr) = run(
            BIN,
            &[],
            &[
                ("PATH", &path),
                ("MIMIC_REDIRECT_TARGET", "host"),
                ("MIMIC_REDIRECT_ACTION", "remove"),
                ("EXTRA_ENV_SECRET", "canary-rm-4321"),
            ],
        );
        assert_eq!(status.code(), Some(0), "stdout={stdout} stderr={stderr}");
        assert!(!stdout.contains("canary-rm-"));
        assert!(!stderr.contains("canary-rm-"));
        let args = fs::read_to_string(dir.path().join("nft.args")).unwrap();
        assert_eq!(args.trim(), "delete table inet mimic");

        let entries = logs(&stdout);
        let removed: Vec<&Value> = entries
            .iter()
            .filter(|v| v["message"] == "redirection removed")
            .collect();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0]["level"], "INFO");
        assert_eq!(removed[0]["target"], "host");
    }
}

#[test]
fn vm_03_missing_or_failing_nft_logs_one_error_and_exits_1() {
    // 1. nft missing from PATH
    let dir = tempfile::tempdir().unwrap();
    let mut env = host_base(dir.path().to_str().unwrap());
    env.push(("EXTRA_ENV_SECRET", "canary-miss-5555"));
    let (status, stdout, stderr) = run(BIN, &[], &env);
    assert_eq!(status.code(), Some(1));
    assert!(!stdout.contains("canary-miss-"));
    assert!(!stderr.contains("canary-miss-"));
    let errs: Vec<Value> = logs(&stdout)
        .into_iter()
        .filter(|v| v["level"] == "ERROR")
        .collect();
    assert_eq!(errs.len(), 1);
    assert!(
        errs[0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("nft"),
        "expected error mentioning nft"
    );
    assert!(!stdout.contains("redirection installed"));

    // 2. nft exits with non-missing-table error on remove
    let dir2 = tempfile::tempdir().unwrap();
    fake_nft(dir2.path(), 1, "Error: Operation not permitted\n");
    let path2 = path_env(dir2.path());
    let (status2, stdout2, _) = run(
        BIN,
        &[],
        &[
            ("PATH", &path2),
            ("MIMIC_REDIRECT_TARGET", "host"),
            ("MIMIC_REDIRECT_ACTION", "remove"),
        ],
    );
    assert_eq!(status2.code(), Some(1));
    assert!(dir2.path().join("nft.args").exists());
    let errs2: Vec<Value> = logs(&stdout2)
        .into_iter()
        .filter(|v| v["level"] == "ERROR")
        .collect();
    assert_eq!(errs2.len(), 1);
    assert_eq!(
        errs2[0]["error"],
        "nft failed: exit status: 1: Error: Operation not permitted"
    );
    assert!(!stdout2.contains("redirection removed"));

    // 3. nft exits 1 on install
    let dir3 = tempfile::tempdir().unwrap();
    fake_nft(dir3.path(), 1, "Error: syntax error\n");
    let path3 = path_env(dir3.path());
    let (status3, stdout3, _) = run(BIN, &[], &host_base(&path3));
    assert_eq!(status3.code(), Some(1));
    assert!(dir3.path().join("nft.args").exists());
    let errs3: Vec<Value> = logs(&stdout3)
        .into_iter()
        .filter(|v| v["level"] == "ERROR")
        .collect();
    assert_eq!(errs3.len(), 1);
    assert_eq!(
        errs3[0]["error"],
        "nft failed: exit status: 1: Error: syntax error"
    );
    assert!(!stdout3.contains("redirection installed"));
}
