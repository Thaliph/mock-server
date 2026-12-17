//! Route matching (spec §7.9 "Routing"): the matches of the routes of one Service port, sorted by
//! the Gateway API precedence, so the first that holds wins.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet, hash_map};

use super::{MatchView, RouteView, RuleView};

/// What a match looks at. The path and the query come from [`split_target`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RequestParts<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// The raw query, without `?`.
    pub query: Option<&'a str>,
    /// Field lines in the order received, names in any case.
    pub headers: &'a [(&'a str, &'a [u8])],
}

/// The path (without query) and the raw query of a request target: origin-form, absolute-form
/// (the path after the authority; empty when there is none) or `*`.
pub fn split_target(target: &str) -> (&str, Option<&str>) {
    let (head, query) = match target.split_once('?') {
        Some((head, query)) => (head, Some(query)),
        None => (target, None),
    };
    if head.starts_with('/') {
        return (head, query);
    }
    match head.find("://") {
        Some(i) => {
            let authority_and_path = &head[i + 3..];
            let path = authority_and_path
                .find('/')
                .map_or("", |k| &authority_and_path[k..]);
            (path, query)
        }
        None => (head, query),
    }
}

enum PathItem {
    Exact(String),
    /// The prefix without its one trailing `/`.
    Prefix(String),
}

/// One match of one rule, with the items it holds once per name.
struct Entry {
    route: usize,
    rule: usize,
    path: Option<PathItem>,
    method: Option<String>,
    headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
}

pub struct Table {
    /// Best match first.
    entries: Vec<Entry>,
    routed: bool,
    query_names: QueryNames,
}

impl Table {
    /// The routes of one Service port: those whose `ports` is absent or holds `port`.
    pub fn new(routes: &[RouteView], port: u16) -> Self {
        Self::build(
            routes
                .iter()
                .enumerate()
                .filter(|(_, view)| view.ports.as_ref().is_none_or(|p| p.contains(&port)))
                .map(|(route, view)| (route, view.rules.as_slice())),
        )
    }

    /// Every route applies (no port filter). The route index is the position in the iterator.
    pub fn from_rules<'a>(routes: impl IntoIterator<Item = &'a [RuleView]>) -> Table {
        Self::build(routes.into_iter().enumerate())
    }

    fn build<'a>(routes: impl IntoIterator<Item = (usize, &'a [RuleView])>) -> Self {
        let mut keyed = vec![];
        let mut routed = false;
        for (route, rules) in routes {
            routed = true;
            for (rule, r) in rules.iter().enumerate() {
                for (index, m) in r.matches.iter().enumerate() {
                    let entry = entry(route, rule, m);
                    let (exact, len) = match &m.path {
                        Some(p) if p.kind == "Exact" => (true, 0),
                        Some(p) => (false, p.value.len()),
                        // No path item is the default prefix `/`.
                        None => (false, 1),
                    };
                    let key = (
                        Reverse(exact),
                        Reverse(len),
                        Reverse(entry.method.is_some()),
                        Reverse(entry.headers.len()),
                        Reverse(entry.query.len()),
                        route,
                        rule,
                        index,
                    );
                    keyed.push((key, entry));
                }
            }
        }
        keyed.sort_by_key(|(key, _)| *key);
        let entries: Vec<Entry> = keyed.into_iter().map(|(_, e)| e).collect();
        Table {
            query_names: query_names(&entries),
            entries,
            routed,
        }
    }

    /// As [`Table::select`], among the routes `r` with `keep(r)`.
    pub fn select_where(
        &self,
        req: &RequestParts,
        keep: impl Fn(usize) -> bool,
    ) -> Option<(usize, usize)> {
        let mut fields = Fields::new(&self.query_names);
        self.entries
            .iter()
            .find(|e| {
                #[cfg(test)]
                count_steps(1);
                keep(e.route) && e.holds(req, &mut fields)
            })
            .map(|e| (e.route, e.rule))
    }

    /// The entry that holds with the lowest (rank[route], position): (route, rule, rank).
    /// A route with rank `u32::MAX`, or with no slot in `rank`, takes no part.
    /// The scan stops at the first entry that holds with rank == `floor`.
    pub fn select_ranked(
        &self,
        req: &RequestParts,
        rank: &[u32],
        floor: u32,
    ) -> Option<(usize, usize, u32)> {
        let mut best: Option<(usize, usize, u32)> = None;
        let mut fields = Fields::new(&self.query_names);
        for e in &self.entries {
            #[cfg(test)]
            count_steps(1);
            let r = rank.get(e.route).copied().unwrap_or(u32::MAX);
            if r == u32::MAX || best.is_some_and(|(_, _, b)| r >= b) || !e.holds(req, &mut fields) {
                continue;
            }
            best = Some((e.route, e.rule, r));
            if r == floor {
                break;
            }
        }
        best
    }

    /// No route applies to the port: the Service is balanced, not routed.
    pub fn is_empty(&self) -> bool {
        !self.routed
    }

    /// `(route, rule)` indexes in the `routes` given to [`Table::new`] of the winning match.
    pub fn select(&self, req: &RequestParts) -> Option<(usize, usize)> {
        self.select_where(req, |_| true)
    }
}

#[cfg(test)]
thread_local! {
    static STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Test counter of the entries and route reads of a selection (GW-75), and of the bytes of the
/// request side that a match reads (GW-80).
#[cfg(test)]
pub(crate) fn count_steps(n: usize) {
    STEPS.with(|s| s.set(s.get() + n as u64));
}

/// The steps counted on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_steps() -> u64 {
    STEPS.with(|s| s.replace(0))
}

fn entry(route: usize, rule: usize, m: &MatchView) -> Entry {
    let path = m.path.as_ref().map(|p| {
        if p.kind == "Exact" {
            PathItem::Exact(p.value.clone())
        } else {
            let value = p.value.strip_suffix('/').unwrap_or(&p.value);
            PathItem::Prefix(value.to_string())
        }
    });
    // Only the first item of a name counts (the Gateway API ignores the next ones).
    let mut headers: Vec<(String, String)> = vec![];
    for h in &m.headers {
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(&h.name)) {
            headers.push((h.name.to_ascii_lowercase(), h.value.clone()));
        }
    }
    let mut query: Vec<(String, String)> = vec![];
    for q in &m.query_params {
        if !query.iter().any(|(n, _)| *n == q.name) {
            query.push((q.name.clone(), q.value.clone()));
        }
    }
    Entry {
        route,
        rule,
        path,
        method: m.method.clone(),
        headers,
        query,
    }
}

/// Whether `m` holds for `req` as the match of a route, with the matcher before #780: the
/// oracle of the fault tests (FLT-07) and of GW-81.
#[cfg(test)]
pub(crate) fn route_holds(m: &MatchView, req: &RequestParts) -> bool {
    entry(0, 0, m).holds_before(req)
}

#[cfg(test)]
impl Table {
    /// [`Table::select`] with the matcher before #780: the oracle of GW-81.
    pub(crate) fn select_before(&self, req: &RequestParts) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .find(|e| e.holds_before(req))
            .map(|e| (e.route, e.rule))
    }

    /// The `(name, value)` query pairs that a selection keeps, sorted by name (GW-82).
    pub(crate) fn kept_query(&self, query: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut kept: Vec<_> = read_query(Some(query), &self.query_names)
            .into_iter()
            .map(|(name, value)| (name.as_bytes().to_vec(), value))
            .collect();
        kept.sort();
        kept
    }
}

/// Matches tried in their order, each holding as it does in a route, made once (when a view
/// is built) so that a request looks each header name up once and compares each header item
/// once, however many matches hold it: a policy's faults (spec §7.9 "Fault injection", FLT-10).
pub struct Matches {
    /// `None`: holds for every request.
    entries: Vec<Option<Interned>>,
    /// The header names of all items, once each, lower-cased.
    names: Vec<String>,
    /// `(name_key, index in names)` at the slot of the key, the next free one on a collision:
    /// a power of two of at least twice the names.
    slots: Vec<Option<(u64, usize)>>,
    /// The header items of all matches, once each: `(index in names, value)`.
    items: Vec<(usize, String)>,
    query_names: QueryNames,
}

/// A match whose header items are their index in [`Matches::items`].
struct Interned {
    /// Its `headers` are empty.
    entry: Entry,
    headers: Vec<usize>,
}

/// What one request has shown of the header items, filled as they are needed.
struct Seen {
    /// For each name, its first line and whether another follows.
    lines: Vec<Option<(usize, bool)>>,
    /// For each item, whether it holds, once compared.
    items: Vec<Option<bool>>,
}

impl Matches {
    pub fn new<'m>(matches: impl IntoIterator<Item = Option<&'m MatchView>>) -> Self {
        let mut names: Vec<String> = vec![];
        let mut items: Vec<(usize, String)> = vec![];
        let entries: Vec<_> = matches
            .into_iter()
            .map(|m| {
                let mut entry = entry(0, 0, m?);
                let headers = std::mem::take(&mut entry.headers)
                    .into_iter()
                    .map(|(name, value)| {
                        let name = index_of(&mut names, name.to_ascii_lowercase());
                        index_of(&mut items, (name, value))
                    })
                    .collect();
                Some(Interned { entry, headers })
            })
            .collect();
        let mut slots = vec![None; (names.len() * 2).next_power_of_two()];
        for (id, n) in names.iter().enumerate() {
            let key = name_key(n);
            let mut at = slot(key, slots.len());
            while slots[at].is_some() {
                at = (at + 1) & (slots.len() - 1);
            }
            slots[at] = Some((key, id));
        }
        Matches {
            query_names: query_names(entries.iter().flatten().map(|m| &m.entry)),
            entries,
            names,
            slots,
            items,
        }
    }

    /// The index of the first match that holds for `req`.
    pub fn first(&self, req: &RequestParts) -> Option<usize> {
        // Made at the first header item and kept for the next ones.
        let mut seen: Option<Seen> = None;
        let mut fields = Fields::new(&self.query_names);
        self.entries.iter().position(|m| {
            let Some(Interned { entry, headers }) = m else {
                return true;
            };
            entry.path_and_method_hold(req)
                && (headers.is_empty() || {
                    let seen = seen.get_or_insert_with(|| Seen {
                        lines: self.lines(req.headers),
                        items: vec![None; self.items.len()],
                    });
                    headers.iter().all(|i| {
                        *seen.items[*i].get_or_insert_with(|| {
                            let (name, want) = &self.items[*i];
                            match seen.lines[*name] {
                                None => false,
                                Some((first, false)) => req.headers[first].1 == want.as_bytes(),
                                Some((first, true)) => header_equals(
                                    &req.headers[first..],
                                    &self.names[*name],
                                    want.as_bytes(),
                                ),
                            }
                        })
                    })
                })
                && fields.query_holds(req, &entry.query)
        })
    }

    /// For each of `names`, the first of `headers` of that name and whether another follows.
    fn lines(&self, headers: &[(&str, &[u8])]) -> Vec<Option<(usize, bool)>> {
        let mut lines = vec![None; self.names.len()];
        for (i, (name, _)) in headers.iter().enumerate() {
            if let Some(id) = self.name_index(name) {
                match &mut lines[id] {
                    Some((_, more)) => *more = true,
                    none => *none = Some((i, false)),
                }
            }
        }
        lines
    }

    /// The index in `names` of `name`, in any case.
    fn name_index(&self, name: &str) -> Option<usize> {
        let key = name_key(name);
        let mut at = slot(key, self.slots.len());
        // The table is never full: a free slot ends the probe.
        while let Some((k, id)) = *self.slots.get(at)? {
            #[cfg(test)]
            count_steps(1 + if k == key { name.len() } else { 0 });
            if k == key && self.names[id].eq_ignore_ascii_case(name) {
                return Some(id);
            }
            at = (at + 1) & (self.slots.len() - 1);
        }
        None
    }
}

/// The slot of `key` in a table of `len` slots, a power of two.
fn slot(key: u64, len: usize) -> usize {
    ((key ^ key >> 32).wrapping_mul(0xFF51_AFD7_ED55_8CCD) >> 32) as usize & (len - 1)
}

/// The index of `item` in `list`, pushed when it is not there.
fn index_of<T: PartialEq>(list: &mut Vec<T>, item: T) -> usize {
    list.iter().position(|e| *e == item).unwrap_or_else(|| {
        list.push(item);
        list.len() - 1
    })
}

/// A key of a header name, one for the names equal in any case: its length and its first and
/// last 8 bytes (4 when shorter), each byte with bit 5 set (which folds the ASCII letters).
/// Names of two keys differ; names of one key are compared.
fn name_key(name: &str) -> u64 {
    const FOLD: u64 = 0x2020_2020_2020_2020;
    let name = name.as_bytes();
    let (head, tail) = if let (Some(h), Some(t)) = (name.first_chunk(), name.last_chunk()) {
        (u64::from_le_bytes(*h), u64::from_le_bytes(*t))
    } else if let (Some(h), Some(t)) = (name.first_chunk(), name.last_chunk()) {
        (
            u64::from(u32::from_le_bytes(*h)),
            u64::from(u32::from_le_bytes(*t)),
        )
    } else {
        (name.iter().fold(0, |w, b| w << 8 | u64::from(*b)), 0)
    };
    (head | FOLD).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (tail | FOLD) ^ name.len() as u64
}

impl Entry {
    fn holds(&self, req: &RequestParts, fields: &mut Fields) -> bool {
        self.path_and_method_hold(req)
            && fields.headers_hold(req, &self.headers)
            && fields.query_holds(req, &self.query)
    }

    /// The matcher before #780, which reads the request side for each item.
    #[cfg(test)]
    fn holds_before(&self, req: &RequestParts) -> bool {
        self.path_and_method_hold(req)
            && self
                .headers
                .iter()
                .all(|(name, value)| header_equals(req.headers, name, value.as_bytes()))
            && self
                .query
                .iter()
                .all(|(name, value)| query_equals(req.query, name, value))
    }

    fn path_and_method_hold(&self, req: &RequestParts) -> bool {
        if let Some(item) = &self.path {
            // `*` and an empty path match no path item.
            if !req.path.starts_with('/') {
                return false;
            }
            let ok = match item {
                PathItem::Exact(v) => req.path == v,
                PathItem::Prefix(v) => req
                    .path
                    .strip_prefix(v.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
            };
            if !ok {
                return false;
            }
        }
        self.method.as_deref().is_none_or(|m| m == req.method)
    }
}

/// The request side of the matches of one selection, each list read at the first item that
/// needs it (spec §7.9 "Cost of a selection", GW-80).
struct Fields<'n> {
    names: &'n QueryNames,
    /// The decoded value of the first valid pair of each of `names` that the query holds.
    query: Option<HashMap<&'n str, Vec<u8>>>,
    /// The field lines: the lower-case name, then the index of the line.
    headers: Option<Sorted>,
}

/// Keys in one buffer, sorted by a stable sort: two allocations for a list, whatever the request.
#[derive(Default)]
struct Sorted {
    bytes: Vec<u8>,
    /// `[start, end, more]`: the key is `bytes[start..end]`.
    keys: Vec<[usize; 3]>,
}

impl Sorted {
    fn sorted(mut self) -> Sorted {
        let bytes = &self.bytes;
        self.keys
            .sort_by(|a, b| bytes[a[0]..a[1]].cmp(&bytes[b[0]..b[1]]));
        self
    }

    /// The keys equal to `key`, in the order of the request.
    fn equal(&self, key: &[u8]) -> &[[usize; 3]] {
        let key_of = |k: &[usize; 3]| &self.bytes[k[0]..k[1]];
        let from = self.keys.partition_point(|k| key_of(k) < key);
        let len = self.keys[from..].partition_point(|k| key_of(k) == key);
        &self.keys[from..from + len]
    }
}

impl<'n> Fields<'n> {
    fn new(names: &'n QueryNames) -> Self {
        Fields {
            names,
            query: None,
            headers: None,
        }
    }

    /// Each `(name, value)` equals the decoded value of the first valid pair of its name.
    fn query_holds(&mut self, req: &RequestParts, items: &[(String, String)]) -> bool {
        if items.is_empty() {
            return true;
        }
        let kept = self
            .query
            .get_or_insert_with(|| read_query(req.query, self.names));
        items.iter().all(|(name, want)| {
            #[cfg(test)]
            count_steps(1);
            kept.get(name.as_str()).is_some_and(|value| {
                #[cfg(test)]
                if value.len() == want.len() {
                    count_steps(want.len());
                }
                value.as_slice() == want.as_bytes()
            })
        })
    }

    /// The lines of each `(name, value)`, joined by `,`, equal its value; names in lower case.
    fn headers_hold(&mut self, req: &RequestParts, items: &[(String, String)]) -> bool {
        if items.is_empty() {
            return true;
        }
        let names = self.headers.get_or_insert_with(|| {
            let mut names = Sorted::default();
            for (i, (name, _)) in req.headers.iter().enumerate() {
                #[cfg(test)]
                count_steps(name.len());
                let start = names.bytes.len();
                names
                    .bytes
                    .extend(name.bytes().map(|b| b.to_ascii_lowercase()));
                names.keys.push([start, names.bytes.len(), i]);
            }
            names.sorted()
        });
        items.iter().all(|(name, want)| {
            #[cfg(test)]
            count_steps(1);
            let lines = names
                .equal(name.as_bytes())
                .iter()
                .filter_map(|k| req.headers.get(k[2]).map(|(_, v)| *v));
            joined_equals(lines, want.as_bytes())
        })
    }
}

/// The decoded value (`+` stays `+`) of the first valid pair of each of `names` in `query`:
/// every pair is read, and at most one value is kept for each name (spec §7.9 "Cost of a
/// selection", GW-82). A pair with an invalid escape, or of another name, is left out.
fn read_query<'n>(query: Option<&str>, names: &'n QueryNames) -> HashMap<&'n str, Vec<u8>> {
    let mut kept = HashMap::new();
    let mut name = vec![];
    for pair in query.unwrap_or("").split('&') {
        #[cfg(test)]
        count_steps(pair.len() + 1);
        let (n, v) = pair.split_once('=').unwrap_or((pair, ""));
        name.clear();
        if decode_into(n.as_bytes(), &mut name).is_none() {
            continue;
        }
        let Some(item) = names.get(&name) else {
            continue;
        };
        // The hash of the name for its kept value.
        #[cfg(test)]
        count_steps(item.len());
        if let hash_map::Entry::Vacant(slot) = kept.entry(item.as_str()) {
            let mut value = vec![];
            if decode_into(v.as_bytes(), &mut value).is_some() {
                slot.insert(value);
            }
        }
    }
    kept
}

/// The names of all query items of a matcher, found for each pair in a time that does not
/// grow with their number (spec §7.9 "Cost of a selection", #794).
struct QueryNames {
    /// A random hash key: a route author cannot choose names whose hashes collide.
    names: HashSet<String>,
    /// Bit `min(len, 63)` for the length of each name: most pairs of another length are not hashed.
    lengths: u64,
}

impl QueryNames {
    /// The name equal to `name`.
    fn get(&self, name: &[u8]) -> Option<&String> {
        #[cfg(test)]
        count_steps(1);
        if self.lengths & 1 << name.len().min(63) == 0 {
            return None;
        }
        #[cfg(test)]
        count_steps(name.len());
        self.names.get(std::str::from_utf8(name).ok()?)
    }
}

/// The names of the query items of `entries`.
fn query_names<'e>(entries: impl IntoIterator<Item = &'e Entry>) -> QueryNames {
    let names: BTreeSet<&String> = entries
        .into_iter()
        .flat_map(|e| e.query.iter().map(|(name, _)| name))
        .collect();
    QueryNames {
        lengths: names.iter().fold(0, |b, n| b | 1 << n.len().min(63)),
        names: names.into_iter().cloned().collect(),
    }
}

/// Appends `raw` percent-decoded to `out` and gives the new length; `None`: an invalid escape.
fn decode_into(raw: &[u8], out: &mut Vec<u8>) -> Option<usize> {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16)).map(|d| d as u8);
    let mut i = 0;
    while let Some(&b) = raw.get(i) {
        if b == b'%' {
            out.push(hex(raw.get(i + 1))? << 4 | hex(raw.get(i + 2))?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Some(out.len())
}

/// The `values` in order, joined by `,`, equal `want`. Reads at most `want.len()` bytes of them.
fn joined_equals<'v>(values: impl Iterator<Item = &'v [u8]>, want: &[u8]) -> bool {
    let mut at = 0;
    let mut seen = false;
    for value in values {
        if seen {
            if want.get(at) != Some(&b',') {
                return false;
            }
            at += 1;
        }
        seen = true;
        let Some(part) = want.get(at..at + value.len()) else {
            return false;
        };
        #[cfg(test)]
        count_steps(value.len());
        if part != value {
            return false;
        }
        at += value.len();
    }
    seen && at == want.len()
}

/// The lines of `name` in the order received, joined by `,`, equal `want`.
fn header_equals(headers: &[(&str, &[u8])], name: &str, want: &[u8]) -> bool {
    let mut at = 0;
    let mut seen = false;
    for (_, value) in headers.iter().filter(|(n, _)| {
        #[cfg(test)]
        count_steps(n.len());
        n.eq_ignore_ascii_case(name)
    }) {
        #[cfg(test)]
        count_steps(value.len());
        if seen {
            if want.get(at) != Some(&b',') {
                return false;
            }
            at += 1;
        }
        seen = true;
        if !want[at..].starts_with(value) {
            return false;
        }
        at += value.len();
    }
    seen && at == want.len()
}

/// The first valid pair named `name` has the decoded value `want`.
#[cfg(test)]
fn query_equals(query: Option<&str>, name: &str, want: &str) -> bool {
    for pair in query.unwrap_or("").split('&') {
        #[cfg(test)]
        count_steps(pair.len() + 1);
        let (n, v) = pair.split_once('=').unwrap_or((pair, ""));
        if decoded_equals(n.as_bytes(), name.as_bytes()) == Some(true)
            && let Some(equal) = decoded_equals(v.as_bytes(), want.as_bytes())
        {
            return equal;
        }
    }
    false
}

/// Whether `raw` percent-decoded equals `want` (`+` stays `+`); `None`: an invalid escape.
/// The whole of `raw` is read, so an invalid escape is found after a mismatch too.
#[cfg(test)]
fn decoded_equals(raw: &[u8], want: &[u8]) -> Option<bool> {
    #[cfg(test)]
    count_steps(raw.len());
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16)).map(|d| d as u8);
    let (mut i, mut j, mut equal) = (0, 0, true);
    while i < raw.len() {
        let byte = if raw[i] == b'%' {
            let decoded = hex(raw.get(i + 1))? << 4 | hex(raw.get(i + 2))?;
            i += 2;
            decoded
        } else {
            raw[i]
        };
        i += 1;
        equal &= want.get(j) == Some(&byte);
        j += 1;
    }
    Some(equal && j == want.len())
}
