//! The discovery store (spec §7.3): the only code that reads or writes the `mimic:v1:` keys.
//!
//! A push reaches `Store::push` already checked, re-redacted and stamped (`mimic-core`). Within
//! a replica one writer per deployment merges the pushes that queued while it wrote (group
//! commit); at most `MAX_WRITERS` deployments are written at once. A write reads the stored
//! report, its `version` and the `:seq` fields, merges in memory, then runs one Lua script that
//! writes only if those are still what was read (compare-and-set), so a push is applied once
//! whichever replica receives it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mimic_core::discovery::paths::Paths;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Limits, Report};
use mimic_core::discovery::status::Meta as StatusMeta;
use mimic_core::discovery::store::{Kind, Refusal, SampleResult, drop_expired, merge_bounded_json};
use mimic_core::mock::{MissingCalls, valid_asset_digest};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::{Registry, Unit};
use redis::aio::MultiplexedConnection;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot};

use crate::valkey::{ConnectError, Connector};
use crate::workloads::WorkloadCache;

pub mod load;

/// The sorted set of the deployments with data (spec §8).
const WORKLOADS_KEY: &str = "mimic:v1:workloads";

/// Deployments written at once per replica (memory bound).
const MAX_WRITERS: usize = 2;
/// `:pulls` writes in flight at once; a pull over that is not recorded (spec §7.7).
const MAX_PULL_WRITES: usize = 16;
/// Attempts of one write before `503`.
const ATTEMPTS: u32 = 5;
const BACKOFF_MS: std::ops::RangeInclusive<u64> = 10..=100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest sequence a sidecar may send: what a JSON number holds exactly.
const MAX_SEQUENCE: u64 = 1 << 53;
const DAY_SECS: u64 = 86_400;
/// Lifetime of the `:pods` and `:seq` fields, at most.
const FIELD_TTL_MS: u64 = DAY_SECS * 1000;

/// A staged write that never reached its script (a crash, a lost connection) is gone after this.
const STAGE_TTL_MS: u64 = 60_000;
/// The bytes of a staged key sent per command: what redis-rs copies at once. A write whose
/// stage is not whole (the expiry cannot pass between two commands of one writer: each renews it)
/// is refused by the script.
const STAGE_CHUNK: usize = 1 << 20;

/// The report and the outbound part are staged under temporary keys, `SET` then `APPEND`ed in
/// chunks so that the command never holds a copy of a whole part (#339); this script checks their
/// lengths and `RENAME`s them into place with the version check, in one atomic step: a reader
/// sees the old value or the new one, never a part of it. Every refusal deletes them.
const WRITE: &str = r"
local function refuse(code)
  redis.call('DEL', KEYS[8], KEYS[9], KEYS[11])
  return code
end
local n_pods = tonumber(ARGV[14])
local seq_at = 15 + n_pods
local n_seq = tonumber(ARGV[seq_at])
local out_at = seq_at + 1 + n_seq * 3
local grpc_len = ARGV[out_at + 2]
local current = redis.call('HGET', KEYS[2], 'version')
if (current or '0') ~= ARGV[1] then return refuse(0) end
for i = 0, n_seq - 1 do
  local at = seq_at + 1 + i * 3
  if (redis.call('HGET', KEYS[4], ARGV[at]) or '') ~= ARGV[at + 1] then return refuse(0) end
end
if redis.call('STRLEN', KEYS[8]) ~= tonumber(ARGV[8]) then return refuse(0) end
if ARGV[out_at] ~= '' and redis.call('STRLEN', KEYS[9]) ~= tonumber(ARGV[out_at]) then
  return refuse(0)
end
if grpc_len ~= '' and redis.call('STRLEN', KEYS[11]) ~= tonumber(grpc_len) then
  return refuse(0)
end
local ttl = tonumber(ARGV[2])
local field_ttl = tonumber(ARGV[3])
local now = tonumber(ARGV[4])
local floor = tostring(now - ttl)
redis.call('ZREMRANGEBYSCORE', KEYS[5], '-inf', floor)
redis.call('ZREMRANGEBYSCORE', KEYS[6], '-inf', floor)
if not redis.call('ZSCORE', KEYS[5], ARGV[7])
   and redis.call('ZCARD', KEYS[5]) >= tonumber(ARGV[5]) then
  return refuse(-1)
end
redis.call('RENAME', KEYS[8], KEYS[1])
redis.call('PEXPIRE', KEYS[1], ttl)
if ARGV[out_at] ~= '' then
  redis.call('RENAME', KEYS[9], KEYS[7])
  redis.call('PEXPIRE', KEYS[7], ttl)
else
  redis.call('DEL', KEYS[7])
end
if grpc_len ~= '' then
  redis.call('RENAME', KEYS[11], KEYS[10])
  redis.call('PEXPIRE', KEYS[10], ttl)
  redis.call('HSET', KEYS[2], 'grpc_digest', ARGV[out_at + 3])
else
  redis.call('DEL', KEYS[10])
  redis.call('HDEL', KEYS[2], 'grpc_digest')
end
local version = redis.call('HINCRBY', KEYS[2], 'version', 1)
redis.call('HSET', KEYS[2], 'updated', now, 'exchanges', ARGV[9],
  'endpoints_inbound', ARGV[10], 'endpoints_outbound', ARGV[11],
  'sample_bytes', ARGV[12], 'report_bytes', ARGV[13],
  'outbound_digest', version .. ':' .. ARGV[out_at + 1],
  'redaction_digest', ARGV[out_at + 4])
redis.call('PEXPIRE', KEYS[2], ttl)
for i = 15, 14 + n_pods do
  redis.call('HSET', KEYS[3], ARGV[i], now)
  redis.call('HPEXPIRE', KEYS[3], field_ttl, 'FIELDS', 1, ARGV[i])
end
for i = 0, n_seq - 1 do
  local at = seq_at + 1 + i * 3
  if ARGV[at + 2] ~= '' then
    redis.call('HSET', KEYS[4], ARGV[at], ARGV[at + 2])
    redis.call('HPEXPIRE', KEYS[4], field_ttl, 'FIELDS', 1, ARGV[at])
  end
end
redis.call('ZADD', KEYS[5], now, ARGV[7])
redis.call('PEXPIRE', KEYS[5], ttl)
redis.call('ZADD', KEYS[6], now, ARGV[6] .. '/' .. ARGV[7])
redis.call('PEXPIRE', KEYS[6], ttl)
local sess_at = out_at + 5
local n_open = tonumber(ARGV[sess_at])
for i = 1, n_open do
  local field = ARGV[sess_at + i]
  redis.call('HSET', KEYS[12], field, now)
  redis.call('HPEXPIRE', KEYS[12], field_ttl, 'FIELDS', 1, field)
end
local close_always_at = sess_at + 1 + n_open
local n_close_always = tonumber(ARGV[close_always_at])
for i = 1, n_close_always do
  redis.call('HDEL', KEYS[12], ARGV[close_always_at + i])
end
local close_if_open_at = close_always_at + 1 + n_close_always
local n_close_if_open = tonumber(ARGV[close_if_open_at])
local hdel_closed = 0
for i = 1, n_close_if_open do
  hdel_closed = hdel_closed + redis.call('HDEL', KEYS[12], ARGV[close_if_open_at + i])
end
if redis.call('EXISTS', KEYS[12]) == 1 then
  redis.call('PEXPIRE', KEYS[12], ttl)
end
return 1 + hdel_closed
";

/// Atomic sweep of open discovery sessions across replicas (spec §7.3, §7.4, SHP-02).
/// Removes `<pod>/<session>` entries older than `ARGV[1]` (`cutoff_ms`) whose `<pod>` has no
/// `:pulls` timestamp `>= cutoff_ms`, and returns the removed field names.
const SWEEP_SESSIONS: &str = r"
local cutoff = tonumber(ARGV[1])
local entries = redis.call('HGETALL', KEYS[1])
local expired = {}
for i = 1, #entries, 2 do
  local field = entries[i]
  local ts = tonumber(entries[i + 1])
  if not ts or ts < cutoff then
    local slash = string.find(field, '/', 1, true)
    local alive = false
    if slash then
      local pod = string.sub(field, 1, slash - 1)
      local pull = redis.call('HGET', KEYS[2], pod) or redis.call('HGET', KEYS[2], 'vm:' .. pod)
      if pull then
        local pull_ms = tonumber(string.match(pull, '^%S+ (%d+)$') or string.match(pull, '^%S+ (%d+) %S+$'))
        if pull_ms and pull_ms >= cutoff then
          alive = true
        end
      end
    end
    if not alive then
      if redis.call('HDEL', KEYS[1], field) == 1 then
        table.insert(expired, field)
      end
    end
  end
end
return expired
";

/// What a pull that carries `mock` does to the data of its deployment (spec §7.7): refreshes
/// the four data keys and the two index entries, only while the deployment is in the index with
/// a score that is not older than the TTL. It adds nothing to an index, so that the deployments
/// that count against `MIMIC_STORE_MAX_DEPLOYMENTS` are those that a push put there.
const KEEP_MOCK: &str = r"
local ttl = tonumber(ARGV[1])
local now = tonumber(ARGV[2])
local at = redis.call('ZSCORE', KEYS[5], ARGV[3])
if not at or tonumber(at) < now - ttl then return 0 end
for i = 1, 4 do
  redis.call('PEXPIRE', KEYS[i], ttl)
end
redis.call('ZADD', KEYS[5], 'XX', 'GT', now, ARGV[3])
redis.call('PEXPIRE', KEYS[5], ttl)
redis.call('ZADD', KEYS[6], 'XX', 'GT', now, ARGV[4])
redis.call('PEXPIRE', KEYS[6], ttl)
return 1
";

/// The most pods of a deployment whose missing calls are held (#1027).
const MAX_MISSING_PODS: u64 = 64;

/// Replaces the field of a pod in `:missing`, or removes it for an empty value. `KEYS[2]` is the
/// index of the deployments of the namespace that have a list. Returns, with no change, 0 for a
/// new pod when the hash holds `ARGV[3]` pods, and -1 for a new deployment when the index holds
/// `ARGV[8]` deployments.
const WRITE_MISSING: &str = r"
if ARGV[2] == '' then
  redis.call('HDEL', KEYS[1], ARGV[1])
  if redis.call('EXISTS', KEYS[1]) == 0 then
    redis.call('ZREM', KEYS[2], ARGV[7])
  end
  return 1
end
local now = tonumber(ARGV[6])
redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', tostring(now - tonumber(ARGV[4])))
if not redis.call('ZSCORE', KEYS[2], ARGV[7])
  and redis.call('ZCARD', KEYS[2]) >= tonumber(ARGV[8]) then
  return -1
end
if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0
  and redis.call('HLEN', KEYS[1]) >= tonumber(ARGV[3]) then
  return 0
end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[2])
redis.call('HPEXPIRE', KEYS[1], ARGV[4], 'FIELDS', 1, ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[5])
redis.call('ZADD', KEYS[2], now, ARGV[7])
redis.call('PEXPIRE', KEYS[2], ARGV[4])
return 1
";

/// Gives the pulls of a deployment that no `MimicWorkload` names a place in its namespace (spec
/// §7.7). `KEYS[1]` is the index, `ARGV[1]` the time, `ARGV[2]` the life of a place in ms, `ARGV[3]`
/// the deployment and `ARGV[4]` the number of places. Returns 0, with no place, when all are taken.
const ADMIT_PULL: &str = r"
local now = tonumber(ARGV[1])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', tostring(now - tonumber(ARGV[2])))
if not redis.call('ZSCORE', KEYS[1], ARGV[3])
   and redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[4]) then
  return 0
end
redis.call('ZADD', KEYS[1], now, ARGV[3])
redis.call('PEXPIRE', KEYS[1], ARGV[2])
return 1
";

/// Pins an immutable format-2 egress snapshot in Valkey under `:asset:<sha256>` and `:assets`
/// with `MIMIC_STORE_TTL` (#611). `KEYS[3]` is `:asset-sources` and `ARGV[6]` the canonical
/// `source` of an import, empty for a pin (#709). `KEYS[4..]` are the asset keys of the members
/// that `:assets` held when the caller read it, and `ARGV[7..]` are their digests in the same
/// order: the script drops those whose key is gone, so that no pin can run between the check and
/// the removal. An import writes its `source` field and sets the expiry of `:assets` and
/// `:asset-sources`; a pin removes a field left by an expired import and keeps a persisted
/// `:assets` persisted. `sync_assets` slides the expiries out to `MIMIC_STORE_TTL` on each pass
/// while pinned. Returns `{0, pinned_at}` when the digest is already pinned, `{1, 0}` when it is
/// new, `{-1, 0}` at the cap.
const PIN_ASSET: &str = r"
for i = 4, #KEYS do
  if redis.call('EXISTS', KEYS[i]) == 0 then
    redis.call('ZREM', KEYS[1], ARGV[i + 3])
  end
end
local ttl = tonumber(ARGV[5])
local at = redis.call('ZSCORE', KEYS[1], ARGV[3])
if at and redis.call('EXISTS', KEYS[2]) == 1 then
  return {0, tonumber(at)}
end
if not at and redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[1]) then
  return {-1, 0}
end
redis.call('SET', KEYS[2], ARGV[4], 'PX', ttl)
local idx_pttl = redis.call('PTTL', KEYS[1])
redis.call('ZADD', KEYS[1], ARGV[2], ARGV[3])
if ARGV[6] ~= '' then
  redis.call('HSET', KEYS[3], ARGV[3], ARGV[6])
  redis.call('PEXPIRE', KEYS[1], ttl)
  redis.call('PEXPIRE', KEYS[3], ttl)
else
  redis.call('HDEL', KEYS[3], ARGV[3])
  if idx_pttl ~= -1 then
    redis.call('PEXPIRE', KEYS[1], ttl)
  end
end
return {1, 0}
";

/// One pass of `sync_assets` over the members of `:assets` that the caller read (#611). `KEYS[2..]`
/// are the asset keys of the valid members, `ARGV[4..3 + ARGV[3]]` their digests in the same order,
/// and the digests after them are members that are not digests. A member whose key is gone is
/// dropped in the same script that checks it, so that no pin can run between the check and the
/// removal. `ARGV[1]` is `MIMIC_STORE_TTL` in ms and `ARGV[2]` the pinned digest (empty for none).
/// `KEYS[n + 2]` is `:asset-sources`: the pass removes each field with no member of `:assets` and
/// sets its expiry by the rule of `:assets` (#709).
const SYNC_ASSETS: &str = r"
local ttl = tonumber(ARGV[1])
local n = tonumber(ARGV[3])
local live = false
for i = 1, n do
  local pttl = redis.call('PTTL', KEYS[i + 1])
  if pttl == -2 then
    redis.call('ZREM', KEYS[1], ARGV[i + 3])
  elseif ARGV[i + 3] == ARGV[2] then
    live = true
    redis.call('PEXPIRE', KEYS[i + 1], ttl)
  elseif pttl == -1 then
    redis.call('PEXPIRE', KEYS[i + 1], ttl)
  end
end
for i = n + 4, #ARGV do
  redis.call('ZREM', KEYS[1], ARGV[i])
end
if live or redis.call('PTTL', KEYS[1]) == -1 then
  redis.call('PEXPIRE', KEYS[1], ttl)
end
local sources = KEYS[n + 2]
for _, d in ipairs(redis.call('HKEYS', sources)) do
  if not redis.call('ZSCORE', KEYS[1], d) then
    redis.call('HDEL', sources, d)
  end
end
if live or redis.call('PTTL', sources) == -1 then
  redis.call('PEXPIRE', sources, ttl)
end
return 0
";

/// A namespace, deployment or pod name that is not DNS-1123, or a session or sequence that
/// is out of range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameError;

/// DNS-1123 subdomain: no `:`, `/`, `{` or `}` can reach a key.
fn check_name(name: &str) -> Result<(), NameError> {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let ok = !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
        && edge(name.chars().next())
        && edge(name.chars().last());
    ok.then_some(()).ok_or(NameError)
}

/// True for a DNS-1123 subdomain, the grammar of every name the UI routes take.
pub fn valid_name(name: &str) -> bool {
    check_name(name).is_ok()
}

/// The keys of one deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub report: String,
    /// The outbound part of the report (F8).
    pub outbound: String,
    /// The gRPC overlay (F14).
    pub grpc: String,
    pub meta: String,
    pub pods: String,
    /// The mode each pod's last egress pull carried (F10).
    pub pulls: String,
    /// The checked `Mimic-Relayed` of each pod's last egress pull (#608).
    pub relayed: String,
    /// The normalised unquoted `ETag` of each pod's last egress pull (#610).
    pub sets: String,
    /// The calls of each pod in `mock` that the recording does not have (#1027).
    pub missing: String,
    /// Per-pod mock match tier breakdown hash for the deployment (#988).
    pub match_breakdown: String,
    /// Sorted set of live pinned mock asset digests for the deployment (#611).
    pub assets: String,
    /// Hash of the `source` of each imported asset, by digest (#709).
    pub asset_sources: String,
    pub seq: String,
    /// Open discovery push sessions of this deployment (spec §7.3, #615).
    pub sessions: String,
    /// Bounded 1-minute outbound call buckets for windowed map views (spec §7.5, #973).
    pub map_buckets: String,
    pub ns_index: String,
    /// The deployments of the namespace that have a `missing` key (#1027).
    pub missing_index: String,
    /// The deployments of the namespace that have a `match_breakdown` key (#988).
    pub match_breakdown_index: String,
    /// The deployments without a `MimicWorkload` whose pulls are noted (spec §7.7).
    pub pulls_index: String,
    pub workloads: String,
    /// The deployment's name in `ns_index`.
    pub deployment: String,
    /// The deployment's member of `workloads`: `<namespace>/<deployment>`.
    pub member: String,
}

impl Keys {
    /// Key holding the canonical format-2 `EgressSet` JSON for `digest` (#611).
    pub fn asset(&self, digest: &str) -> String {
        let base = self.meta.strip_suffix(":meta").unwrap_or(&self.meta);
        format!("{base}:asset:{digest}")
    }

    /// A temporary key of one write attempt (same hash tag as the other keys of the deployment).
    fn staged(&self, id: u128, part: &str) -> String {
        let base = self.meta.strip_suffix(":meta").unwrap_or(&self.meta);
        format!("{base}:stage:{id:032x}:{part}")
    }
}

/// The keys of `<namespace>/<deployment>`, once both names are checked.
pub fn keys(namespace: &str, deployment: &str) -> Result<Keys, NameError> {
    check_name(namespace)?;
    check_name(deployment)?;
    let base = format!("mimic:v1:{{{namespace}/{deployment}}}");
    Ok(Keys {
        report: format!("{base}:report"),
        outbound: format!("{base}:outbound"),
        grpc: format!("{base}:grpc"),
        meta: format!("{base}:meta"),
        pods: format!("{base}:pods"),
        pulls: format!("{base}:pulls"),
        relayed: format!("{base}:relayed"),
        sets: format!("{base}:sets"),
        missing: format!("{base}:missing"),
        match_breakdown: format!("{base}:match_breakdown"),
        assets: format!("{base}:assets"),
        asset_sources: format!("{base}:asset-sources"),
        seq: format!("{base}:seq"),
        sessions: format!("{base}:sessions"),
        map_buckets: format!("{base}:map_buckets"),
        ns_index: format!("mimic:v1:ns:{namespace}"),
        missing_index: format!("mimic:v1:ns:{namespace}:missing"),
        match_breakdown_index: format!("mimic:v1:ns:{namespace}:match_breakdown"),
        pulls_index: format!("mimic:v1:ns:{namespace}:pulls"),
        workloads: WORKLOADS_KEY.to_string(),
        deployment: deployment.to_string(),
        member: format!("{namespace}/{deployment}"),
    })
}

const MINUTE_MS: u64 = 60_000;
const MAP_BUCKET_TTL_MS: u64 = 25 * 3600 * 1000;
const MAX_MAP_BUCKET_AUTHORITIES: usize = 256;
const MAX_MAP_BUCKET_BYTES: usize = 64 * 1024;
const MAX_MAP_BUCKET_DSTS: usize = 16;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct BucketEntry {
    exchanges: u64,
    errors: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dsts: BTreeSet<String>,
}

/// Extracts outbound call totals per authority from a report (shared by `:map_buckets` and `/v1/map`).
pub(crate) fn map_calls_of(report: &Report) -> Vec<mimic_core::ui::map::Call> {
    let mut sums: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for endpoint in report.endpoints() {
        let (Direction::Outbound, Some(authority)) = (endpoint.direction, endpoint.authority)
        else {
            continue;
        };
        let ep_exchanges = endpoint
            .stats
            .statuses
            .values()
            .fold(0u64, |acc, n| acc.saturating_add(*n));
        let http_5xx = endpoint
            .stats
            .statuses
            .iter()
            .filter(|(status, _)| **status >= 500)
            .fold(0u64, |acc, (_, n)| acc.saturating_add(*n));
        let grpc_err = endpoint
            .stats
            .grpc_statuses
            .iter()
            .filter(|(code, _)| **code != 0)
            .fold(0u64, |acc, (_, n)| acc.saturating_add(*n));
        let sum = sums.entry(authority).or_default();
        sum.0 = sum.0.saturating_add(ep_exchanges);
        sum.1 = sum
            .1
            .saturating_add(http_5xx.saturating_add(grpc_err).min(ep_exchanges));
    }
    sums.into_iter()
        .map(
            |(authority, (exchanges, errors))| mimic_core::ui::map::Call {
                authority: authority.to_string(),
                exchanges,
                errors,
                dsts: report
                    .outbound_dsts(authority)
                    .into_iter()
                    .map(String::from)
                    .collect(),
            },
        )
        .collect()
}

fn map_call_delta(
    before: &[mimic_core::ui::map::Call],
    after: &[mimic_core::ui::map::Call],
) -> BTreeMap<String, BucketEntry> {
    let prev: BTreeMap<&str, (u64, u64)> = before
        .iter()
        .map(|c| (c.authority.as_str(), (c.exchanges, c.errors)))
        .collect();
    let mut delta = BTreeMap::new();
    for call in after {
        let (b_ex, b_err) = prev.get(call.authority.as_str()).copied().unwrap_or((0, 0));
        let d_ex = call.exchanges.saturating_sub(b_ex);
        let d_err = call.errors.saturating_sub(b_err).min(d_ex);
        if d_ex == 0 && d_err == 0 {
            continue;
        }
        let dsts: BTreeSet<String> = call
            .dsts
            .iter()
            .take(MAX_MAP_BUCKET_DSTS)
            .cloned()
            .collect();
        delta.insert(
            call.authority.clone(),
            BucketEntry {
                exchanges: d_ex,
                errors: d_err,
                dsts,
            },
        );
    }
    delta
}

fn merge_map_bucket(
    existing: Option<&str>,
    delta: &BTreeMap<String, BucketEntry>,
) -> Option<String> {
    let mut bucket: BTreeMap<String, BucketEntry> = existing
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    for (authority, add) in delta {
        if !bucket.contains_key(authority) && bucket.len() >= MAX_MAP_BUCKET_AUTHORITIES {
            continue;
        }
        let entry = bucket.entry(authority.clone()).or_default();
        entry.exchanges = entry.exchanges.saturating_add(add.exchanges);
        entry.errors = entry.errors.saturating_add(add.errors);
        for dst in &add.dsts {
            if entry.dsts.len() < MAX_MAP_BUCKET_DSTS {
                entry.dsts.insert(dst.clone());
            }
        }
    }
    let mut encoded = serde_json::to_string(&bucket).ok()?;
    while encoded.len() > MAX_MAP_BUCKET_BYTES && !bucket.is_empty() {
        bucket.pop_last();
        encoded = serde_json::to_string(&bucket).ok()?;
    }
    (!bucket.is_empty()).then_some(encoded)
}

/// A session and sequence that passed the format check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeqId {
    pub session: String,
    pub sequence: u64,
}

impl SeqId {
    /// `session`: 32 lower-case hex characters; `sequence`: 1 to 2^53.
    pub fn parse(session: &str, sequence: u64) -> Result<SeqId, NameError> {
        let hex = session.len() == 32
            && session
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex || sequence == 0 || sequence > MAX_SEQUENCE {
            return Err(NameError);
        }
        Ok(SeqId {
            session: session.to_string(),
            sequence,
        })
    }

    fn field(&self, pod: &str) -> String {
        format!("{pod}/{}", self.session)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Apply,
    Duplicate,
}

/// `stored`: the last applied sequence of the push's pod and session; `sequence`: the
/// push's. A push without a sequence is always applied.
pub fn decide(stored: Option<u64>, sequence: Option<u64>) -> Decision {
    match (stored, sequence) {
        (Some(stored), Some(sequence)) if sequence <= stored => Decision::Duplicate,
        _ => Decision::Apply,
    }
}

/// A checked, re-redacted and stamped report, and who sent it. The report waits as its JSON
/// (`Report::to_json`): the write merges it into the stored report as it reads it, and reads it
/// again if the write conflicts, so that no parsed copy and no backup is held (SHR-18, #339).
pub struct Push {
    pub pod: String,
    pub seq: Option<SeqId>,
    pub json: String,
    /// `final: true` on a `SIGTERM` shutdown push closes the session (spec §7.2, SHP-01).
    pub is_final: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// A name that is not DNS-1123: `400`.
    Name,
    /// A new deployment past `MIMIC_STORE_MAX_DEPLOYMENTS` in the namespace: `507`.
    Deployments,
    /// Valkey unavailable, too many conflicts or an unreadable stored value: `503`.
    Unavailable,
    /// A load test summary over its cap (spec §7.8 "End").
    TooLarge,
}

/// Why a read failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// A name that is not DNS-1123: `400`.
    Name,
    /// A deployment without data: `404`.
    NotFound,
    /// Valkey unavailable: `503`.
    Unavailable,
    /// A stored value that does not parse: `500`.
    Unreadable,
}

/// What `:meta` says of a deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub namespace: String,
    pub deployment: String,
    pub endpoints: u64,
    pub exchanges: u64,
    pub sample_bytes: u64,
    /// Unix milliseconds.
    pub last_push_ms: u64,
}

#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// `MIMIC_STORE_TTL`.
    pub ttl: Duration,
    pub limits: Limits,
    /// `MIMIC_STORE_MAX_DEPLOYMENTS`, per namespace.
    pub max_deployments: usize,
    /// `MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT`, per deployment (#611).
    pub max_assets: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinOutcome {
    Created,
    /// Already pinned, at this time (Unix ms).
    Exists(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinError {
    Name,
    Cap,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSummary {
    pub digest: String,
    pub pinned_at_ms: u64,
    pub bytes: u64,
    /// The raw `:asset-sources` field of the digest, as bytes (it may not be UTF-8); `None` when
    /// there is no field.
    pub source: Option<Vec<u8>>,
}

type Labels = Vec<(String, String)>;

fn label(name: &str, value: &str) -> Labels {
    vec![(name.to_string(), value.to_string())]
}

/// The `mimic_store_*` metrics of spec §9. No label holds a namespace, deployment or pod.
#[derive(Clone)]
pub struct StoreMetrics {
    writes: Family<Labels, Counter>,
    duration: Histogram,
    report_bytes: Histogram,
    pushes: Family<Labels, Counter>,
    sessions: Family<Labels, Counter>,
    refused: Family<Labels, Counter>,
    evicted: Family<Labels, Counter>,
    samples: Family<Labels, Counter>,
    expired: Family<Labels, Counter>,
}

impl StoreMetrics {
    pub fn register(registry: &mut Registry) -> StoreMetrics {
        let metrics = StoreMetrics {
            writes: Family::default(),
            duration: Histogram::new([
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ]),
            report_bytes: Histogram::new([
                4_096.0,
                16_384.0,
                65_536.0,
                262_144.0,
                1_048_576.0,
                4_194_304.0,
                16_777_216.0,
                67_108_864.0,
            ]),
            pushes: Family::default(),
            sessions: Family::default(),
            refused: Family::default(),
            evicted: Family::default(),
            samples: Family::default(),
            expired: Family::default(),
        };
        registry.register(
            "store_writes",
            "Store write attempts",
            metrics.writes.clone(),
        );
        registry.register_with_unit(
            "store_write_duration",
            "One store write, from read to script result",
            Unit::Seconds,
            metrics.duration.clone(),
        );
        registry.register_with_unit(
            "store_report",
            "Size of each report written",
            Unit::Bytes,
            metrics.report_bytes.clone(),
        );
        registry.register("store_pushes", "Pushes by outcome", metrics.pushes.clone());
        registry.register(
            "store_sessions",
            "Discovery push sessions closed or expired",
            metrics.sessions.clone(),
        );
        registry.register(
            "store_refused",
            "Growth refused by the bounded merge",
            metrics.refused.clone(),
        );
        registry.register(
            "store_evicted",
            "Stored endpoints and samples displaced by the bounded merge",
            metrics.evicted.clone(),
        );
        registry.register(
            "store_samples",
            "Discovery samples processed by the bounded merge, by direction and result",
            metrics.samples.clone(),
        );
        registry.register(
            "store_expired",
            "Endpoints and samples dropped by retention",
            metrics.expired.clone(),
        );
        metrics
    }

    fn write(&self, result: &str) {
        self.writes.get_or_create(&label("result", result)).inc();
    }

    fn sessions(&self, end: &str, count: u64) {
        if count > 0 {
            self.sessions
                .get_or_create(&label("end", end))
                .inc_by(count);
        }
    }
}

enum SessionAction {
    Open,
    Close { count_always: bool },
}

struct SessionPlan {
    open: Vec<String>,
    close_always: Vec<String>,
    close_if_open: Vec<String>,
}

/// Computes the per-session `:sessions` updates for a batch of pushes in order.
fn session_actions(batch: &[Pending], outcomes: &[Outcome]) -> SessionPlan {
    let mut by_field: BTreeMap<String, SessionAction> = BTreeMap::new();
    for (pending, outcome) in batch.iter().zip(outcomes) {
        let Some(seq) = &pending.push.seq else {
            continue;
        };
        let field = seq.field(&pending.push.pod);
        match (outcome, pending.push.is_final) {
            (Outcome::Applied, false) => {
                by_field.insert(field, SessionAction::Open);
            }
            (Outcome::Applied, true) => {
                by_field.insert(field, SessionAction::Close { count_always: true });
            }
            (Outcome::Duplicate, false) => {}
            (Outcome::Duplicate, true) => match by_field.get_mut(&field) {
                Some(slot @ SessionAction::Open) => {
                    *slot = SessionAction::Close { count_always: true };
                }
                Some(SessionAction::Close { .. }) => {}
                None => {
                    by_field.insert(
                        field,
                        SessionAction::Close {
                            count_always: false,
                        },
                    );
                }
            },
        }
    }
    let mut plan = SessionPlan {
        open: Vec::new(),
        close_always: Vec::new(),
        close_if_open: Vec::new(),
    };
    for (field, action) in by_field {
        match action {
            SessionAction::Open => plan.open.push(field),
            SessionAction::Close { count_always: true } => plan.close_always.push(field),
            SessionAction::Close {
                count_always: false,
            } => plan.close_if_open.push(field),
        }
    }
    plan
}

/// Stores `bytes` under the temporary `key`, a chunk per command. Every command renews the
/// expiry of `key` and of `other` (the part staged before or after it), so that no staged key
/// exists without one and none expires while the other part is sent.
async fn stage(
    conn: &mut MultiplexedConnection,
    key: &str,
    other: &str,
    bytes: &[u8],
) -> redis::RedisResult<()> {
    for (i, chunk) in bytes.chunks(STAGE_CHUNK).enumerate() {
        append_chunk(conn, key, other, chunk, i == 0).await?;
    }
    Ok(())
}

/// `SET` (the first chunk) or `APPEND`s `chunk` to `key`, and renews the expiry of both keys, in
/// one pipeline: an `APPEND` that re-creates an expired key gives it an expiry too.
async fn append_chunk(
    conn: &mut MultiplexedConnection,
    key: &str,
    other: &str,
    chunk: &[u8],
    first: bool,
) -> redis::RedisResult<()> {
    let mut pipe = redis::pipe();
    if first {
        pipe.cmd("SET").arg(key).arg(chunk).ignore();
    } else {
        pipe.cmd("APPEND").arg(key).arg(chunk).ignore();
    }
    for k in [key, other] {
        pipe.cmd("PEXPIRE").arg(k).arg(STAGE_TTL_MS).ignore();
    }
    pipe.query_async(conn).await
}

/// Deletes the staged keys of a write unless disarmed: [`StageGuard::clean`] on a failure, and the
/// drop (a cancelled future) spawns the `DEL`, never blocking. What neither reaches (a crash, a
/// lost connection) expires after [`STAGE_TTL_MS`].
struct StageGuard {
    conn: MultiplexedConnection,
    keys: Vec<String>,
    armed: bool,
}

impl StageGuard {
    fn new<S: AsRef<str>>(
        conn: MultiplexedConnection,
        keys: impl IntoIterator<Item = S>,
    ) -> StageGuard {
        StageGuard {
            conn,
            keys: keys.into_iter().map(|k| k.as_ref().to_string()).collect(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Best effort: bounded by the response timeout, failures ignored.
    async fn clean(&mut self) {
        if std::mem::take(&mut self.armed) {
            delete(self.conn.clone(), self.keys.clone()).await;
        }
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        if self.armed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(delete(self.conn.clone(), self.keys.clone()));
        }
    }
}

async fn delete(mut conn: MultiplexedConnection, keys: Vec<String>) {
    let mut del = redis::cmd("DEL");
    del.arg(&keys);
    let _ = tokio::time::timeout(RESPONSE_TIMEOUT, del.query_async::<()>(&mut conn)).await;
}

struct Pending {
    push: Push,
    reply: oneshot::Sender<Result<Outcome, StoreError>>,
    /// Released with the push, when its write ends or the push is dropped.
    _hold: Box<dyn Send>,
    #[cfg(test)]
    at_ms: Option<u64>,
}

enum Attempt {
    Done(Vec<Outcome>),
    Conflict,
}

/// What a read of the parts gets: `:report`, `:outbound` and `:grpc`.
type ReadParts = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// What one write reads: `:report`, `:outbound`, `:grpc`, `:meta` (`version`, `redaction_digest`),
/// and the `:seq` fields.
type Read = (
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    (Option<String>, Option<String>),
    Vec<Option<String>>,
);

#[cfg(test)]
type Intruder = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

type Queues = BTreeMap<(String, String), Vec<Pending>>;

pub struct Store {
    client: Connector,
    config: StoreConfig,
    metrics: StoreMetrics,
    connection: AsyncMutex<Option<MultiplexedConnection>>,
    script: redis::Script,
    /// Atomic expiry sweep of open discovery sessions (spec §7.4, SHP-02).
    sweep_sessions: redis::Script,
    /// The script of a pull in mock (spec §7.7).
    keep_mock: redis::Script,
    write_missing: redis::Script,
    admit_pull: redis::Script,
    writers: Semaphore,
    /// The cache of `MimicWorkload`s: the mode of a deployment decides what a write drops.
    workloads: OnceLock<Arc<WorkloadCache>>,
    /// `:pulls` writes in flight (F10).
    pull_writes: Arc<Semaphore>,
    /// A deployment with a writer has an entry: the pushes waiting for its next write.
    queues: Mutex<Queues>,
    /// What was already logged: (namespace, deployment, reason or kind).
    logged: Mutex<BTreeSet<(String, String, String)>>,
    /// A failed write was logged and none succeeded since: one WARN per failure streak.
    failing: AtomicBool,
    /// The refusal of a primary was logged and no write succeeded since (HA-12).
    refused: AtomicBool,
    /// Test hook: `:pulls` writes wait while this is set.
    #[cfg(test)]
    pub stall_pulls: AtomicBool,
    /// Test hook: the re-redactions of a stored report that the writes ran (#609).
    #[cfg(test)]
    pub redactions: std::sync::atomic::AtomicU64,
    /// Test hook: the next write panics.
    #[cfg(test)]
    panic_next_write: AtomicBool,
    /// Test hook: runs once between the next read and its write (a type-erased future: a push by
    /// another replica would make the write's future recursive).
    #[cfg(test)]
    intruder: Mutex<Option<Intruder>>,
}

/// The lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// The hash part of `digest` (`<version>:<64 hex>`) when its version is `version`.
fn fresh_digest(version: Option<&str>, digest: Option<&str>) -> Option<String> {
    let (written, hash) = digest?.split_once(':')?;
    let valid = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (valid && Some(written) == version).then(|| hash.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Bound of the set of streaks of unreadable values already logged.
const MAX_LOGGED: usize = 1024;

/// The summary of `:meta`; a field that is missing or not a number makes it unreadable.
fn summary(
    namespace: &str,
    deployment: &str,
    meta: &BTreeMap<String, String>,
) -> Result<Summary, ReadError> {
    let field = |name: &str| meta.get(name).and_then(|v| v.parse::<u64>().ok());
    let read = || {
        Some(Summary {
            namespace: namespace.to_string(),
            deployment: deployment.to_string(),
            endpoints: field("endpoints_inbound")?.saturating_add(field("endpoints_outbound")?),
            exchanges: field("exchanges")?,
            sample_bytes: field("sample_bytes")?,
            last_push_ms: field("updated")?,
        })
    };
    read().ok_or_else(|| {
        tracing::error!(namespace, deployment, "stored meta unreadable");
        ReadError::Unreadable
    })
}

/// The two parts of a stored report (spec §7.3).
#[derive(Clone, Copy)]
enum Part {
    /// `:report`: version 1.
    Inbound,
    /// `:outbound`: version 2, outbound scopes only.
    Outbound,
}

/// True when stored bytes may hold the legacy marker of up to F12 (authority hosts hold it too).
fn legacy_marker(bytes: &[u8]) -> bool {
    let marker = mimic_core::discovery::redact::MARKER.as_bytes();
    bytes.windows(marker.len()).any(|w| w == marker)
}

/// A stored part, once it parses, passes the structural check and is of its kind. A part written
/// up to F12 is upgraded to placeholders (spec §6): reads never write it back.
fn read_part(bytes: &[u8], part: Part) -> Option<Report> {
    let json = std::str::from_utf8(bytes).ok()?;
    let mut report = Report::parse_checked(json, usize::MAX, usize::MAX).ok()?;
    match part {
        // The rules of F13: a part never holds a gRPC sample (spec §7.3, `:grpc`).
        Part::Inbound => report.version() == 1,
        Part::Outbound => report.version() == 2 && !report.holds_inbound(),
    }
    .then(|| {
        if legacy_marker(bytes) {
            mimic_core::discovery::placeholder::upgrade(&mut report);
        }
        report
    })
}

/// A stored `:grpc` once it parses and passes its check.
pub fn read_overlay(bytes: &[u8]) -> Option<mimic_core::discovery::overlay::GrpcOverlay> {
    mimic_core::discovery::overlay::GrpcOverlay::from_json(std::str::from_utf8(bytes).ok()?).ok()
}

/// A stored `:outbound` once it parses, passes the structural check and is of its kind.
pub fn parse_outbound(bytes: &[u8]) -> Option<Report> {
    read_part(bytes, Part::Outbound)
}

/// The stored parts of a report, as read: `:report`, `:outbound` when present, and the `:meta`
/// `version` they were written with.
pub struct StoredReport {
    inbound: Option<Vec<u8>>,
    outbound: Option<Vec<u8>>,
    grpc: Option<Vec<u8>>,
    pub version: u64,
}

/// What a read needs of a stored report.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Half {
    /// `:report` and `:outbound`, joined.
    Both,
    /// `:report` only: the inbound scopes.
    Inbound,
    /// `:outbound` only: the outbound scopes.
    Outbound,
}

impl StoredReport {
    /// The report of the parts that were read, once each parses and passes the check; `None`
    /// for a part that does not. Each part's bytes go as soon as it is parsed.
    pub fn parse(self) -> Option<Report> {
        let inbound = match &self.inbound {
            Some(bytes) => Some(read_part(bytes, Part::Inbound)?),
            None => None,
        };
        drop(self.inbound);
        let outbound = match &self.outbound {
            Some(bytes) => Some(read_part(bytes, Part::Outbound)?),
            None => None,
        };
        drop(self.outbound);
        let mut report = match inbound {
            Some(inbound) => Report::join(inbound, outbound),
            None => outbound?,
        };
        if let Some(bytes) = &self.grpc {
            report.apply_grpc(read_overlay(bytes)?);
        }
        Some(report)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Store {
    pub fn new(
        client: impl Into<Connector>,
        config: StoreConfig,
        metrics: StoreMetrics,
    ) -> Arc<Store> {
        Arc::new(Store {
            client: client.into(),
            config,
            metrics,
            connection: AsyncMutex::new(None),
            script: redis::Script::new(WRITE),
            sweep_sessions: redis::Script::new(SWEEP_SESSIONS),
            keep_mock: redis::Script::new(KEEP_MOCK),
            write_missing: redis::Script::new(WRITE_MISSING),
            admit_pull: redis::Script::new(ADMIT_PULL),
            writers: Semaphore::new(MAX_WRITERS),
            workloads: OnceLock::new(),
            pull_writes: Arc::new(Semaphore::new(MAX_PULL_WRITES)),
            #[cfg(test)]
            stall_pulls: AtomicBool::new(false),
            queues: Mutex::new(BTreeMap::new()),
            logged: Mutex::new(BTreeSet::new()),
            failing: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            #[cfg(test)]
            redactions: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            panic_next_write: AtomicBool::new(false),
            #[cfg(test)]
            intruder: Mutex::new(None),
        })
    }

    /// The `MimicWorkload` cache the writes read the effective mode from (spec §7.3, "Retention
    /// in mock"). Set once.
    pub fn set_workloads(&self, workloads: Arc<WorkloadCache>) {
        let _ = self.workloads.set(workloads);
    }

    /// The `MimicWorkload` cache, once set.
    pub(crate) fn workloads(&self) -> Option<&Arc<WorkloadCache>> {
        self.workloads.get()
    }

    /// Whether the outbound part of the deployment is kept whatever its age: its effective mode
    /// is `mock`, or the `MimicWorkload` cache has not synced (fail safe). A store without a
    /// cache (tests) has no modes: nothing is kept.
    fn in_mock(&self, namespace: &str, deployment: &str) -> bool {
        self.workloads
            .get()
            .is_some_and(|w| !w.is_synced() || w.effective(namespace, deployment).mock)
    }

    /// Whether the `MimicWorkload` cache has listed. False without a cache: fail closed (#727).
    pub fn workloads_synced(&self) -> bool {
        self.workloads.get().is_some_and(|w| w.is_synced())
    }

    /// The declared paths of the deployment (spec §6, #986).
    pub(crate) fn paths(&self, namespace: &str, deployment: &str) -> Arc<Paths> {
        let entries = self
            .workloads
            .get()
            .map(|w| w.paths(namespace, deployment))
            .unwrap_or_default();
        Arc::new(Paths::new(entries.iter().map(String::as_str)))
    }

    /// Returns the rule digest (incorporating `spec.mock.matchHeaders` when non-empty) and the
    /// deployment's [`Redactor`] (#989).
    pub(crate) fn redactor_rules(&self, namespace: &str, deployment: &str) -> (String, Redactor) {
        let mut names = self
            .workloads
            .get()
            .map(|w| w.redact(namespace, deployment))
            .unwrap_or_default();
        names.sort();
        names.dedup();
        let match_headers = self
            .workloads
            .get()
            .map(|w| w.match_headers(namespace, deployment))
            .unwrap_or_default();
        let mut input = Vec::new();
        let pkg = env!("CARGO_PKG_VERSION").as_bytes();
        input.extend_from_slice(&(pkg.len() as u64).to_le_bytes());
        input.extend_from_slice(pkg);
        for name in &names {
            let bytes = name.as_bytes();
            input.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            input.extend_from_slice(bytes);
        }
        if !match_headers.is_empty() {
            input.extend_from_slice(b"matchHeaders");
            for header in &match_headers {
                let bytes = header.as_bytes();
                input.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                input.extend_from_slice(bytes);
            }
        }
        let redactor = Redactor::new(names.iter().map(String::as_str))
            .with_allowed_outbound_headers(match_headers.iter().map(String::as_str));
        (sha256_hex(&input), redactor)
    }

    /// Reads raw `:asset:<digest>` bytes from Valkey without hashing on the async executor (#611).
    pub async fn read_asset_raw(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        if !valid_asset_digest(digest) {
            return Ok(None);
        }
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("GET")
            .arg(k.asset(digest))
            .query_async(&mut conn)
            .await
        {
            Ok(bytes) => Ok(bytes),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// Reads `:asset:<digest>` and checks its SHA-256 against `digest` on a blocking thread (#611).
    /// Fails closed to `Ok(None)` when absent or tampered.
    #[cfg(test)]
    pub async fn read_asset(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let Some(bytes) = self.read_asset_raw(namespace, deployment, digest).await? else {
            return Ok(None);
        };
        let expected = digest.to_string();
        let checked = tokio::task::spawn_blocking(move || {
            if sha256_hex(&bytes) == expected {
                Some(bytes)
            } else {
                None
            }
        })
        .await
        .map_err(|_| ReadError::Unreadable)?;
        if checked.is_none() {
            tracing::error!(
                namespace,
                deployment,
                asset = digest,
                "pinned mock asset unreadable"
            );
        }
        Ok(checked)
    }

    /// The time (Unix ms) at which `digest` was pinned: its score in `:assets`; `None` when it is
    /// not a member (#709).
    pub async fn asset_pinned_at(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
    ) -> Result<Option<u64>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        if !valid_asset_digest(digest) {
            return Ok(None);
        }
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("ZSCORE")
            .arg(&k.assets)
            .arg(digest)
            .query_async::<Option<f64>>(&mut conn)
            .await
        {
            Ok(score) => Ok(score.map(|s| if s >= 0.0 { s as u64 } else { 0 })),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// True when `:asset:<digest>` exists in Valkey (#611).
    pub async fn asset_exists(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
    ) -> Result<bool, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        if !valid_asset_digest(digest) {
            return Ok(false);
        }
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("EXISTS")
            .arg(k.asset(digest))
            .query_async::<i64>(&mut conn)
            .await
        {
            Ok(n) => Ok(n == 1),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// Byte size (`STRLEN`) of `:asset:<digest>` (#611).
    pub async fn asset_len(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
    ) -> Result<u64, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        if !valid_asset_digest(digest) {
            return Ok(0);
        }
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("STRLEN")
            .arg(k.asset(digest))
            .query_async(&mut conn)
            .await
        {
            Ok(len) => Ok(len),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// Pins canonical format-2 `EgressSet` `bytes` under `digest` with `MIMIC_STORE_TTL` (#611).
    pub async fn pin_asset(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<PinOutcome, PinError> {
        self.store_asset(namespace, deployment, digest, bytes, now_ms, None)
            .await
    }

    /// The import variant of `pin_asset` (§7.5 step 9): also stores the canonical `source` (#709).
    pub async fn import_asset(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
        bytes: &[u8],
        now_ms: u64,
        source: &mimic_core::asset::Source,
    ) -> Result<PinOutcome, PinError> {
        // Never an empty text: the script reads it as a pin and stores no field.
        let source = serde_json::to_string(source).map_err(|_| PinError::Name)?;
        self.store_asset(namespace, deployment, digest, bytes, now_ms, Some(&source))
            .await
    }

    /// Stores `bytes` under `digest`, with the `source` field of an import (`None` for a pin).
    async fn store_asset(
        &self,
        namespace: &str,
        deployment: &str,
        digest: &str,
        bytes: &[u8],
        now_ms: u64,
        source: Option<&str>,
    ) -> Result<PinOutcome, PinError> {
        let k = keys(namespace, deployment).map_err(|_| PinError::Name)?;
        if !valid_asset_digest(digest) {
            return Err(PinError::Name);
        }
        let hash_ok = {
            let expected = digest.to_string();
            let owned = bytes.to_vec();
            tokio::task::spawn_blocking(move || sha256_hex(&owned) == expected)
                .await
                .unwrap_or(false)
        };
        if !hash_ok {
            return Err(PinError::Name);
        }
        let mut conn = self.connection().await.map_err(|_| PinError::Unavailable)?;
        let members: Vec<String> = match redis::cmd("ZRANGE")
            .arg(&k.assets)
            .arg(0)
            .arg(-1)
            .query_async(&mut conn)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                self.failed(e).await;
                return Err(PinError::Unavailable);
            }
        };
        #[cfg(test)]
        let intruder = lock(&self.intruder).take();
        #[cfg(test)]
        if let Some(intruder) = intruder {
            intruder.await;
        }
        let ttl_ms = u64::try_from(self.config.ttl.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let raw = redis::Script::new(PIN_ASSET);
        let mut script = raw.prepare_invoke();
        script
            .key(&k.assets)
            .key(k.asset(digest))
            .key(&k.asset_sources)
            .arg(self.config.max_assets as u64)
            .arg(now_ms)
            .arg(digest)
            .arg(bytes)
            .arg(ttl_ms)
            .arg(source.unwrap_or(""));
        for m in &members {
            script.key(k.asset(m));
        }
        for m in &members {
            script.arg(m);
        }
        let (code, pinned_at): (i64, u64) = match script.invoke_async(&mut conn).await {
            Ok(c) => c,
            Err(e) => {
                self.failed(e).await;
                return Err(PinError::Unavailable);
            }
        };
        match code {
            0 => Ok(PinOutcome::Exists(pinned_at)),
            1 => Ok(PinOutcome::Created),
            _ => Err(PinError::Cap),
        }
    }

    /// Lists live pinned assets of `<namespace>/<deployment>`, newest first (#611).
    pub async fn list_assets(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Vec<AssetSummary>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let raw: Vec<(String, f64)> = match redis::cmd("ZREVRANGE")
            .arg(&k.assets)
            .arg(0)
            .arg(-1)
            .arg("WITHSCORES")
            .query_async(&mut conn)
            .await
        {
            Ok(r) => r,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let candidates: Vec<(String, u64)> = raw
            .into_iter()
            .filter(|(d, _)| valid_asset_digest(d))
            .map(|(d, s)| (d, if s >= 0.0 { s as u64 } else { 0 }))
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut pipe = redis::pipe();
        for (d, _) in &candidates {
            pipe.cmd("STRLEN").arg(k.asset(d));
            pipe.cmd("HGET").arg(&k.asset_sources).arg(d);
        }
        let found: Vec<(u64, Option<Vec<u8>>)> = match pipe.query_async(&mut conn).await {
            Ok(f) => f,
            Err(e) => return Err(self.read_failed(e).await),
        };
        Ok(candidates
            .into_iter()
            .zip(found)
            .filter(|(_, (len, _))| *len > 0)
            .map(|((digest, pinned_at_ms), (bytes, source))| AssetSummary {
                digest,
                pinned_at_ms,
                bytes,
                source,
            })
            .collect())
    }

    /// Syncs Valkey expirations of pinned and unpinned assets for `<namespace>/<deployment>` (#611).
    /// Must be called only while the `MimicWorkload` cache is synced.
    pub async fn sync_assets(
        &self,
        namespace: &str,
        deployment: &str,
        pinned: Option<&str>,
    ) -> Result<(), ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let (members, sources): (Vec<String>, bool) = match redis::pipe()
            .cmd("ZRANGE")
            .arg(&k.assets)
            .arg(0)
            .arg(-1)
            .cmd("EXISTS")
            .arg(&k.asset_sources)
            .query_async(&mut conn)
            .await
        {
            Ok(m) => m,
            Err(e) => return Err(self.read_failed(e).await),
        };
        if members.is_empty() && !sources {
            return Ok(());
        }
        #[cfg(test)]
        let intruder = lock(&self.intruder).take();
        #[cfg(test)]
        if let Some(intruder) = intruder {
            intruder.await;
        }
        let ttl_ms = u64::try_from(self.config.ttl.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let (valid, invalid): (Vec<&String>, Vec<&String>) =
            members.iter().partition(|m| valid_asset_digest(m));
        let raw = redis::Script::new(SYNC_ASSETS);
        let mut script = raw.prepare_invoke();
        script.key(&k.assets);
        for m in &valid {
            script.key(k.asset(m));
        }
        script
            .key(&k.asset_sources)
            .arg(ttl_ms)
            .arg(pinned.unwrap_or(""))
            .arg(valid.len());
        for m in valid.iter().chain(&invalid) {
            script.arg(m);
        }
        if let Err(e) = script.invoke_async::<()>(&mut conn).await {
            return Err(self.read_failed(e).await);
        }
        Ok(())
    }

    /// The store limits (the push check uses `max_authorities` too).
    pub fn limits(&self) -> &Limits {
        &self.config.limits
    }

    /// The configured report retention TTL in seconds (`MIMIC_STORE_TTL`).
    pub fn retention_seconds(&self) -> u64 {
        self.config.ttl.as_secs()
    }

    /// Merges the push into the deployment's report. Answered after the write that holds it.
    #[cfg(test)]
    pub async fn push(
        self: &Arc<Self>,
        namespace: &str,
        deployment: &str,
        push: Push,
    ) -> Result<Outcome, StoreError> {
        self.push_inner(namespace, deployment, push, (), None).await
    }

    /// Test helper: as `push`, stamping the write and its `:map_buckets` entry at `at_ms`.
    #[cfg(test)]
    pub async fn push_at(
        self: &Arc<Self>,
        namespace: &str,
        deployment: &str,
        push: Push,
        at_ms: u64,
    ) -> Result<Outcome, StoreError> {
        self.push_inner(namespace, deployment, push, (), Some(at_ms))
            .await
    }

    /// As `push`, and `hold` lives until the write that applies the push ends, even if the
    /// caller is dropped first: the write runs in a task of the store, so what bounds its
    /// memory (the body budget) must not end with the caller.
    pub async fn push_holding(
        self: &Arc<Self>,
        namespace: &str,
        deployment: &str,
        push: Push,
        hold: impl Send + 'static,
    ) -> Result<Outcome, StoreError> {
        self.push_inner(namespace, deployment, push, hold, None)
            .await
    }

    async fn push_inner(
        self: &Arc<Self>,
        namespace: &str,
        deployment: &str,
        push: Push,
        hold: impl Send + 'static,
        #[cfg_attr(not(test), allow(unused_variables))] at_ms: Option<u64>,
    ) -> Result<Outcome, StoreError> {
        let hold: Box<dyn Send> = Box::new(hold);
        let keys = keys(namespace, deployment).map_err(|_| StoreError::Name)?;
        check_name(&push.pod).map_err(|_| StoreError::Name)?;
        let (reply, answer) = oneshot::channel();
        let key = (namespace.to_string(), deployment.to_string());
        let pending = Pending {
            push,
            reply,
            _hold: hold,
            #[cfg(test)]
            at_ms,
        };
        let start_writer = {
            let mut queues = lock(&self.queues);
            match queues.get_mut(&key) {
                Some(queue) => {
                    queue.push(pending);
                    false
                }
                None => {
                    queues.insert(key.clone(), vec![pending]);
                    true
                }
            }
        };
        if start_writer {
            let store = self.clone();
            let writer = {
                let (store, key) = (store.clone(), key.clone());
                tokio::spawn(async move { store.drain(key, keys).await })
            };
            // A writer that panics leaves no queue entry: the pushes it held were dropped
            // (answered 503) and so are those still waiting in the entry.
            tokio::spawn(async move {
                if writer.await.is_err() {
                    tracing::error!(namespace = key.0, deployment = key.1, "store writer failed");
                    lock(&store.queues).remove(&key);
                }
            });
        }
        answer.await.unwrap_or(Err(StoreError::Unavailable))
    }

    /// Test hook: `intruder` runs between the next write's read and its compare-and-set.
    #[cfg(test)]
    pub(crate) fn intrude_once(&self, intruder: Intruder) {
        *lock(&self.intruder) = Some(intruder);
    }

    /// Test hook: holds every writer slot, so that no write starts until the guard drops.
    #[cfg(test)]
    pub(crate) async fn hold_writers(&self) -> tokio::sync::SemaphorePermit<'_> {
        let slots = u32::try_from(MAX_WRITERS).expect("a small count");
        self.writers.acquire_many(slots).await.expect("open")
    }

    /// Test hook: the pushes waiting for a write.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        lock(&self.queues).values().map(Vec::len).sum()
    }

    /// The deployment's writer: one write per batch of queued pushes until none is left.
    async fn drain(self: Arc<Self>, key: (String, String), keys: Keys) {
        loop {
            // Acquired before taking the batch: pushes arriving meanwhile join it.
            let Ok(_permit) = self.writers.acquire().await else {
                lock(&self.queues).remove(&key);
                return;
            };
            let batch = {
                let mut queues = lock(&self.queues);
                let batch = queues.get_mut(&key).map(std::mem::take).unwrap_or_default();
                if batch.is_empty() {
                    queues.remove(&key);
                    return;
                }
                batch
            };
            let mut batch = batch;
            let result = self.write(&key.0, &key.1, &keys, &mut batch).await;
            for (i, pending) in batch.into_iter().enumerate() {
                let answer = match &result {
                    Ok(outcomes) => Ok(outcomes[i]),
                    Err(e) => Err(*e),
                };
                // The caller may be gone: its push is applied all the same.
                let _ = pending.reply.send(answer);
            }
        }
    }

    async fn write(
        &self,
        namespace: &str,
        deployment: &str,
        keys: &Keys,
        batch: &mut [Pending],
    ) -> Result<Vec<Outcome>, StoreError> {
        #[cfg(test)]
        if self.panic_next_write.swap(false, Ordering::SeqCst) {
            panic!("injected writer panic");
        }
        for attempt in 0..ATTEMPTS {
            let started = Instant::now();
            let result = self.attempt(namespace, deployment, keys, &mut *batch).await;
            self.metrics
                .duration
                .observe(started.elapsed().as_secs_f64());
            match result {
                Ok(Attempt::Done(outcomes)) => {
                    self.healthy();
                    return Ok(outcomes);
                }
                Ok(Attempt::Conflict) => {
                    self.healthy();
                    self.metrics.write("conflict");
                    if attempt + 1 < ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(rand::random_range(BACKOFF_MS)))
                            .await;
                    }
                }
                Err(e) => {
                    match e {
                        StoreError::Unavailable => self.metrics.write("error"),
                        _ => self.healthy(),
                    }
                    return Err(e);
                }
            }
        }
        tracing::warn!(namespace, deployment, "store write kept conflicting");
        Err(StoreError::Unavailable)
    }

    /// Members of `mimic:v1:workloads`, all namespaces (`mimic_store_deployments`).
    pub async fn workload_count(&self) -> Result<u64, ReadError> {
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        // Not logged: the status pass that follows reports the outage once.
        redis::cmd("ZCARD")
            .arg(WORKLOADS_KEY)
            .query_async(&mut conn)
            .await
            .map_err(|_| ReadError::Unavailable)
    }

    /// The deployments with data, sorted by namespace then deployment.
    /// The second value counts the entries left out because their `:meta` is unreadable.
    pub async fn list(&self) -> Result<(Vec<Summary>, u64), ReadError> {
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let floor =
            now_ms().saturating_sub(u64::try_from(self.config.ttl.as_millis()).unwrap_or(u64::MAX));
        let members: Vec<String> = match redis::cmd("ZRANGEBYSCORE")
            .arg(WORKLOADS_KEY)
            .arg(floor)
            .arg("+inf")
            .query_async(&mut conn)
            .await
        {
            Ok(members) => members,
            Err(e) => return Err(self.read_failed(e).await),
        };
        // Sorted as pairs: the byte order of "<ns>/<dep>" differs ('-' and '.' sort after '/').
        let names: BTreeSet<(String, String)> = members
            .iter()
            .filter_map(|m| m.split_once('/'))
            .filter(|(ns, dep)| keys(ns, dep).is_ok())
            .map(|(ns, dep)| (ns.to_string(), dep.to_string()))
            .collect();
        if names.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut pipe = redis::pipe();
        for (ns, dep) in &names {
            let k = keys(ns, dep).map_err(|_| ReadError::Name)?;
            pipe.cmd("HGETALL").arg(k.meta);
        }
        let metas: Vec<BTreeMap<String, String>> = match pipe.query_async(&mut conn).await {
            Ok(metas) => metas,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let mut found = Vec::with_capacity(names.len());
        let mut skipped = 0;
        for ((ns, dep), meta) in names.into_iter().zip(metas) {
            // Expired between the index and the read: not a deployment any more.
            if meta.is_empty() {
                continue;
            }
            // Logged by `summary`: one bad entry does not fail the list.
            match summary(&ns, &dep, &meta) {
                Ok(summary) => found.push(summary),
                Err(_) => skipped += 1,
            }
        }
        Ok((found, skipped))
    }

    /// One deployment and its pods with their last push (Unix milliseconds).
    pub async fn workload(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<(Summary, BTreeMap<String, u64>), ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let (meta, pods): (BTreeMap<String, String>, BTreeMap<String, String>) = match redis::pipe()
            .cmd("HGETALL")
            .arg(&k.meta)
            .cmd("HGETALL")
            .arg(&k.pods)
            .query_async(&mut conn)
            .await
        {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        if meta.is_empty() {
            return Err(ReadError::NotFound);
        }
        let summary = summary(namespace, deployment, &meta)?;
        let pods = pods
            .into_iter()
            .map(|(pod, ms)| {
                ms.parse().map(|ms| (pod, ms)).map_err(|_| {
                    tracing::error!(namespace, deployment, "stored pods unreadable");
                    ReadError::Unreadable
                })
            })
            .collect::<Result<_, _>>()?;
        Ok((summary, pods))
    }

    /// `:meta` and `:pods` of a deployment (the pods' last push in Unix milliseconds); no meta
    /// for a deployment without data.
    pub async fn status_input(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<(Option<StatusMeta>, BTreeMap<String, u64>), ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let (meta, pods): (BTreeMap<String, String>, BTreeMap<String, String>) = match redis::pipe()
            .cmd("HGETALL")
            .arg(&k.meta)
            .cmd("HGETALL")
            .arg(&k.pods)
            .query_async(&mut conn)
            .await
        {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        if meta.is_empty() {
            self.readable(namespace, deployment);
            return Ok((None, BTreeMap::new()));
        }
        // Read at every status pass: logged once per streak, not at every pass.
        let unreadable = |what: &'static str| {
            if self.once(namespace, deployment, what) {
                tracing::error!(namespace, deployment, "{what}");
            }
            ReadError::Unreadable
        };
        let field = |name: &str| meta.get(name).and_then(|v| v.parse::<u64>().ok());
        let meta = (|| {
            Some(StatusMeta {
                inbound: field("endpoints_inbound")?,
                outbound: field("endpoints_outbound")?,
                exchanges: field("exchanges")?,
                sample_bytes: field("sample_bytes")?,
                updated_ms: field("updated")?,
            })
        })()
        .ok_or_else(|| unreadable("stored meta unreadable"))?;
        let pods = pods
            .into_iter()
            .map(|(pod, ms)| {
                ms.parse()
                    .map(|ms| (pod, ms))
                    .map_err(|_| unreadable("stored pods unreadable"))
            })
            .collect::<Result<_, _>>()?;
        self.readable(namespace, deployment);
        Ok((Some(meta), pods))
    }

    /// The `:pulls` fields of a deployment (pod to `<mode> <ms>`), unparsed.
    pub async fn pulls(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<BTreeMap<String, String>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        self.hash(&k.pulls).await
    }

    /// The `:relayed` fields of a deployment (pod to a checked `Mimic-Relayed` value), unparsed
    /// (#608).
    pub async fn relayed(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<BTreeMap<String, String>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        self.hash(&k.relayed).await
    }

    /// The `:sets` fields of a deployment (pod to normalised unquoted `ETag`), unparsed (#610).
    pub async fn sets(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<BTreeMap<String, String>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        self.hash(&k.sets).await
    }

    /// The missing calls of each pod of a deployment (spec §7.3 `:missing`). A field that does not
    /// parse is left out, with one ERROR for each streak.
    pub async fn missing(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Vec<MissingCalls>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let fields = self.hash(&k.missing).await?;
        let stored = fields.len();
        // Written by a controller that checked it: the times are not after its own clock.
        let lists: Vec<MissingCalls> = fields
            .into_values()
            .filter_map(|json| MissingCalls::parse(json.as_bytes(), u64::MAX))
            .collect();
        self.unreadable_streak(
            namespace,
            deployment,
            "stored missing calls unreadable",
            (stored - lists.len()) as u64,
        );
        Ok(lists)
    }

    /// Replaces the missing calls of `pod`; an empty list removes them. `TooLarge` when the
    /// deployment already holds the lists of [`MAX_MISSING_PODS`] other pods, `Deployments` when
    /// the namespace already holds the lists of `MIMIC_STORE_MAX_DEPLOYMENTS` other deployments.
    pub async fn write_missing(
        &self,
        namespace: &str,
        deployment: &str,
        pod: &str,
        list: &MissingCalls,
    ) -> Result<(), StoreError> {
        let k = keys(namespace, deployment).map_err(|_| StoreError::Name)?;
        let ttl_ms = u64::try_from(self.config.ttl.as_millis()).unwrap_or(u64::MAX);
        let json = if list.calls.is_empty() {
            Vec::new()
        } else {
            list.to_json()
        };
        let mut conn = self.connection().await?;
        let written = self
            .write_missing
            .key(&k.missing)
            .key(&k.missing_index)
            .arg(pod)
            .arg(json)
            .arg(MAX_MISSING_PODS)
            .arg(ttl_ms.min(FIELD_TTL_MS))
            .arg(ttl_ms)
            .arg(now_ms())
            .arg(&k.deployment)
            .arg(self.config.max_deployments)
            .invoke_async::<i64>(&mut conn)
            .await;
        match written {
            Ok(1) => Ok(()),
            Ok(-1) => Err(StoreError::Deployments),
            Ok(_) => Err(StoreError::TooLarge),
            Err(e) => Err(self.failed(e).await),
        }
    }

    /// Per-pod mock match tier breakdowns for a deployment (`MCK-27`, #988). Unreadable entries
    /// are skipped with one ERROR per streak.
    pub async fn match_breakdown(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Vec<mimic_core::mock::PodMatchBreakdown>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let fields = self.hash(&k.match_breakdown).await?;
        let stored = fields.len();
        let lists: Vec<mimic_core::mock::PodMatchBreakdown> = fields
            .into_values()
            .filter_map(|json| mimic_core::mock::PodMatchBreakdown::parse(json.as_bytes()))
            .collect();
        self.unreadable_streak(
            namespace,
            deployment,
            "stored match breakdown unreadable",
            (stored - lists.len()) as u64,
        );
        Ok(lists)
    }

    /// Replaces the match tier breakdown of `pod`; an empty breakdown removes it (`MCK-27`, #988).
    /// Reuses the generic `write_missing` Lua script with identical pod/deployment bounds.
    pub async fn write_match_breakdown(
        &self,
        namespace: &str,
        deployment: &str,
        pod: &str,
        snap: &mimic_core::mock::PodMatchBreakdown,
    ) -> Result<(), StoreError> {
        let k = keys(namespace, deployment).map_err(|_| StoreError::Name)?;
        let ttl_ms = u64::try_from(self.config.ttl.as_millis()).unwrap_or(u64::MAX);
        let json = if snap.by_endpoint.is_empty() {
            Vec::new()
        } else {
            snap.to_json()
        };
        let mut conn = self.connection().await?;
        let written = self
            .write_missing
            .key(&k.match_breakdown)
            .key(&k.match_breakdown_index)
            .arg(pod)
            .arg(json)
            .arg(MAX_MISSING_PODS)
            .arg(ttl_ms.min(FIELD_TTL_MS))
            .arg(ttl_ms)
            .arg(now_ms())
            .arg(&k.deployment)
            .arg(self.config.max_deployments)
            .invoke_async::<i64>(&mut conn)
            .await;
        match written {
            Ok(1) => Ok(()),
            Ok(-1) => Err(StoreError::Deployments),
            Ok(_) => Err(StoreError::TooLarge),
            Err(e) => Err(self.failed(e).await),
        }
    }

    async fn hash(&self, key: &str) -> Result<BTreeMap<String, String>, ReadError> {
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("HGETALL").arg(key).query_async(&mut conn).await {
            Ok(fields) => Ok(fields),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// Removes open `<pod>/<session>` entries in `:sessions` older than `window_ms` at
    /// `now_ms` whose pod has no `:pulls` timestamp within `window_ms` (spec §7.3, §7.4, SHP-02).
    /// Atomic in Valkey, so across replicas each expired session is counted once.
    pub async fn sweep_sessions(
        &self,
        namespace: &str,
        deployment: &str,
        window_ms: u64,
        now_ms: u64,
    ) -> Result<u64, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let cutoff = now_ms.saturating_sub(window_ms);
        let expired: Vec<String> = match self
            .sweep_sessions
            .key(&k.sessions)
            .key(&k.pulls)
            .arg(cutoff)
            .invoke_async(&mut conn)
            .await
        {
            Ok(expired) => expired,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let count = u64::try_from(expired.len()).unwrap_or(u64::MAX);
        self.metrics.sessions("expired", count);
        for field in &expired {
            let (pod, session) = field.split_once('/').unwrap_or((field.as_str(), ""));
            tracing::warn!(
                namespace,
                deployment,
                pod,
                session,
                "session expired without final report"
            );
        }
        Ok(count)
    }

    /// Logs once per streak that the `:pulls` of a deployment hold a field that cannot be read;
    /// `unreadable` 0 ends the streak.
    pub fn pulls_unreadable(&self, namespace: &str, deployment: &str, unreadable: u64) {
        self.unreadable_streak(namespace, deployment, "stored pulls unreadable", unreadable);
    }

    /// The same for the `:relayed` fields of the pods that the status uses (#608).
    pub fn relayed_unreadable(&self, namespace: &str, deployment: &str, unreadable: u64) {
        self.unreadable_streak(
            namespace,
            deployment,
            "stored relayed unreadable",
            unreadable,
        );
    }

    /// The same for the `:sets` fields of the in-window pods (#610).
    pub fn sets_unreadable(&self, namespace: &str, deployment: &str, unreadable: u64) {
        self.unreadable_streak(namespace, deployment, "stored sets unreadable", unreadable);
    }

    fn unreadable_streak(&self, namespace: &str, deployment: &str, what: &str, unreadable: u64) {
        if unreadable == 0 {
            lock(&self.logged).remove(&(namespace.into(), deployment.into(), what.into()));
        } else if self.once(namespace, deployment, what) {
            tracing::error!(namespace, deployment, "{what}");
        }
    }

    /// The stored `:report` bytes, once they are known to parse.
    pub async fn report(&self, namespace: &str, deployment: &str) -> Result<Vec<u8>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        // One transaction: a write between two GETs could join an old part with a new one.
        let (stored, outbound, grpc): ReadParts = match redis::pipe()
            .atomic()
            .cmd("GET")
            .arg(&k.report)
            .cmd("GET")
            .arg(&k.outbound)
            .cmd("GET")
            .arg(&k.grpc)
            .query_async(&mut conn)
            .await
        {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let bytes = stored.ok_or(ReadError::NotFound)?;
        let unreadable = |key: &'static str| {
            tracing::error!(namespace, deployment, key, "stored report unreadable");
            ReadError::Unreadable
        };
        let inbound = read_part(&bytes, Part::Inbound).ok_or_else(|| unreadable("report"))?;
        let overlay = match &grpc {
            Some(bytes) => Some(read_overlay(bytes).ok_or_else(|| unreadable("grpc"))?),
            None => None,
        };
        let Some(outbound) = outbound else {
            // F7 bytes: the stored report as it is, unless it holds the legacy marker or gRPC samples.
            if overlay.is_none() && !legacy_marker(&bytes) {
                return Ok(bytes);
            }
            let mut report = inbound;
            if let Some(overlay) = overlay {
                report.apply_grpc(overlay);
            }
            return report
                .to_json()
                .map(String::into_bytes)
                .map_err(|_| unreadable("report"));
        };
        let outbound =
            read_part(&outbound, Part::Outbound).ok_or_else(|| unreadable("outbound"))?;
        let mut report = Report::join(inbound, Some(outbound));
        if let Some(overlay) = overlay {
            report.apply_grpc(overlay);
        }
        report
            .to_json()
            .map(String::into_bytes)
            .map_err(|_| unreadable("report"))
    }

    /// The stored parts that `half` needs, unparsed, and the `:meta` `version` they were written
    /// with. An inbound document needs `:report` only and an outbound one `:outbound` only: the
    /// other half is neither read nor parsed (SHR-18).
    pub async fn stored_report(
        &self,
        namespace: &str,
        deployment: &str,
        half: Half,
    ) -> Result<StoredReport, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        // One transaction, as for `report`: the parts and the version belong together.
        let mut pipe = redis::pipe();
        pipe.atomic();
        if half != Half::Outbound {
            pipe.cmd("GET").arg(&k.report);
        }
        if half != Half::Inbound {
            pipe.cmd("GET").arg(&k.outbound);
        }
        pipe.cmd("GET").arg(&k.grpc);
        pipe.cmd("HGET").arg(&k.meta).arg("version");
        let mut read: Vec<Option<Vec<u8>>> = match pipe.query_async(&mut conn).await {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let version = read.pop().flatten();
        let grpc = read.pop().flatten();
        let mut read = read.into_iter();
        let inbound = if half == Half::Outbound {
            None
        } else {
            read.next().flatten()
        };
        let outbound = if half == Half::Inbound {
            None
        } else {
            read.next().flatten()
        };
        // Expired between the keys is the same as absent; so is a half that is not there, for
        // the half that the request is about.
        let present = match half {
            Half::Outbound => outbound.is_some(),
            _ => inbound.is_some(),
        };
        let (true, Some(version)) = (present, version) else {
            return Err(ReadError::NotFound);
        };
        let version = String::from_utf8(version)
            .ok()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| {
                tracing::error!(namespace, deployment, "stored meta unreadable");
                ReadError::Unreadable
            })?;
        Ok(StoredReport {
            inbound,
            outbound,
            grpc,
            version,
        })
    }

    /// The hex SHA-256 of the stored `:outbound` bytes, from `:meta` `outbound_digest`; `None`
    /// when the digest is absent, malformed or written for another `version` (stale, §7.7), or
    /// when the deployment has no `:meta`.
    pub async fn outbound_digest(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Option<String>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let (version, digest): (Option<String>, Option<String>) = match redis::cmd("HMGET")
            .arg(&k.meta)
            .arg("version")
            .arg("outbound_digest")
            .query_async(&mut conn)
            .await
        {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        Ok(fresh_digest(version.as_deref(), digest.as_deref()))
    }

    /// The hex SHA-256 of the stored `:grpc` bytes, from `:meta` `grpc_digest`; `None` without
    /// an overlay (spec §7.3, §7.7).
    pub async fn grpc_digest(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Option<String>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let digest: Option<String> = match redis::cmd("HGET")
            .arg(&k.meta)
            .arg("grpc_digest")
            .query_async(&mut conn)
            .await
        {
            Ok(read) => read,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let well_formed =
            |d: &str| d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        Ok(digest.filter(|d| well_formed(d)))
    }

    /// The size of the stored `:grpc` in bytes, 0 when there is none.
    pub async fn grpc_len(&self, namespace: &str, deployment: &str) -> Result<u64, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("STRLEN")
            .arg(&k.grpc)
            .query_async(&mut conn)
            .await
        {
            Ok(len) => Ok(len),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// The stored `:grpc` bytes, unparsed.
    pub async fn grpc_bytes(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("GET").arg(&k.grpc).query_async(&mut conn).await {
            Ok(bytes) => Ok(bytes),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// The size of the stored `:outbound` in bytes (`STRLEN`), 0 when there is none: what a
    /// build reserves before it reads the bytes.
    pub async fn outbound_len(&self, namespace: &str, deployment: &str) -> Result<u64, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("STRLEN")
            .arg(&k.outbound)
            .query_async(&mut conn)
            .await
        {
            Ok(len) => Ok(len),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// The stored `:outbound` bytes, unparsed; `None` for a deployment without any.
    pub async fn outbound_bytes(
        &self,
        namespace: &str,
        deployment: &str,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        match redis::cmd("GET")
            .arg(&k.outbound)
            .query_async(&mut conn)
            .await
        {
            Ok(bytes) => Ok(bytes),
            Err(e) => Err(self.read_failed(e).await),
        }
    }

    /// Notes that `pod` pulled the egress set and was answered `mode` (spec §7.3 `:pulls`), the
    /// checked `Mimic-Relayed` it sent (`:relayed`, removed when `None`, #608), and its normalised
    /// unquoted `ETag` (`:sets`, #610), in a task of its own: the answer never waits for Valkey.
    /// Without a `MimicWorkload`, only `MIMIC_STORE_MAX_DEPLOYMENTS` deployments of a namespace are
    /// noted.
    #[allow(clippy::too_many_arguments)]
    pub fn record_pull(
        self: &Arc<Self>,
        namespace: &str,
        deployment: &str,
        pod: &str,
        mode: &'static str,
        relayed: Option<String>,
        etag: Option<String>,
        pod_uid: Option<String>,
    ) {
        let Ok(k) = keys(namespace, deployment) else {
            return;
        };
        let Ok(permit) = self.pull_writes.clone().try_acquire_owned() else {
            self.metrics.write("dropped");
            return;
        };
        let limited = !self
            .workloads
            .get()
            .is_some_and(|workloads| workloads.has(namespace, deployment));
        let store = self.clone();
        let pod = pod.to_string();
        tokio::spawn(async move {
            store
                .write_pull(
                    &k,
                    limited,
                    &pod,
                    mode,
                    relayed.as_deref(),
                    etag.as_deref(),
                    pod_uid.as_deref(),
                )
                .await;
            drop(permit);
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_pull(
        &self,
        k: &Keys,
        limited: bool,
        pod: &str,
        mode: &str,
        relayed: Option<&str>,
        etag: Option<&str>,
        pod_uid: Option<&str>,
    ) {
        #[cfg(test)]
        while self.stall_pulls.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let ttl_ms = u64::try_from(self.config.ttl.as_millis()).unwrap_or(u64::MAX);
        let Ok(mut conn) = self.connection().await else {
            self.metrics.write("error");
            return;
        };
        let field_ttl_ms = ttl_ms.min(FIELD_TTL_MS);
        if limited {
            let admitted = self
                .admit_pull
                .key(&k.pulls_index)
                .arg(now)
                .arg(field_ttl_ms)
                .arg(&k.deployment)
                .arg(self.config.max_deployments)
                .invoke_async::<i64>(&mut conn)
                .await;
            match admitted {
                Ok(0) => {
                    self.metrics.write("refused");
                    let namespace = k.member.split('/').next().unwrap_or_default();
                    if self.once(namespace, "", "pull notes limit reached") {
                        let limit = self.config.max_deployments;
                        tracing::warn!(namespace, limit, "pull notes limit reached");
                    }
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    self.failed(e).await;
                    self.metrics.write("error");
                    return;
                }
            }
        }
        let pull_value = match pod_uid {
            Some(uid)
                if !uid.is_empty()
                    && uid.len() <= mimic_core::mock::MAX_PULL_UID_BYTES
                    && uid.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                format!("{mode} {now} {uid}")
            }
            _ => format!("{mode} {now}"),
        };
        let mut pipe = redis::pipe();
        for (key, value) in [
            (&k.pulls, Some(pull_value)),
            (&k.relayed, relayed.map(str::to_string)),
            (&k.sets, etag.map(str::to_string)),
        ] {
            let Some(value) = value else {
                pipe.cmd("HDEL").arg(key).arg(pod).ignore();
                continue;
            };
            pipe.cmd("HSET")
                .arg(key)
                .arg(pod)
                .arg(value)
                .ignore()
                .cmd("HPEXPIRE")
                .arg(key)
                .arg(field_ttl_ms)
                .arg("FIELDS")
                .arg(1)
                .arg(pod)
                .ignore()
                .cmd("PEXPIRE")
                .arg(key)
                .arg(ttl_ms)
                .ignore();
        }
        let written = pipe.query_async::<()>(&mut conn).await;
        if let Err(e) = written {
            self.failed(e).await;
            self.metrics.write("error");
            return;
        }
        // A deployment in mock that nobody pushes for keeps its mocks (spec §7.7), as long as it
        // is in the index: the script adds nothing to it.
        if mode == "mock" {
            let kept = self
                .keep_mock
                .key(&k.report)
                .key(&k.outbound)
                .key(&k.grpc)
                .key(&k.meta)
                .key(&k.ns_index)
                .key(&k.workloads)
                .arg(ttl_ms)
                .arg(now)
                .arg(&k.deployment)
                .arg(&k.member)
                .invoke_async::<i64>(&mut conn)
                .await;
            if let Err(e) = kept {
                self.failed(e).await;
                self.metrics.write("error");
            }
        }
    }

    async fn read_failed(&self, error: redis::RedisError) -> ReadError {
        self.failed(error).await;
        ReadError::Unavailable
    }

    pub(crate) async fn connection(&self) -> Result<MultiplexedConnection, StoreError> {
        let mut guard = self.connection.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Ok(conn.clone());
        }
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(Some(CONNECT_TIMEOUT))
            .set_response_timeout(Some(RESPONSE_TIMEOUT));
        let conn = self.client.connect(&config).await.map_err(|error| {
            match error {
                ConnectError::Refused { host } => {
                    if !self.refused.swap(true, Ordering::Relaxed) {
                        tracing::warn!(host, "valkey primary refused");
                    }
                }
                ConnectError::Failed(error) => {
                    if self.first_failure() {
                        tracing::warn!(%error, "valkey connection failed");
                    }
                }
            }
            StoreError::Unavailable
        })?;
        *guard = Some(conn.clone());
        Ok(conn)
    }

    /// A write went through: the next failure starts a new streak.
    fn healthy(&self) {
        self.failing.store(false, Ordering::Relaxed);
        self.refused.store(false, Ordering::Relaxed);
    }

    /// Whether this failure starts a streak (the one to log).
    fn first_failure(&self) -> bool {
        !self.failing.swap(true, Ordering::Relaxed)
    }

    /// A connection that failed is dropped so that the next attempt makes a new one. A reply
    /// error (`OOM`, a script error) leaves it healthy: other writers share it.
    async fn failed(&self, error: redis::RedisError) -> StoreError {
        if self.first_failure() {
            tracing::warn!(%error, "valkey command failed");
        }
        // `READONLY`: the node is a replica now. Drop the connection and ask the Sentinels again.
        let reply = match error.kind() {
            redis::ErrorKind::Server(redis::ServerErrorKind::ReadOnly) => false,
            kind => matches!(
                kind,
                redis::ErrorKind::Server(_)
                    | redis::ErrorKind::Extension
                    | redis::ErrorKind::UnexpectedReturnType
            ),
        };
        if !reply {
            *self.connection.lock().await = None;
        }
        StoreError::Unavailable
    }

    /// Ends the streak of unreadable values of a deployment: the next one is logged again.
    fn readable(&self, namespace: &str, deployment: &str) {
        let mut logged = lock(&self.logged);
        for what in ["stored meta unreadable", "stored pods unreadable"] {
            logged.remove(&(namespace.into(), deployment.into(), what.into()));
        }
    }

    fn once(&self, namespace: &str, deployment: &str, what: &str) -> bool {
        let mut logged = lock(&self.logged);
        // A deleted deployment is never read again, so its streak is never ended: past the bound
        // the set starts over (at worst one more line per live streak).
        if logged.len() >= MAX_LOGGED {
            logged.clear();
        }
        logged.insert((namespace.into(), deployment.into(), what.into()))
    }

    async fn attempt(
        &self,
        namespace: &str,
        deployment: &str,
        keys: &Keys,
        batch: &mut [Pending],
    ) -> Result<Attempt, StoreError> {
        let mut conn = self.connection().await?;

        // The :seq fields of the batch; "" (never a field) keeps HMGET valid without any.
        let mut fields: Vec<String> = batch
            .iter()
            .filter_map(|p| p.push.seq.as_ref().map(|s| s.field(&p.push.pod)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let real_fields = fields.len();
        if fields.is_empty() {
            fields.push(String::new());
        }
        let (stored, stored_outbound, stored_grpc, (version, stored_redaction_digest), seqs): Read =
            match redis::pipe()
                .cmd("GET")
                .arg(&keys.report)
                .cmd("GET")
                .arg(&keys.outbound)
                .cmd("GET")
                .arg(&keys.grpc)
                .cmd("HMGET")
                .arg(&keys.meta)
                .arg("version")
                .arg("redaction_digest")
                .cmd("HMGET")
                .arg(&keys.seq)
                .arg(&fields)
                .query_async(&mut conn)
                .await
            {
                Ok(read) => read,
                Err(e) => return Err(self.failed(e).await),
            };
        #[cfg(test)]
        let intruder = lock(&self.intruder).take();
        #[cfg(test)]
        if let Some(intruder) = intruder {
            intruder.await;
        }
        let unreadable = |key: &'static str| {
            tracing::error!(namespace, deployment, key, "stored report unreadable");
            StoreError::Unavailable
        };
        let inbound = match stored {
            None => Report::new(None),
            Some(bytes) => read_part(&bytes, Part::Inbound).ok_or_else(|| unreadable("report"))?,
        };
        let outbound = match stored_outbound {
            None => None,
            Some(bytes) => {
                Some(read_part(&bytes, Part::Outbound).ok_or_else(|| unreadable("outbound"))?)
            }
        };
        let mut report = Report::join(inbound, outbound);
        let paths = self.paths(namespace, deployment);
        report.set_paths(paths.clone());
        if let Some(bytes) = stored_grpc {
            report.apply_grpc(read_overlay(&bytes).ok_or_else(|| unreadable("grpc"))?);
        }
        let version: u64 = match version {
            None => 0,
            Some(v) => v.parse().map_err(|_| unreadable("report"))?,
        };
        let mut sequences: BTreeMap<String, u64> = BTreeMap::new();
        let mut expected: BTreeMap<String, String> = BTreeMap::new();
        for (field, value) in fields.iter().zip(seqs).take(real_fields) {
            if let Some(value) = value {
                sequences.insert(
                    field.clone(),
                    value.parse().map_err(|_| unreadable("report"))?,
                );
                expected.insert(field.clone(), value);
            }
        }
        let read_sequences = sequences.clone();

        #[cfg(test)]
        let now = batch
            .iter()
            .filter_map(|p| p.at_ms)
            .max()
            .unwrap_or_else(now_ms);
        #[cfg(not(test))]
        let now = now_ms();
        let today = now / 1000 / DAY_SECS;
        let before_calls = map_calls_of(&report);
        // Read once, before the merge (spec §7.3, "Retention in mock"): a deployment in mock
        // answers from its outbound part, which no exchange stamps, so only the inbound part
        // expires by age. Before the cache has synced the outbound part is kept too.
        let directions: &[Direction] = if self.in_mock(namespace, deployment) {
            &[Direction::Inbound]
        } else {
            &Direction::ALL
        };
        let ttl_ms = u64::try_from(self.config.ttl.as_millis()).unwrap_or(u64::MAX);
        let mut outcomes = Vec::with_capacity(batch.len());
        let mut refused: BTreeMap<Refusal, u64> = BTreeMap::new();
        let mut evicted: BTreeMap<Kind, u64> = BTreeMap::new();
        let mut samples: BTreeMap<(Direction, SampleResult), u64> = BTreeMap::new();
        for pending in batch.iter() {
            let push = &pending.push;
            let field = push.seq.as_ref().map(|s| s.field(&push.pod));
            let stored_seq = field.as_ref().and_then(|f| sequences.get(f)).copied();
            let outcome = match decide(stored_seq, push.seq.as_ref().map(|s| s.sequence)) {
                Decision::Duplicate => Outcome::Duplicate,
                Decision::Apply => {
                    if let (Some(field), Some(seq)) = (field, &push.seq) {
                        sequences.insert(field, seq.sequence);
                    }
                    // Merged as it is read: at the store limits a parsed push is tens of
                    // megabytes (SHR-18). The JSON stays for the next attempt.
                    let merged = merge_bounded_json(report, &push.json, &self.config.limits)
                        .map_err(|error| {
                            tracing::error!(%error, namespace, deployment, "report not readable");
                            StoreError::Unavailable
                        })?;
                    report = merged.report;
                    for (reason, n) in merged.refused {
                        *refused.entry(reason).or_default() += n;
                    }
                    for (kind, n) in merged.evicted {
                        *evicted.entry(kind).or_default() += n;
                    }
                    for (key, n) in merged.samples {
                        let entry = samples.entry(key).or_default();
                        *entry = entry.saturating_add(n);
                    }
                    Outcome::Applied
                }
            };
            outcomes.push(outcome);
        }
        let map_delta = if outcomes.contains(&Outcome::Applied) {
            map_call_delta(&before_calls, &map_calls_of(&report))
        } else {
            BTreeMap::new()
        };

        let pods: BTreeSet<&str> = batch.iter().map(|p| p.push.pod.as_str()).collect();
        let session_plan = session_actions(batch, &outcomes);
        let field_ttl = ttl_ms.min(FIELD_TTL_MS);
        if !outcomes.contains(&Outcome::Applied) {
            // Duplicates only: refresh `:pods` and close any still-open `:sessions` for `final: true`.
            let mut pipe = redis::pipe();
            for pod in &pods {
                pipe.cmd("HSET").arg(&keys.pods).arg(*pod).arg(now).ignore();
                pipe.cmd("HPEXPIRE")
                    .arg(&keys.pods)
                    .arg(field_ttl)
                    .arg("FIELDS")
                    .arg(1)
                    .arg(*pod)
                    .ignore();
            }
            if let Err(e) = pipe.query_async::<()>(&mut conn).await {
                return Err(self.failed(e).await);
            }
            if !session_plan.close_if_open.is_empty() {
                let closed: u64 = match redis::cmd("HDEL")
                    .arg(&keys.sessions)
                    .arg(&session_plan.close_if_open)
                    .query_async(&mut conn)
                    .await
                {
                    Ok(closed) => closed,
                    Err(e) => return Err(self.failed(e).await),
                };
                self.metrics.sessions("final", closed);
            }
            self.count_pushes(&outcomes);
            return Ok(Attempt::Done(outcomes));
        }

        // Once per rule digest stored in `:meta` (spec §7.3, MRT-05/MRT-06): if any replica wrote
        // with older or absent rules, re-redact in this write and store the updated digest.
        let (mut rules_digest, redactor) = self.redactor_rules(namespace, deployment);
        // The declared paths apply again to what is stored, as the names do (spec §6, #986).
        if !paths.is_empty() {
            let text = format!("{rules_digest},{}", paths.entries().join(","));
            rules_digest = sha256_hex(text.as_bytes());
        }
        if stored_redaction_digest.as_deref() != Some(rules_digest.as_str()) {
            report = tokio::task::spawn_blocking(move || {
                report.re_redact(&redactor);
                report.apply_paths();
                report
            })
            .await
            .map_err(|_| {
                // Never the panic payload: it could hold stored content.
                tracing::error!(namespace, deployment, "re-redaction task failed");
                StoreError::Unavailable
            })?;
            #[cfg(test)]
            self.redactions.fetch_add(1, Ordering::SeqCst);
        }
        let expired = drop_expired(
            &mut report,
            today,
            self.config.ttl.as_secs() / DAY_SECS,
            directions,
        );
        let unserialisable = |error: serde_json::Error| {
            tracing::error!(%error, namespace, deployment, "report not serialisable");
            StoreError::Unavailable
        };
        let endpoints = |direction| {
            report
                .endpoints()
                .iter()
                .filter(|e| e.direction == direction)
                .count()
        };
        let (inbound_endpoints, outbound_endpoints) = (
            endpoints(Direction::Inbound),
            endpoints(Direction::Outbound),
        );
        let (exchanges, sample_bytes) = (report.exchanges(), report.sample_bytes());
        // `:report` keeps the F7 format (inbound, version 1); outbound goes in its own key.
        // The gRPC parts go to `:grpc`, which a controller up to F13 never reads (spec §7.3).
        let (report, overlay) = report.split_grpc();
        let grpc_json = if overlay.is_empty() {
            String::new()
        } else {
            overlay.to_json().map_err(unserialisable)?
        };
        drop(overlay);
        let (inbound, outbound) = report.into_split();
        let json = inbound.to_json().map_err(unserialisable)?;
        drop(inbound);
        let outbound_json = match &outbound {
            Some(part) => part.to_json().map_err(unserialisable)?,
            None => String::new(),
        };
        drop(outbound);
        let stored_bytes = json.len() + outbound_json.len() + grpc_json.len();
        let id = rand::random::<u128>();
        let (staged, staged_outbound) = (keys.staged(id, "report"), keys.staged(id, "outbound"));
        let staged_grpc = keys.staged(id, "grpc");
        // From here the staged keys are deleted on every way out but the script's answer.
        let mut guard = StageGuard::new(conn.clone(), [&staged, &staged_outbound, &staged_grpc]);
        let sent = async {
            stage(&mut conn, &staged, &staged_outbound, json.as_bytes()).await?;
            stage(
                &mut conn,
                &staged_outbound,
                &staged,
                outbound_json.as_bytes(),
            )
            .await?;
            stage(&mut conn, &staged_grpc, &staged, grpc_json.as_bytes()).await
        };
        if let Err(e) = sent.await {
            guard.clean().await;
            return Err(self.failed(e).await);
        }

        let mut script = self.script.prepare_invoke();
        script
            .key(&keys.report)
            .key(&keys.meta)
            .key(&keys.pods)
            .key(&keys.seq)
            .key(&keys.ns_index)
            .key(&keys.workloads)
            .key(&keys.outbound)
            .key(&staged)
            .key(&staged_outbound)
            .key(&keys.grpc)
            .key(&staged_grpc)
            .key(&keys.sessions)
            .arg(version)
            .arg(ttl_ms)
            .arg(field_ttl)
            .arg(now)
            .arg(self.config.max_deployments)
            .arg(namespace)
            .arg(deployment)
            .arg(json.len())
            .arg(exchanges)
            .arg(inbound_endpoints)
            .arg(outbound_endpoints)
            .arg(sample_bytes)
            .arg(stored_bytes)
            .arg(pods.len());
        for pod in &pods {
            script.arg(*pod);
        }
        script.arg(real_fields);
        for field in fields.iter().take(real_fields) {
            let before = read_sequences.get(field);
            let after = sequences.get(field);
            script
                .arg(field)
                .arg(expected.get(field).map_or("", String::as_str))
                .arg(if after == before {
                    String::new()
                } else {
                    after.map_or_else(String::new, u64::to_string)
                });
        }
        script.arg(if outbound_json.is_empty() {
            String::new()
        } else {
            outbound_json.len().to_string()
        });
        // The digest of §7.7: the script prefixes it with the version it writes.
        script.arg(sha256_hex(outbound_json.as_bytes()));
        script.arg(if grpc_json.is_empty() {
            String::new()
        } else {
            grpc_json.len().to_string()
        });
        script.arg(sha256_hex(grpc_json.as_bytes()));
        script.arg(&rules_digest);
        script.arg(session_plan.open.len());
        for field in &session_plan.open {
            script.arg(field);
        }
        script.arg(session_plan.close_always.len());
        for field in &session_plan.close_always {
            script.arg(field);
        }
        script.arg(session_plan.close_if_open.len());
        for field in &session_plan.close_if_open {
            script.arg(field);
        }
        drop((json, outbound_json, grpc_json));
        let result: i64 = match script.invoke_async(&mut conn).await {
            Ok(result) => {
                // Renamed, or deleted by the script's refusal.
                guard.disarm();
                result
            }
            Err(e) => {
                guard.clean().await;
                return Err(self.failed(e).await);
            }
        };
        let hdel_closed = match result {
            r if r >= 1 => u64::try_from(r - 1).unwrap_or(0),
            0 => return Ok(Attempt::Conflict),
            _ => {
                self.metrics.write("refused");
                if self.once(namespace, deployment, "deployments") {
                    tracing::warn!(
                        namespace,
                        deployment,
                        reason = "deployments",
                        "store limit reached"
                    );
                }
                return Err(StoreError::Deployments);
            }
        };
        self.metrics.write("ok");
        self.metrics.report_bytes.observe(stored_bytes as f64);
        if !map_delta.is_empty() {
            let minute = now / MINUTE_MS;
            if let Err(error) = self
                .record_map_bucket(&mut conn, &keys.map_buckets, minute, &map_delta)
                .await
            {
                tracing::warn!(
                    %error,
                    namespace,
                    deployment,
                    "map bucket update skipped"
                );
            }
        }
        self.count_pushes(&outcomes);
        let closed_always = u64::try_from(session_plan.close_always.len()).unwrap_or(u64::MAX);
        self.metrics
            .sessions("final", closed_always.saturating_add(hdel_closed));
        for (reason, n) in &refused {
            self.metrics
                .refused
                .get_or_create(&vec![
                    ("kind".to_string(), reason.kind().as_str().to_string()),
                    ("reason".to_string(), reason.as_str().to_string()),
                ])
                .inc_by(*n);
            if self.once(namespace, deployment, reason.as_str()) {
                tracing::warn!(
                    namespace,
                    deployment,
                    reason = reason.as_str(),
                    "store limit reached"
                );
            }
        }
        for (kind, n) in &evicted {
            self.metrics
                .evicted
                .get_or_create(&label("kind", kind.as_str()))
                .inc_by(*n);
            if self.once(namespace, deployment, kind.as_str()) {
                tracing::warn!(
                    namespace,
                    deployment,
                    kind = kind.as_str(),
                    count = *n,
                    "store evicted"
                );
            }
        }
        for (kind, n) in &expired {
            self.metrics
                .expired
                .get_or_create(&label("kind", kind.as_str()))
                .inc_by(*n);
        }
        for ((direction, result), n) in &samples {
            self.metrics
                .samples
                .get_or_create(&vec![
                    ("direction".to_string(), direction.as_str().to_string()),
                    ("result".to_string(), result.as_str().to_string()),
                ])
                .inc_by(*n);
        }
        Ok(Attempt::Done(outcomes))
    }

    async fn record_map_bucket(
        &self,
        conn: &mut MultiplexedConnection,
        key: &str,
        minute: u64,
        delta: &BTreeMap<String, BucketEntry>,
    ) -> Result<(), redis::RedisError> {
        let field = minute.to_string();
        let existing: Option<String> = redis::cmd("HGET")
            .arg(key)
            .arg(&field)
            .query_async(conn)
            .await?;
        let Some(encoded) = merge_map_bucket(existing.as_deref(), delta) else {
            return Ok(());
        };
        let mut pipe = redis::pipe();
        pipe.cmd("HSET").arg(key).arg(&field).arg(encoded).ignore();
        pipe.cmd("HPEXPIRE")
            .arg(key)
            .arg(MAP_BUCKET_TTL_MS)
            .arg("FIELDS")
            .arg(1)
            .arg(&field)
            .ignore();
        pipe.query_async::<()>(conn).await
    }

    /// Sums bounded 1-minute outbound call buckets in `[since_ms, now_ms]` for the Map tab (#973).
    pub async fn read_map_window(
        &self,
        namespace: &str,
        deployment: &str,
        since_ms: u64,
        now_ms: u64,
    ) -> Result<Vec<mimic_core::ui::map::Call>, ReadError> {
        let k = keys(namespace, deployment).map_err(|_| ReadError::Name)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let fields: BTreeMap<String, String> = match redis::cmd("HGETALL")
            .arg(&k.map_buckets)
            .query_async(&mut conn)
            .await
        {
            Ok(fields) => fields,
            Err(e) => return Err(self.read_failed(e).await),
        };
        let min_bucket = since_ms / MINUTE_MS;
        let max_bucket = now_ms / MINUTE_MS;
        let mut sums: BTreeMap<String, BucketEntry> = BTreeMap::new();
        for (field, raw) in fields {
            let Ok(minute) = field.parse::<u64>() else {
                continue;
            };
            if minute < min_bucket || minute > max_bucket {
                continue;
            }
            let Ok(bucket) = serde_json::from_str::<BTreeMap<String, BucketEntry>>(&raw) else {
                continue;
            };
            for (authority, add) in bucket {
                let entry = sums.entry(authority).or_default();
                entry.exchanges = entry.exchanges.saturating_add(add.exchanges);
                entry.errors = entry.errors.saturating_add(add.errors);
                for dst in add.dsts {
                    if entry.dsts.len() < MAX_MAP_BUCKET_DSTS {
                        entry.dsts.insert(dst);
                    }
                }
            }
        }
        Ok(sums
            .into_iter()
            .map(|(authority, entry)| mimic_core::ui::map::Call {
                authority,
                exchanges: entry.exchanges,
                errors: entry.errors,
                dsts: entry.dsts.into_iter().collect(),
            })
            .collect())
    }

    fn count_pushes(&self, outcomes: &[Outcome]) {
        for outcome in outcomes {
            let result = match outcome {
                Outcome::Applied => "applied",
                Outcome::Duplicate => "duplicate",
            };
            self.metrics
                .pushes
                .get_or_create(&label("result", result))
                .inc();
        }
    }
}

#[cfg(test)]
mod tests;
