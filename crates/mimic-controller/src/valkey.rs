//! Connection to Valkey, the controller's only state (spec §7, FND-06, HA-02).

use std::sync::Arc;

use redis::IntoConnectionInfo;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use mimic_runtime::config::{ConfigError, Env};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use redis::aio::MultiplexedConnection;

const CHECK_EVERY: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(2);

/// `MIMIC_VALKEY_URL` and `MIMIC_VALKEY_PASSWORD`, turned into a client. The password never
/// appears in the URL given by the operator, nor in any message.
fn client_from_env(env: &Env) -> Result<redis::Client, ConfigError> {
    const VAR: &str = "MIMIC_VALKEY_URL";
    let url = env.required(VAR)?;
    let Some((scheme, rest)) = url.split_once("://").filter(|(s, _)| *s == "redis") else {
        return Err(ConfigError::invalid(
            VAR,
            url,
            "expected redis://host:port[/db]",
        ));
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err(ConfigError::Rejected {
            var: VAR.into(),
            reason: "credentials are not allowed in the URL, set MIMIC_VALKEY_PASSWORD instead"
                .into(),
        });
    }
    if authority.is_empty() {
        return Err(ConfigError::invalid(VAR, url, "missing host"));
    }
    let full = match env.optional("MIMIC_VALKEY_PASSWORD") {
        Some(password) => format!("{scheme}://:{}@{rest}", percent_encode(password)),
        None => url.to_string(),
    };
    // The parse error may echo the URL, which now holds the password: keep only its kind.
    let invalid = |e: redis::RedisError| ConfigError::invalid(VAR, url, format!("{:?}", e.kind()));
    // Commands are small request/response pairs: no Nagle (PRX-32; redis defaults to it on).
    let info = full
        .into_connection_info()
        .map_err(invalid)?
        .set_tcp_settings(redis::io::tcp::TcpSettings::default().set_nodelay(true));
    redis::Client::open(info).map_err(invalid)
}

const SENTINELS_VAR: &str = "MIMIC_VALKEY_SENTINELS";
const MASTER_VAR: &str = "MIMIC_VALKEY_SENTINEL_MASTER";
const DEFAULT_MASTER: &str = "mimic";
const MAX_SENTINELS: usize = 8;
const MAX_MASTER: usize = 64;
/// Time for one Sentinel to answer: the next one is asked after it.
const SENTINEL_TIMEOUT: Duration = Duration::from_millis(700);
/// The longest host of a refused primary that a log line holds.
const MAX_LOGGED_HOST: usize = 64;

/// How the controller reaches Valkey: one address, or the primary that the Sentinels name
/// (spec §7.3, HA-11, HA-12).
#[derive(Clone)]
pub enum Connector {
    Direct(redis::Client),
    Sentinel(Arc<Sentinels>),
}

impl From<redis::Client> for Connector {
    fn from(client: redis::Client) -> Connector {
        Connector::Direct(client)
    }
}

/// The Sentinels of `MIMIC_VALKEY_SENTINELS`. The password never leaves this struct but in the
/// `AUTH` of a connection.
pub struct Sentinels {
    entries: Vec<(String, u16)>,
    master: String,
    password: Option<String>,
}

/// Why no connection was made.
pub enum ConnectError {
    /// A connection or a Sentinel failed; the text holds no secret.
    Failed(String),
    /// The Sentinels named a primary whose host is not one of theirs: not connected to.
    Refused { host: String },
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Failed(text) => f.write_str(text),
            ConnectError::Refused { host } => write!(f, "primary {host} is not a Sentinel host"),
        }
    }
}

impl Connector {
    /// A new connection to Valkey (to the primary, with Sentinels).
    pub async fn connect(
        &self,
        config: &redis::AsyncConnectionConfig,
    ) -> Result<MultiplexedConnection, ConnectError> {
        match self {
            Connector::Direct(client) => client
                .get_multiplexed_async_connection_with_config(config)
                .await
                .map_err(|e| ConnectError::Failed(e.to_string())),
            Connector::Sentinel(sentinels) => {
                let (host, port) = sentinels.primary().await?;
                let client = open(&host, port, sentinels.password.as_deref())?;
                client
                    .get_multiplexed_async_connection_with_config(config)
                    .await
                    .map_err(|e| ConnectError::Failed(e.to_string()))
            }
        }
    }
}

impl Sentinels {
    /// The primary that the first answering Sentinel names, if its host is a Sentinel host.
    async fn primary(&self) -> Result<(String, u16), ConnectError> {
        for (host, port) in &self.entries {
            let asked = tokio::time::timeout(SENTINEL_TIMEOUT, self.ask(host, *port)).await;
            let Ok(Ok(Some((primary, port)))) = asked else {
                continue;
            };
            if !self
                .entries
                .iter()
                .any(|(known, _)| known.eq_ignore_ascii_case(&primary))
            {
                return Err(ConnectError::Refused {
                    host: primary.chars().take(MAX_LOGGED_HOST).collect(),
                });
            }
            return Ok((primary, port));
        }
        Err(ConnectError::Failed("no Sentinel named a primary".into()))
    }

    /// `SENTINEL get-master-addr-by-name` to one Sentinel; `None` when it names no usable primary.
    /// The reply is read within [`MAX_REPLY`] bytes: a larger one is a failure of that Sentinel
    /// (#636). The redis crate buffers a reply of any announced length, so the two commands are
    /// written and read here.
    async fn ask(&self, host: &str, port: u16) -> Result<Option<(String, u16)>, ConnectError> {
        let failed = |e: std::io::Error| ConnectError::Failed(e.to_string());
        let mut stream = tokio::net::TcpStream::connect((host, port))
            .await
            .map_err(failed)?;
        stream.set_nodelay(true).map_err(failed)?;
        let mut commands = Vec::new();
        if let Some(password) = &self.password {
            resp_command(&mut commands, &["AUTH", password]);
        }
        resp_command(
            &mut commands,
            &["SENTINEL", "get-master-addr-by-name", &self.master],
        );
        stream.write_all(&commands).await.map_err(failed)?;
        let mut reader = BufReader::new(stream.take(MAX_REPLY));
        if self.password.is_some() {
            // `+OK`, or an error that tells nothing the controller needs.
            if read_line(&mut reader).await?.first() != Some(&b'+') {
                return Err(ConnectError::Failed("the Sentinel refused AUTH".into()));
            }
        }
        let head = read_line(&mut reader).await?;
        match head.as_slice() {
            b"*-1" | b"*0" => return Ok(None),
            b"*2" => {}
            [b'-', ..] => {
                return Err(ConnectError::Failed(
                    "the Sentinel answered an error".into(),
                ));
            }
            _ => {
                return Err(ConnectError::Failed(
                    "unexpected reply of the Sentinel".into(),
                ));
            }
        }
        let host = read_bulk(&mut reader).await?;
        let port = read_bulk(&mut reader).await?;
        let port = std::str::from_utf8(&port)
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p != 0);
        Ok(String::from_utf8(host).ok().zip(port))
    }
}

/// The most bytes of the answer of a Sentinel that the controller reads.
const MAX_REPLY: u64 = 1024;

fn resp_command(out: &mut Vec<u8>, args: &[&str]) {
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n{arg}\r\n", arg.len()).as_bytes());
    }
}

type Reply = BufReader<tokio::io::Take<tokio::net::TcpStream>>;

/// One line of the reply, without its `\r\n`.
async fn read_line(reader: &mut Reply) -> Result<Vec<u8>, ConnectError> {
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .await
        .map_err(|e| ConnectError::Failed(e.to_string()))?;
    if line.pop() != Some(b'\n') || line.pop() != Some(b'\r') {
        return Err(ConnectError::Failed(
            "the reply of the Sentinel is cut or over its budget".into(),
        ));
    }
    Ok(line)
}

/// One bulk string of the reply.
async fn read_bulk(reader: &mut Reply) -> Result<Vec<u8>, ConnectError> {
    let head = read_line(reader).await?;
    let length = head
        .strip_prefix(b"$")
        .and_then(|n| std::str::from_utf8(n).ok())
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| *n <= MAX_REPLY)
        .ok_or_else(|| ConnectError::Failed("unexpected reply of the Sentinel".into()))?;
    let mut bulk = vec![0; length as usize + 2];
    reader
        .read_exact(&mut bulk)
        .await
        .map_err(|e| ConnectError::Failed(e.to_string()))?;
    bulk.truncate(length as usize);
    Ok(bulk)
}

/// A client for `host:port`, with the password if any. `host` has no `@`, `/` or `:`.
fn open(host: &str, port: u16, password: Option<&str>) -> Result<redis::Client, ConnectError> {
    let url = match password {
        Some(password) => format!("redis://:{}@{host}:{port}", percent_encode(password)),
        None => format!("redis://{host}:{port}"),
    };
    // The parse error may echo the URL, which holds the password: keep only its kind.
    let invalid = |e: redis::RedisError| ConnectError::Failed(format!("{:?}", e.kind()));
    let info = url
        .into_connection_info()
        .map_err(invalid)?
        .set_tcp_settings(redis::io::tcp::TcpSettings::default().set_nodelay(true));
    redis::Client::open(info).map_err(invalid)
}

/// The connector that the environment asks for: `MIMIC_VALKEY_URL`, or `MIMIC_VALKEY_SENTINELS`
/// (HA-11). Exactly one of the two is set.
pub fn connector_from_env(env: &Env) -> Result<Connector, ConfigError> {
    match (
        env.optional("MIMIC_VALKEY_URL"),
        env.optional(SENTINELS_VAR),
    ) {
        (Some(_), Some(_)) => Err(ConfigError::Rejected {
            var: SENTINELS_VAR.into(),
            reason: "cannot be set with MIMIC_VALKEY_URL".into(),
        }),
        (None, None) => Err(ConfigError::Rejected {
            var: "MIMIC_VALKEY_URL".into(),
            reason: format!("required, unless {SENTINELS_VAR} is set"),
        }),
        (Some(_), None) => client_from_env(env).map(Connector::Direct),
        (None, Some(list)) => {
            let entries = parse_sentinels(list)?;
            let master = env.optional(MASTER_VAR).unwrap_or(DEFAULT_MASTER);
            if master.len() > MAX_MASTER
                || !master
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(ConfigError::invalid(
                    MASTER_VAR,
                    master,
                    "expected 1 to 64 characters of a-z, A-Z, 0-9, '.', '_' and '-'",
                ));
            }
            Ok(Connector::Sentinel(Arc::new(Sentinels {
                entries,
                master: master.to_string(),
                password: env.optional("MIMIC_VALKEY_PASSWORD").map(str::to_string),
            })))
        }
    }
}

/// `host:port,host:port`: 1 to 8 entries, no credentials.
fn parse_sentinels(list: &str) -> Result<Vec<(String, u16)>, ConfigError> {
    if list.contains('@') {
        return Err(ConfigError::Rejected {
            var: SENTINELS_VAR.into(),
            reason: "credentials are not allowed, set MIMIC_VALKEY_PASSWORD instead".into(),
        });
    }
    let invalid = |reason: &str| ConfigError::invalid(SENTINELS_VAR, list, reason);
    let entries: Vec<&str> = list.split(',').map(str::trim).collect();
    if entries.len() > MAX_SENTINELS {
        return Err(invalid("expected 1 to 8 entries"));
    }
    entries
        .into_iter()
        .map(|entry| {
            let (host, port) = entry
                .rsplit_once(':')
                .ok_or_else(|| invalid("expected host:port entries"))?;
            let host_ok = !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
            let port = port.parse::<u16>().ok().filter(|p| *p != 0);
            match (host_ok, port) {
                (true, Some(port)) => Ok((host.to_string(), port)),
                _ => Err(invalid("expected host:port entries, port 1 to 65535")),
            }
        })
        .collect()
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `mimic_valkey_up` (spec §9): 1 while the last `PING` got an answer, else 0.
#[derive(Clone)]
pub struct ValkeyMetrics {
    up: Gauge,
}

impl ValkeyMetrics {
    pub fn register(registry: &mut Registry) -> ValkeyMetrics {
        let metrics = ValkeyMetrics {
            up: Gauge::default(),
        };
        registry.register(
            "valkey_up",
            "1 when the last PING to Valkey got an answer, else 0",
            metrics.up.clone(),
        );
        metrics
    }
}

/// Pings Valkey every second, keeps the result in `mimic_valkey_up` and logs each transition
/// once. The readiness of the controller does not depend on it (FND-06, HA-02).
pub fn spawn_health(connector: Connector, metrics: ValkeyMetrics) {
    tokio::spawn(async move {
        let mut conn: Option<MultiplexedConnection> = None;
        let mut reported: Option<bool> = None;
        loop {
            let result = ping(&connector, &mut conn).await;
            let up = result.is_ok();
            metrics.up.set(i64::from(up));
            if reported != Some(up) {
                match result {
                    Ok(()) => tracing::info!("valkey reachable"),
                    Err(error) => tracing::warn!(%error, "valkey unreachable"),
                }
                reported = Some(up);
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// `PING`; with Sentinels also `ROLE`, which must say `master`: a replica answers `PING` too, and
/// a stale Sentinel can name one (HA-12). An error reply (`READONLY` included) is down.
async fn check(connector: &Connector, conn: &mut MultiplexedConnection) -> redis::RedisResult<()> {
    redis::cmd("PING").query_async::<String>(conn).await?;
    if matches!(connector, Connector::Sentinel(_)) {
        let role: redis::Value = redis::cmd("ROLE").query_async(conn).await?;
        let primary = matches!(&role, redis::Value::Array(items) if matches!(
            items.first(),
            Some(redis::Value::BulkString(name)) if name.as_slice() == b"master"
        ) || matches!(
            items.first(),
            Some(redis::Value::SimpleString(name)) if name == "master"
        ));
        if !primary {
            return Err(redis::RedisError::from((
                redis::ErrorKind::Server(redis::ServerErrorKind::ReadOnly),
                "the node is not a primary",
            )));
        }
    }
    Ok(())
}

async fn ping(
    connector: &Connector,
    conn: &mut Option<MultiplexedConnection>,
) -> Result<(), String> {
    if conn.is_none() {
        let config = redis::AsyncConnectionConfig::new();
        let fresh = tokio::time::timeout(TIMEOUT, connector.connect(&config))
            .await
            .map_err(|_| "connection timed out".to_string())?
            .map_err(|e| e.to_string())?;
        *conn = Some(fresh);
    }
    let Some(c) = conn.as_mut() else {
        unreachable!()
    };
    let reply = tokio::time::timeout(TIMEOUT, check(connector, c)).await;
    match reply {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            *conn = None;
            Err(e.to_string())
        }
        Err(_) => {
            *conn = None;
            Err("PING timed out".to_string())
        }
    }
}
