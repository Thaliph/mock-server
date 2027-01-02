//! The bounded merge of the controller store (spec §7.3): the §6 merge under the store
//! limits, where what is kept is chosen by traffic and never by key order alone, so that
//! endpoints that sort first cannot crowd out the deployment's real API.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use super::report::{Direction, EndpointKey, Limits, Report};
use super::sample::Sample;
use super::scope::ScopeKey;

/// What a limit applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Endpoint,
    Sample,
    /// An outbound scope (F8).
    Authority,
}

impl Kind {
    /// The `kind` label of `mimic_store_refused_total` and `mimic_store_evicted_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Endpoint => "endpoint",
            Self::Sample => "sample",
            Self::Authority => "authority",
        }
    }
}

/// Growth that was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refusal {
    /// A new endpoint past `max_endpoints`.
    EndpointLimit,
    /// A new sample past `sample_budget`.
    Budget,
    /// A new outbound scope past `max_authorities` (F8).
    AuthorityLimit,
}

impl Refusal {
    pub fn kind(self) -> Kind {
        match self {
            Self::EndpointLimit => Kind::Endpoint,
            Self::Budget => Kind::Sample,
            Self::AuthorityLimit => Kind::Authority,
        }
    }

    /// The `reason` label of `mimic_store_refused_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndpointLimit => "endpoint_limit",
            Self::Budget => "budget",
            Self::AuthorityLimit => "authority_limit",
        }
    }
}

/// The outcome of a discovery sample during the bounded merge (spec §7.3, §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SampleResult {
    /// A new sample present after union with the stored report.
    Observed,
    /// A new sample kept after all limits run.
    Retained,
    /// A new sample dropped because of the sample byte budget.
    DroppedBudget,
    /// A new sample dropped because its endpoint exceeded `max_endpoints`.
    DroppedEndpointLimit,
    /// A new sample dropped because its outbound scope exceeded `max_authorities`.
    DroppedAuthorityLimit,
    /// An already-stored sample displaced by an authority, endpoint or budget limit.
    Evicted,
}

impl SampleResult {
    /// The `result` label of `mimic_store_samples_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Retained => "retained",
            Self::DroppedBudget => "dropped_budget",
            Self::DroppedEndpointLimit => "dropped_endpoint_limit",
            Self::DroppedAuthorityLimit => "dropped_authority_limit",
            Self::Evicted => "evicted",
        }
    }
}

/// The merged report and what the limits cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounded {
    pub report: Report,
    /// New endpoints and samples that were not kept.
    pub refused: BTreeMap<Refusal, u64>,
    /// Stored endpoints and samples that were dropped to make room.
    pub evicted: BTreeMap<Kind, u64>,
    /// Per-direction sample accounting across all stages of the bounded merge.
    pub samples: BTreeMap<(Direction, SampleResult), u64>,
}

/// A status class (`1xx` … `5xx`) of an endpoint: the unit that eviction never empties.
type Pair = (EndpointKey, u16);

/// The samples held in a pair: hash to bytes.
type Held = BTreeMap<u64, usize>;

fn bump<K: Ord>(counts: &mut BTreeMap<K, u64>, key: K) {
    let n = counts.entry(key).or_default();
    *n = n.saturating_add(1);
}

/// Merges `push` into `stored` as §6 does, under `limits` (`max_endpoints` is per
/// direction): the result's `pod` is null, counters saturate, and what exceeds a limit is
/// chosen as follows.
///
/// - Endpoints: the first `max_endpoints` of a direction ranked by exchange count
///   (descending), then stored before new, then by key.
/// - Samples: a new sample past the budget is refused, unless its endpoint has no sample of
///   its status class; then samples are evicted one at a time from the pair holding the most
///   (ties: the most bytes, then the larger key), never the last of a pair, and from the
///   other direction only while it holds more than half of the budget. If room cannot be made
///   that way, nothing is evicted and the sample is refused.
pub fn merge_bounded(stored: Report, push: Report, limits: &Limits) -> Bounded {
    let merged: Result<_, Infallible> = bounded(stored, limits, |report| {
        report.union(push, limits.max_literals);
        Ok(())
    });
    merged.unwrap_or_else(|never| match never {})
}

/// [`merge_bounded`] of the push in `push`, the JSON of a report (`Report::to_json`): the push is
/// merged into the stored report as it is read, and never held as a report (SHR-21). An error
/// leaves nothing to keep: the stored report is partly merged.
pub fn merge_bounded_json(
    stored: Report,
    push: &str,
    limits: &Limits,
) -> Result<Bounded, serde_json::Error> {
    bounded(stored, limits, |report| {
        report.merge_json(push, limits.max_literals)
    })
}

/// The bounded merge around `union`, which adds the push to the report.
fn bounded<E>(
    stored: Report,
    limits: &Limits,
    union: impl FnOnce(&mut Report) -> Result<(), E>,
) -> Result<Bounded, E> {
    // What the stored report holds, to tell it from what the push adds once they are united.
    let held: Vec<(EndpointKey, BTreeSet<u64>)> = stored
        .endpoint_keys()
        .into_iter()
        .map(|key| {
            let hashes = stored
                .stats_at(&key)
                .map(|s| s.samples().iter().map(|(h, _)| h).collect())
                .unwrap_or_default();
            (key, hashes)
        })
        .collect();
    let stored_authorities: BTreeSet<ScopeKey> = stored.outbound_keys().into_iter().collect();
    let mut report = stored;
    union(&mut report)?;
    report.clear_pod();
    let mut out = Bounded {
        report: Report::new(None),
        refused: BTreeMap::new(),
        evicted: BTreeMap::new(),
        samples: BTreeMap::new(),
    };
    let mut stored_hashes: BTreeMap<EndpointKey, BTreeSet<u64>> = BTreeMap::new();
    for (key, hashes) in held {
        if let Some(routed) = report.route(&key) {
            stored_hashes.entry(routed).or_default().extend(hashes);
        }
    }
    for key in report.endpoint_keys() {
        let known = stored_hashes.get(&key);
        if let Some(stats) = report.stats_at(&key) {
            for (hash, _) in stats.samples().iter() {
                if !known.is_some_and(|k| k.contains(&hash)) {
                    bump(&mut out.samples, (key.0, SampleResult::Observed));
                }
            }
        }
    }
    limit_authorities(
        &mut report,
        limits.max_authorities,
        &stored_authorities,
        &stored_hashes,
        &mut out,
    );
    limit_endpoints(&mut report, limits.max_endpoints, &stored_hashes, &mut out);
    limit_samples(&mut report, limits.sample_budget, &stored_hashes, &mut out);
    for key in report.endpoint_keys() {
        let known = stored_hashes.get(&key);
        if let Some(stats) = report.stats_at(&key) {
            for (hash, _) in stats.samples().iter() {
                if !known.is_some_and(|k| k.contains(&hash)) {
                    bump(&mut out.samples, (key.0, SampleResult::Retained));
                }
            }
        }
    }
    out.report = report;
    Ok(out)
}

/// Keeps the `max` outbound scopes ranked by traffic (descending), then stored before new, then
/// by key; the others go with everything they hold.
fn limit_authorities(
    report: &mut Report,
    max: usize,
    stored: &BTreeSet<ScopeKey>,
    stored_hashes: &BTreeMap<EndpointKey, BTreeSet<u64>>,
    out: &mut Bounded,
) {
    let mut ranks: Vec<_> = report
        .outbound_traffic()
        .into_iter()
        .map(|(key, traffic)| (Reverse(traffic), !stored.contains(&key), key))
        .collect();
    if ranks.len() <= max {
        return;
    }
    ranks.sort();
    let endpoint_keys = report.endpoint_keys();
    for (_, new, key) in ranks.drain(max..) {
        for ep in endpoint_keys
            .iter()
            .filter(|ep| ep.0 == Direction::Outbound && ep.1 == key)
        {
            let known = stored_hashes.get(ep);
            if let Some(stats) = report.stats_at(ep) {
                for (hash, _) in stats.samples().iter() {
                    if known.is_some_and(|k| k.contains(&hash)) {
                        bump(
                            &mut out.samples,
                            (Direction::Outbound, SampleResult::Evicted),
                        );
                    } else {
                        bump(
                            &mut out.samples,
                            (Direction::Outbound, SampleResult::DroppedAuthorityLimit),
                        );
                    }
                }
            }
        }
        report.remove_authority(&key);
        if new {
            bump(&mut out.refused, Refusal::AuthorityLimit);
        } else {
            bump(&mut out.evicted, Kind::Authority);
        }
    }
}

fn limit_endpoints(
    report: &mut Report,
    max: usize,
    stored: &BTreeMap<EndpointKey, BTreeSet<u64>>,
    out: &mut Bounded,
) {
    type Rank = (Reverse<u64>, bool, String, String, EndpointKey);
    let mut by_direction: BTreeMap<Direction, Vec<Rank>> = BTreeMap::new();
    for key in report.endpoint_keys() {
        let total = report.stats_at(&key).map_or(0, |s| s.total());
        by_direction.entry(key.0).or_default().push((
            Reverse(total),
            !stored.contains_key(&key),
            key.3.clone(),
            key.2.clone(),
            key,
        ));
    }
    for ranks in by_direction.values_mut() {
        if ranks.len() <= max {
            continue;
        }
        ranks.sort();
        for (_, new, _, _, key) in ranks.drain(max..) {
            let known = stored.get(&key);
            if let Some(stats) = report.stats_at(&key) {
                for (hash, _) in stats.samples().iter() {
                    if known.is_some_and(|k| k.contains(&hash)) {
                        bump(&mut out.samples, (key.0, SampleResult::Evicted));
                    } else {
                        bump(
                            &mut out.samples,
                            (key.0, SampleResult::DroppedEndpointLimit),
                        );
                    }
                }
            }
            report.remove_endpoint(&key);
            if new {
                bump(&mut out.refused, Refusal::EndpointLimit);
            } else {
                bump(&mut out.evicted, Kind::Endpoint);
            }
        }
    }
}

fn class(sample: &Sample) -> u16 {
    sample.status() / 100
}

/// The pair with the most samples that has at least two, and its largest sample hash. The
/// pairs that can lose one are those of the direction `new` that grows, and those of a
/// direction holding more than half of `budget`: a direction holding at most half never
/// loses a sample to the other (spec §7.3, per-direction floor). `new` is `None` when a stored
/// report over the budget is trimmed.
fn victim(
    held: &BTreeMap<Pair, Held>,
    budget: usize,
    new: Option<Direction>,
) -> Option<(Pair, u64)> {
    let mut bytes: BTreeMap<Direction, usize> = BTreeMap::new();
    for (pair, samples) in held {
        let n = bytes.entry(pair.0.0).or_default();
        *n = samples
            .values()
            .fold(*n, |n, b| usize::saturating_add(n, *b));
    }
    let may_lose = |direction: Direction| {
        new == Some(direction) || bytes.get(&direction).is_some_and(|n| *n > budget / 2)
    };
    held.iter()
        .filter(|(pair, samples)| samples.len() >= 2 && may_lose(pair.0.0))
        .max_by_key(|(pair, samples)| {
            (
                samples.len(),
                samples
                    .values()
                    .fold(0, |n, b| usize::saturating_add(n, *b)),
                *pair,
            )
        })
        .and_then(|(pair, samples)| Some((pair.clone(), *samples.keys().next_back()?)))
}

fn limit_samples(
    report: &mut Report,
    budget: usize,
    stored: &BTreeMap<EndpointKey, BTreeSet<u64>>,
    out: &mut Bounded,
) {
    if report.sample_bytes() <= budget {
        return;
    }
    // The samples the push adds leave the report; they come back one at a time.
    let mut added: Vec<(Pair, u64, Sample)> = Vec::new();
    let mut held: BTreeMap<Pair, Held> = BTreeMap::new();
    let mut total = 0usize;
    for key in report.endpoint_keys() {
        let known = stored.get(&key);
        let Some(stats) = report.stats_at_mut(&key) else {
            continue;
        };
        let all: Vec<(u64, usize, u16, bool)> = stats
            .samples()
            .iter()
            .map(|(h, s)| {
                (
                    h,
                    s.bytes(),
                    class(s),
                    known.is_some_and(|k| k.contains(&h)),
                )
            })
            .collect();
        for (hash, bytes, class, is_stored) in all {
            if is_stored {
                total = total.saturating_add(bytes);
                held.entry((key.clone(), class))
                    .or_default()
                    .insert(hash, bytes);
            } else if let Some(sample) = stats.samples_mut().remove(hash) {
                added.push(((key.clone(), class), hash, sample));
            }
        }
    }
    // A stored report that exceeds the budget on its own (a lowered limit) is trimmed the same way.
    let mut dropped: Vec<(Pair, u64)> = Vec::new();
    while total > budget {
        let Some((pair, hash)) = victim(&held, budget, None) else {
            break;
        };
        if let Some(bytes) = held.get_mut(&pair).and_then(|h| h.remove(&hash)) {
            total = total.saturating_sub(bytes);
        }
        dropped.push((pair, hash));
    }

    added.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    let mut admitted: BTreeMap<(Pair, u64), Sample> = BTreeMap::new();
    for (pair, hash, sample) in added {
        let bytes = sample.bytes();
        let mut undo: Vec<(Pair, u64, usize)> = Vec::new();
        let mut room = total.saturating_add(bytes) <= budget;
        if !room && held.get(&pair).is_none_or(Held::is_empty) {
            let mut free = total;
            while free.saturating_add(bytes) > budget {
                let Some((from, evict)) = victim(&held, budget, Some(pair.0.0)) else {
                    break;
                };
                let Some(freed) = held.get_mut(&from).and_then(|h| h.remove(&evict)) else {
                    break;
                };
                free = free.saturating_sub(freed);
                undo.push((from, evict, freed));
            }
            room = free.saturating_add(bytes) <= budget;
            if room {
                total = free;
            } else {
                for (from, evict, freed) in undo.drain(..) {
                    held.entry(from).or_default().insert(evict, freed);
                }
            }
        }
        if !room {
            bump(&mut out.refused, Refusal::Budget);
            bump(&mut out.samples, (pair.0.0, SampleResult::DroppedBudget));
            continue;
        }
        dropped.extend(undo.into_iter().map(|(from, evict, _)| (from, evict)));
        total = total.saturating_add(bytes);
        held.entry(pair.clone()).or_default().insert(hash, bytes);
        admitted.insert((pair, hash), sample);
    }

    for (pair, hash) in dropped {
        bump(&mut out.evicted, Kind::Sample);
        if admitted.remove(&(pair.clone(), hash)).is_some() {
            bump(&mut out.samples, (pair.0.0, SampleResult::DroppedBudget));
        } else {
            bump(&mut out.samples, (pair.0.0, SampleResult::Evicted));
            if let Some(stats) = report.stats_at_mut(&pair.0) {
                stats.samples_mut().remove(hash);
            }
        }
    }
    for (((key, _), hash), sample) in admitted {
        if let Some(stats) = report.stats_at_mut(&key) {
            stats.samples_mut().insert(hash, sample);
        }
    }
}

/// Removes the endpoints and samples of `directions` whose `last_seen` is older than
/// `today - ttl_days` (a missing `last_seen` counts as day 0), and the outbound scopes that are
/// stale and hold no endpoint when `directions` holds `Outbound`. Returns how many of each kind
/// were removed.
pub fn drop_expired(
    report: &mut Report,
    today: u64,
    ttl_days: u64,
    directions: &[Direction],
) -> BTreeMap<Kind, u64> {
    let stale = |day: Option<u64>| day.unwrap_or(0).saturating_add(ttl_days) < today;
    let (mut endpoints, mut samples) = (0u64, 0u64);
    for key in report.endpoint_keys() {
        if !directions.contains(&key.0) {
            continue;
        }
        let Some(stats) = report.stats_at_mut(&key) else {
            continue;
        };
        samples += stats
            .samples_mut()
            .retain_samples(|s| !stale(s.last_seen()));
        if stale(stats.last_seen()) {
            report.remove_endpoint(&key);
            endpoints += 1;
        }
    }
    let authorities = if directions.contains(&Direction::Outbound) {
        report.drop_stale_authorities(stale)
    } else {
        0
    };
    [
        (Kind::Endpoint, endpoints),
        (Kind::Sample, samples),
        (Kind::Authority, authorities),
    ]
    .into_iter()
    .filter(|(_, n)| *n > 0)
    .collect()
}
