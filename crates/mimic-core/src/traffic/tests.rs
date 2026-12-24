//! TSM-02: the table of spec §3.1 is the oracle. The test reads it from `docs/SPEC.md`.

use super::*;

const SPEC: &str = include_str!("../../../../docs/SPEC.md");
const BEGIN: &str = "<!-- tsm-table:begin -->";
const END: &str = "<!-- tsm-table:end -->";

const COLUMNS: [&str; 11] = [
    "Row",
    "Sidecar",
    "Mode",
    "Passthrough",
    "Traffic",
    "Request",
    "Match",
    "TCP",
    "State",
    "Criteria",
    "Later",
];
const SIDECARS: [&str; 2] = ["yes", "no"];
const MODES: [&str; 3] = ["none", "discovery", "mock"];
const PASSTHROUGHS: [&str; 2] = ["yes", "no"];
const TRAFFICS: [&str; 8] = [
    "http",
    "tls-http",
    "tls-other",
    "tls-passed",
    "tcp",
    "silent",
    "udp-443",
    "udp",
];
const REQUESTS: [&str; 5] = ["exact", "endpoint", "fallback", "miss", "—"];
const MATCHES: [&str; 2] = ["strict", "lenient"];
const TCPS: [&str; 2] = ["relay", "refuse"];
const STATES: [&str; 5] = ["live", "mocked", "miss", "closed", "relayed"];

/// One cell of an input column: the values that it accepts. `None` is `any`.
type Cell = Option<Vec<String>>;

struct Row {
    number: usize,
    /// Sidecar, Mode, Passthrough, Traffic, Request, Match, TCP.
    inputs: [Cell; 7],
    state: String,
}

fn cell(text: &str, valid: &[&str], column: &str, row: &str) -> Result<Cell, String> {
    if text == "any" {
        return Ok(None);
    }
    let mut values = Vec::new();
    for part in text.split(", ") {
        let value = part.trim_matches('`');
        if !valid.contains(&value) || part != format!("`{value}`") {
            return Err(format!("row {row}: unknown {column} value {part:?}"));
        }
        values.push(value.to_string());
    }
    Ok(Some(values))
}

fn parse(spec: &str) -> Result<Vec<Row>, String> {
    let begin = spec.find(BEGIN).ok_or("no begin marker")? + BEGIN.len();
    let end = spec.find(END).ok_or("no end marker")?;
    let mut lines = spec[begin..end]
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let header = lines.next().ok_or("no header")?;
    let columns: Vec<&str> = header.trim_matches('|').split('|').map(str::trim).collect();
    if columns != COLUMNS {
        return Err(format!("the header is {columns:?}, expected {COLUMNS:?}"));
    }
    lines.next().ok_or("no separator")?;
    let mut rows = Vec::new();
    for line in lines {
        let cells: Vec<&str> = line
            .strip_prefix('|')
            .and_then(|l| l.strip_suffix('|'))
            .ok_or_else(|| format!("not a table line: {line:?}"))?
            .split('|')
            .map(str::trim)
            .collect();
        if cells.len() != 11 {
            return Err(format!("{} cells instead of 11 in {line:?}", cells.len()));
        }
        let number = cells[0]
            .parse()
            .map_err(|_| format!("row number {:?} is not a number", cells[0]))?;
        let r = cells[0];
        let state = cells[8].trim_matches('`');
        if !STATES.contains(&state) || cells[8] != format!("`{state}`") {
            return Err(format!("row {r}: unknown state {:?}", cells[8]));
        }
        rows.push(Row {
            number,
            inputs: [
                cell(cells[1], &SIDECARS, "Sidecar", r)?,
                cell(cells[2], &MODES, "Mode", r)?,
                cell(cells[3], &PASSTHROUGHS, "Passthrough", r)?,
                cell(cells[4], &TRAFFICS, "Traffic", r)?,
                cell(cells[5], &REQUESTS, "Request", r)?,
                cell(cells[6], &MATCHES, "Match", r)?,
                cell(cells[7], &TCPS, "TCP", r)?,
            ],
            state: state.to_string(),
        });
    }
    Ok(rows)
}

fn table() -> Vec<Row> {
    parse(SPEC).expect("the table of spec 3.1 parses")
}

impl Row {
    fn matches(&self, values: &[&str; 7]) -> bool {
        self.inputs
            .iter()
            .zip(values)
            .all(|(cell, value)| cell.as_ref().is_none_or(|c| c.iter().any(|v| v == value)))
    }
}

/// The inputs of a combination, as the table writes them.
fn values(o: &Outbound) -> [&'static str; 7] {
    let (traffic, request) = match o.traffic {
        Traffic::Http(r) => ("http", Some(r)),
        Traffic::TlsHttp(r) => ("tls-http", Some(r)),
        Traffic::TlsOther => ("tls-other", None),
        Traffic::TlsPassed(_) => ("tls-passed", None),
        Traffic::Tcp => ("tcp", None),
        Traffic::Silent => ("silent", None),
        Traffic::Udp443 => ("udp-443", None),
        Traffic::Udp => ("udp", None),
    };
    let request = match request {
        Some(Ok(tier)) => tier.as_str(),
        Some(Err(_)) => "miss",
        None => "—",
    };
    [
        if o.sidecar == Sidecar::Injected {
            "yes"
        } else {
            "no"
        },
        o.mode.as_str(),
        if o.passthrough { "yes" } else { "no" },
        traffic,
        request,
        match o.matching {
            MatchPolicy::Strict => "strict",
            MatchPolicy::Lenient => "lenient",
        },
        match o.tcp {
            TcpPolicy::Relay => "relay",
            TcpPolicy::Refuse => "refuse",
        },
    ]
}

// Each match has no wildcard arm: a new variant breaks the build here, and the lists below must
// then name it.
fn all_tiers() -> Vec<Tier> {
    let _ = |t: Tier| match t {
        Tier::Exact | Tier::Endpoint | Tier::Fallback => (),
    };
    vec![Tier::Exact, Tier::Endpoint, Tier::Fallback]
}

fn all_misses() -> Vec<Miss> {
    let _ = |m: Miss| match m {
        Miss::Authority
        | Miss::Endpoint
        | Miss::Connect
        | Miss::Upgrade
        | Miss::Overload
        | Miss::NoMatch
        | Miss::ModeUnknown => (),
    };
    vec![
        Miss::Authority,
        Miss::Endpoint,
        Miss::Connect,
        Miss::Upgrade,
        Miss::Overload,
        // `NoMatch` is a `miss` request like the others: the table has one `miss` value, and the
        // state does not depend on the reason (the match policy of #607 is the Match column).
        // `ModeUnknown` is one too, in the rows of `mock` with `refuse` (spec §3.1).
    ]
}

fn all_reasons() -> Vec<Reason> {
    let _ = |r: Reason| match r {
        Reason::Excluded
        | Reason::NoCa
        | Reason::Unsupported
        | Reason::UpstreamUntrusted
        | Reason::ClientCertRequested
        | Reason::ClientRejected
        | Reason::ModeNone => (),
    };
    vec![
        Reason::Excluded,
        Reason::NoCa,
        Reason::Unsupported,
        Reason::UpstreamUntrusted,
        Reason::ClientCertRequested,
        Reason::ClientRejected,
        Reason::ModeNone,
    ]
}

fn all_traffics() -> Vec<Traffic> {
    let _ = |t: Traffic| match t {
        Traffic::Http(_)
        | Traffic::TlsHttp(_)
        | Traffic::TlsOther
        | Traffic::TlsPassed(_)
        | Traffic::Tcp
        | Traffic::Silent
        | Traffic::Udp443
        | Traffic::Udp => (),
    };
    let requests: Vec<Result<Tier, Miss>> = all_tiers()
        .into_iter()
        .map(Ok)
        .chain(all_misses().into_iter().map(Err))
        .collect();
    let mut all = Vec::new();
    all.extend(requests.iter().map(|r| Traffic::Http(*r)));
    all.extend(requests.iter().map(|r| Traffic::TlsHttp(*r)));
    all.push(Traffic::TlsOther);
    all.extend(all_reasons().into_iter().map(Traffic::TlsPassed));
    all.extend([Traffic::Tcp, Traffic::Silent, Traffic::Udp443, Traffic::Udp]);
    all
}

fn all_outbounds() -> Vec<Outbound> {
    let mut all = Vec::new();
    for sidecar in [Sidecar::Injected, Sidecar::Absent] {
        for mode in [Mode::None, Mode::Discovery, Mode::Mock] {
            for passthrough in [false, true] {
                for mesh in [false, true] {
                    for matching in [MatchPolicy::Strict, MatchPolicy::Lenient] {
                        for tcp in [TcpPolicy::Relay, TcpPolicy::Refuse] {
                            for traffic in all_traffics() {
                                all.push(Outbound {
                                    sidecar,
                                    mode,
                                    passthrough,
                                    mesh,
                                    matching,
                                    tcp,
                                    traffic,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    all
}

#[test]
fn tsm_02_state_follows_the_table_of_the_spec_for_every_combination() {
    let rows = table();
    assert_eq!(rows.len(), 12, "the table has 12 rows");
    let outbounds = all_outbounds();
    assert_eq!(outbounds.len(), 2 * 3 * 2 * 2 * 2 * 2 * 28);
    let mut used = std::collections::BTreeSet::new();
    for o in &outbounds {
        let v = values(o);
        let matching: Vec<&Row> = rows.iter().filter(|r| r.matches(&v)).collect();
        let numbers: Vec<usize> = matching.iter().map(|r| r.number).collect();
        assert_eq!(
            numbers.len(),
            1,
            "{o:?} ({v:?}) must match exactly one row, matches rows {numbers:?}"
        );
        used.insert(numbers[0]);
        assert_eq!(
            state(o).as_str(),
            matching[0].state,
            "{o:?} ({v:?}) matches row {numbers:?}"
        );
    }
    assert_eq!(
        used.into_iter().collect::<Vec<_>>(),
        (1..=12).collect::<Vec<_>>(),
        "every row of the table is reached"
    );
}

#[test]
fn tsm_02_mesh_switch_does_not_change_the_state() {
    for o in all_outbounds() {
        let flipped = Outbound { mesh: !o.mesh, ..o };
        assert_eq!(state(&o), state(&flipped), "{o:?}");
    }
}

#[test]
fn tsm_02_a_row_with_an_unknown_value_fails() {
    let bad = SPEC.replacen(
        "| `yes` | `mock` | `yes` |",
        "| `yes` | `mocked` | `yes` |",
        1,
    );
    let err = parse(&bad).err().expect("unknown mode value fails");
    assert!(err.contains("row 5") && err.contains("Mode"), "{err}");
    let bad = SPEC.replacen("| `closed` | INJ-14 |", "| `shut` | INJ-14 |", 1);
    let err = parse(&bad).err().expect("unknown state fails");
    assert!(err.contains("row 3") && err.contains("state"), "{err}");
}

#[test]
fn tsm_02_a_row_with_the_wrong_number_of_cells_fails() {
    let bad = SPEC.replacen(
        "| `yes` | `none`, `discovery` |",
        "| `none`, `discovery` |",
        1,
    );
    let err = parse(&bad).err().expect("a missing cell fails");
    assert!(err.contains("10 cells instead of 11"), "{err}");
    let bad = SPEC.replacen("| #606 shows these pods", "| x | #606 shows these pods", 1);
    let err = parse(&bad).err().expect("an extra cell fails");
    assert!(err.contains("12 cells instead of 11"), "{err}");
}

#[test]
fn tsm_02_overlapping_rows_are_reported_with_their_numbers() {
    // Row 13 takes the inputs of row 5, so each of its combinations matches two rows.
    let extra = "| 13 | `yes` | `mock` | `yes` | `tcp` | any | any | any | `closed` | X | — |\n";
    let bad = SPEC.replacen(END, &format!("{extra}{END}"), 1);
    let rows = parse(&bad).expect("parses");
    let v = ["yes", "mock", "yes", "tcp", "—", "strict", "relay"];
    let numbers: Vec<usize> = rows
        .iter()
        .filter(|r| r.matches(&v))
        .map(|r| r.number)
        .collect();
    assert_eq!(numbers, [5, 13]);
}

#[test]
fn tsm_02_a_header_with_swapped_columns_fails() {
    let bad = SPEC.replacen("| Sidecar | Mode |", "| Mode | Sidecar |", 1);
    let err = parse(&bad).err().expect("swapped columns fail");
    assert!(err.contains("the header is"), "{err}");
}
