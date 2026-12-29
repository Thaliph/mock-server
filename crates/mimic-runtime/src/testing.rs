//! Helpers for integration tests that start a real mimic binary (feature `testing`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// A mimic process started for a test, with its stdout lines collected.
pub struct Process {
    child: Child,
    stdout: Receiver<String>,
    lines: Vec<String>,
}

impl Process {
    /// Starts `bin` with only `PATH` and the given variables in its environment.
    pub fn spawn(bin: &str, env: &[(&str, &str)]) -> Process {
        Process::spawn_args(bin, &[], env)
    }

    /// [`Process::spawn`] with `args`.
    pub fn spawn_args(bin: &str, args: &[&str], env: &[(&str, &str)]) -> Process {
        let mut command = Command::new(bin);
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            command.env(k, v);
        }
        let mut child = command.spawn().expect("binary starts");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Process {
            child,
            stdout: rx,
            lines: Vec::new(),
        }
    }

    /// Waits for the first log line (parsed as JSON) that satisfies `pred`.
    pub fn wait_log(&mut self, timeout: Duration, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(found) = self.logs().into_iter().find(|v| pred(v)) {
            return found;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.stdout.recv_timeout(left) {
                Ok(line) => {
                    self.lines.push(line.clone());
                    if let Ok(v) = serde_json::from_str::<Value>(&line)
                        && pred(&v)
                    {
                        return v;
                    }
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                    panic!(
                        "no matching log line; stdout so far:\n{}",
                        self.lines.join("\n")
                    )
                }
            }
        }
    }

    /// Waits for the "admin listening" line and returns the bound address.
    pub fn admin_addr(&mut self) -> SocketAddr {
        self.addr_of("admin listening")
    }

    /// Waits for the line `message` of a listener and returns the bound address.
    pub fn addr_of(&mut self, message: &str) -> SocketAddr {
        let line = self.wait_log(Duration::from_secs(10), |v| v["message"] == message);
        line["addr"].as_str().expect("addr field").parse().unwrap()
    }

    /// Raw stdout lines received so far.
    pub fn lines(&mut self) -> &[String] {
        while let Ok(line) = self.stdout.try_recv() {
            self.lines.push(line);
        }
        &self.lines
    }

    /// Stdout lines received so far that parse as JSON.
    pub fn logs(&mut self) -> Vec<Value> {
        self.lines()
            .iter()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Process id of the child.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Sends `SIGTERM`.
    pub fn terminate(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Waits for the process to exit, then drains its stdout.
    pub fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // The reader thread ends with the pipe; give it a moment to deliver the tail.
                thread::sleep(Duration::from_millis(50));
                self.lines();
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "process still running after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads `pipe` to its end on a thread; the text comes through the channel.
fn read_all(mut pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

/// Runs `bin` to completion and returns its exit status, stdout and stderr.
pub fn run(bin: &str, args: &[&str], env: &[(&str, &str)]) -> (ExitStatus, String, String) {
    run_within(bin, args, env, Duration::from_secs(60))
}

/// Like [`run`]: kills `bin` and fails the test when it is still running after `timeout`.
pub fn run_within(
    bin: &str,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> (ExitStatus, String, String) {
    let mut command = Command::new(bin);
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        command.env(k, v);
    }
    // Its own process group, so that the deadline can kill the grandchildren too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().expect("binary runs");
    // The pipes are read on threads, so that a full pipe cannot block the child.
    let stdout = read_all(child.stdout.take().expect("piped"));
    let stderr = read_all(child.stderr.take().expect("piped"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            panic!("process still running after {timeout:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    // A grandchild that keeps a pipe open must not hold the test past the deadline either; the
    // pipes get a short minimum wait, so that a process that ends just before it is not failed.
    let output_until = deadline.max(Instant::now() + Duration::from_secs(1));
    let mut output = |rx: Receiver<String>| {
        rx.recv_timeout(output_until.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| {
                kill_group(&mut child);
                panic!("output still open after {timeout:?}")
            })
    };
    (status, output(stdout), output(stderr))
}

/// Kills `child` and, where the platform allows, its whole process group; reaps `child`.
fn kill_group(child: &mut Child) {
    // `kill(1)` instead of `libc::kill`: the crate has no `unsafe` and no `libc`.
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// Minimal HTTP/1.1 GET; returns the status code and the body.
pub fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status line");
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// Polls `GET path` until it answers `want` or the timeout expires.
pub fn wait_status(addr: SocketAddr, path: &str, want: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last = 0;
    while Instant::now() < deadline {
        last = http_get(addr, path).0;
        if last == want {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("GET {path}: wanted {want}, last status {last}");
}

/// DCP-12 (spec §7.12 "Health checks"): `bin --ready` probes `/readyz` on `MIMIC_ADMIN_ADDR`.
pub fn check_ready_flag(bin: &str) {
    // Exit code, stdout and the request the server got, with `admin` as `MIMIC_ADMIN_ADDR`.
    // A `pace` of zero sends the answer at once, else one byte each `pace`.
    let probe = |listen: &str, admin: &str, status: Option<u16>, pace: Duration| {
        let listener = TcpListener::bind(listen).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
            match status {
                Some(status) => {
                    let answer = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\n\r\n");
                    let size = if pace.is_zero() { answer.len() } else { 1 };
                    for chunk in answer.as_bytes().chunks(size) {
                        if stream.write_all(chunk).is_err() {
                            break;
                        }
                        thread::sleep(pace);
                    }
                }
                // No answer: hold the connection until the client leaves.
                None => {
                    let _ = stream.read_to_end(&mut Vec::new());
                }
            }
        });
        // None of the other variables is read, so their invalid values change nothing.
        let admin = admin.replace("PORT", &port);
        let env = [
            ("MIMIC_ADMIN_ADDR", admin.as_str()),
            ("MIMIC_LOG", "a==b"),
            ("MIMIC_ROLE", "bogus"),
            ("MIMIC_SHUTDOWN_GRACE", "bogus"),
        ];
        let (status, out, _) = run_within(bin, &["--ready"], &env, Duration::from_secs(3));
        let request = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        (status.code(), out, request.replace(&port, "PORT"))
    };
    for (listen, admin, status, code, host) in [
        ("127.0.0.1:0", "127.0.0.1:PORT", Some(200), 0, "127.0.0.1"),
        ("127.0.0.1:0", "127.0.0.1:PORT", Some(503), 1, "127.0.0.1"),
        ("127.0.0.1:0", "127.0.0.1:PORT", None, 1, "127.0.0.1"),
        // An unspecified address becomes the loopback address of the same family. Linux would
        // connect to it too, so the `Host` of the request tells what was used.
        ("127.0.0.1:0", "0.0.0.0:PORT", Some(200), 0, "127.0.0.1"),
        ("[::1]:0", "[::]:PORT", Some(200), 0, "[::1]"),
    ] {
        let (got, out, request) = probe(listen, admin, status, Duration::ZERO);
        assert_eq!(got, Some(code), "{admin} {status:?}");
        assert_eq!(out, "", "{admin} {status:?}: nothing on stdout");
        assert!(
            request.starts_with("GET /readyz HTTP/1.1\r\n")
                && request.contains(&format!("\r\nHost: {host}:PORT\r\n")),
            "{admin} {status:?}: request {request:?}"
        );
    }
    // One deadline for the exchange, not one for each read: this `200` takes 6 s to arrive.
    let pace = Duration::from_millis(500);
    let (got, out, _) = probe("127.0.0.1:0", "127.0.0.1:PORT", Some(200), pace);
    assert_eq!((got, out.as_str()), (Some(1), ""), "trickled answer");
    // An invalid address is an invalid configuration (spec §10).
    let env = [("MIMIC_ADMIN_ADDR", "bogus")];
    let (status, out, err) = run_within(bin, &["--ready"], &env, Duration::from_secs(3));
    assert_eq!(
        (status.code(), out.as_str()),
        (Some(2), ""),
        "invalid address"
    );
    assert!(
        err.contains("MIMIC_ADMIN_ADDR"),
        "the message names the variable"
    );
    // Nothing listens: the port of a listener that is gone.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let env = [("MIMIC_ADMIN_ADDR", closed.as_str())];
    let (status, out, _) = run_within(bin, &["--ready"], &env, Duration::from_secs(3));
    assert_eq!(
        (status.code(), out.as_str()),
        (Some(1), ""),
        "nothing listens"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "still running after")]
    fn fnd_01_run_fails_a_process_that_outlives_its_deadline() {
        run_within("sleep", &["3"], &[], Duration::from_millis(300));
    }

    #[test]
    fn fnd_01_run_returns_the_status_and_output_of_a_process_that_ends_in_time() {
        let (status, stdout, stderr) = run_within(
            "sh",
            &["-c", "echo out; echo err >&2; exit 2"],
            &[],
            Duration::from_secs(10),
        );
        assert_eq!(status.code(), Some(2));
        assert_eq!(stdout, "out\n");
        assert_eq!(stderr, "err\n");
    }

    #[test]
    fn fnd_01_run_gives_the_process_no_stdin() {
        let (_, stdout, _) = run_within(
            "sh",
            &["-c", "readlink /proc/self/fd/0"],
            &[],
            Duration::from_secs(10),
        );
        assert_eq!(stdout, "/dev/null\n");
    }

    #[test]
    #[should_panic(expected = "output still open after")]
    fn fnd_01_run_fails_when_a_grandchild_keeps_the_pipes_open_past_the_deadline() {
        run_within(
            "sh",
            &["-c", "sleep 3 & echo started"],
            &[],
            Duration::from_millis(500),
        );
    }

    /// Runs `script` under `run_within` with `$PIDFILE` set; returns the panic message and the
    /// pid the script wrote to `$PIDFILE`.
    fn run_failing(name: &str, script: &str, timeout: Duration) -> (String, u32) {
        let pidfile = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let path = pidfile.to_str().unwrap().to_string();
        let started = Instant::now();
        let failed = std::panic::catch_unwind(|| {
            run_within("sh", &["-c", script], &[("PIDFILE", &path)], timeout)
        })
        .expect_err("the deadline fails the call");
        assert!(started.elapsed() < Duration::from_secs(10));
        let message = failed
            .downcast_ref::<String>()
            .cloned()
            .expect("panic message");
        let pid = std::fs::read_to_string(&pidfile)
            .expect("script wrote its pid")
            .trim()
            .parse()
            .expect("pid");
        let _ = std::fs::remove_file(&pidfile);
        (message, pid)
    }

    /// True once `pid` is gone; a zombie that nobody reaped yet counts as gone.
    fn gone(pid: u32) -> bool {
        for _ in 0..100 {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => return true,
                Ok(stat)
                    if stat
                        .rsplit_once(')')
                        .is_some_and(|(_, r)| r.starts_with(" Z")) =>
                {
                    return true;
                }
                Ok(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
        false
    }

    #[test]
    fn fnd_01_run_kills_the_grandchildren_at_the_deadline() {
        let (message, pid) = run_failing(
            "fnd01-running",
            "sleep 300 & echo $! > $PIDFILE; wait",
            Duration::from_millis(500),
        );
        assert!(message.contains("still running after"), "{message}");
        assert!(gone(pid), "grandchild {pid} outlives the call");
    }

    #[test]
    fn fnd_01_run_kills_a_grandchild_that_keeps_the_pipes_open() {
        let (message, pid) = run_failing(
            "fnd01-open",
            "sleep 300 & echo $! > $PIDFILE",
            Duration::from_millis(500),
        );
        assert!(message.contains("output still open after"), "{message}");
        assert!(gone(pid), "grandchild {pid} outlives the call");
    }

    #[test]
    fn fnd_01_run_waits_for_the_pipes_of_a_process_that_ends_just_before_the_deadline() {
        // Ends at 0.3 s of 0.5 s; the grandchild closes the pipes at 0.7 s: 0.2 s past the deadline,
        // 0.6 s before the 1 s minimum wait ends.
        let (status, stdout, _) = run_within(
            "sh",
            &["-c", "(sleep 0.7; echo late) & sleep 0.3"],
            &[],
            Duration::from_millis(500),
        );
        assert!(status.success());
        assert_eq!(stdout, "late\n");
    }
}
