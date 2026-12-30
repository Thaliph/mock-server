//! The paths that `spec.discovery.paths` declares (spec §6, "Declared paths"): they come before
//! the heuristics of [`super::template`].

use std::collections::BTreeMap;

use super::redact::segment_rule;
use super::report::{Direction, MAX_SEGMENTS};
use super::scope::{self, ScopeKey};
use super::template::{is_param, split_path};

/// Most entries that apply to a deployment.
pub const MAX_PATHS: usize = 64;
/// Longest entry, in bytes.
pub const MAX_PATH_LEN: usize = 256;

/// What the declared paths say below one position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Tree {
    literals: BTreeMap<String, Tree>,
    param: Option<Box<Tree>>,
}

/// How a segment goes into the template tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// A literal that a declared path names: it is never merged with the others.
    Declared,
    /// A parameter, declared or id-like.
    Param,
    /// A literal that no declared path names.
    Literal,
}

/// What is declared at a position, if anything.
pub(super) type At<'a> = Option<&'a Tree>;

/// How `segment` goes into the tree at `at`.
pub(super) fn step(at: At<'_>, segment: &str) -> Step {
    if names(at, segment) {
        Step::Declared
    } else if takes_any(at) || is_param(segment) {
        Step::Param
    } else {
        Step::Literal
    }
}

/// Whether the literal `segment` stays apart at `at`: a declared path has it, or it is the empty
/// segment beside a declared parameter. A path parameter is never empty: `/products/` is the list,
/// not one of the products.
pub(super) fn names(at: At<'_>, segment: &str) -> bool {
    at.is_some_and(|tree| {
        tree.literals.contains_key(segment) || (segment.is_empty() && tree.param.is_some())
    })
}

/// Whether a declared path has a parameter at `at`: each segment that [`names`] refuses is
/// that one.
pub(super) fn takes_any(at: At<'_>) -> bool {
    at.is_some_and(|tree| tree.param.is_some())
}

/// The position below the parameter of `at`.
pub(super) fn below_param(at: At<'_>) -> At<'_> {
    at?.param.as_deref()
}

/// The position below the literal `segment`. One that is not declared can become the parameter
/// later: it has the position of the parameter, so that the order of the merges changes nothing.
pub(super) fn below<'a>(at: At<'a>, segment: &str) -> At<'a> {
    let named = at?.literals.get(segment);
    if segment.is_empty() {
        return named;
    }
    named.or_else(|| below_param(at))
}

/// The declared paths of a deployment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paths {
    entries: Vec<String>,
    inbound: Tree,
    outbound: BTreeMap<String, Tree>,
}

/// An entry in its parts: the authority of an outbound path, and the segments (`None`: a
/// parameter). `None` when it is not valid.
fn parts(entry: &str) -> Option<(Option<&str>, Vec<Option<&str>>)> {
    if entry.len() > MAX_PATH_LEN {
        return None;
    }
    let (authority, path) = entry.split_at(entry.find('/')?);
    let authority = (!authority.is_empty()).then_some(authority);
    if let Some(text) = authority {
        // The report holds the redacted form of an authority: another one never matches.
        let known = matches!(ScopeKey::parse(text), Some(ScopeKey::Authority(_)));
        if !known || scope::redact_authority(text) != text {
            return None;
        }
    }
    let segments = split_path(path);
    let last = segments.len() - 1;
    if last == 0 && segments[0].is_empty() || segments.len() > MAX_SEGMENTS {
        return None;
    }
    let segments = segments
        .into_iter()
        .enumerate()
        .map(|(i, segment)| {
            let word = |s: &str, extra: &[u8]| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
            };
            if let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                return (!name.is_empty() && word(name, b"_-")).then_some(None);
            }
            // A value that redaction hides is never a literal of a template (spec §6).
            let valid = (!segment.is_empty() || i == last)
                && word(segment, b"._~+:=-")
                && segment_rule(segment).is_none();
            valid.then_some(Some(segment))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((authority, segments))
}

impl Paths {
    /// Whether `entry` is `[<host>:<port>]/<segment>/…`, with `{name}` for a parameter.
    pub fn valid(entry: &str) -> bool {
        parts(entry).is_some()
    }

    /// The valid entries of `entries`; the others are left out. The order changes nothing.
    pub fn new<'a>(entries: impl IntoIterator<Item = &'a str>) -> Paths {
        let mut paths = Paths::default();
        let mut entries: Vec<&str> = entries.into_iter().collect();
        entries.sort_unstable();
        entries.dedup();
        for entry in entries {
            let Some((authority, segments)) = parts(entry) else {
                continue;
            };
            let mut tree = match authority {
                Some(authority) => paths.outbound.entry(authority.to_string()).or_default(),
                None => &mut paths.inbound,
            };
            for segment in segments {
                tree = match segment {
                    Some(literal) => tree.literals.entry(literal.to_string()).or_default(),
                    None => tree.param.get_or_insert_with(Default::default),
                };
            }
            paths.entries.push(entry.to_string());
        }
        paths
    }

    /// The entries of a comma-separated list, or why it is refused.
    pub fn parse(list: &str) -> Result<Paths, String> {
        let entries: Vec<&str> = list.split(',').filter(|_| !list.is_empty()).collect();
        if entries.len() > MAX_PATHS {
            return Err(format!("expected at most {MAX_PATHS} paths"));
        }
        if let Some(at) = entries.iter().position(|entry| !Paths::valid(entry)) {
            return Err(format!(
                "entry {} is not a path such as /products/{{sku}} or users.shop.svc:80/users/{{id}}",
                at + 1
            ));
        }
        Ok(Paths::new(entries))
    }

    /// The entries, sorted.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The first position of the paths of a scope.
    pub(super) fn root(&self, direction: Direction, key: &ScopeKey) -> At<'_> {
        match (direction, key) {
            (Direction::Inbound, _) => Some(&self.inbound),
            (Direction::Outbound, ScopeKey::Authority(authority)) => self.outbound.get(authority),
            (Direction::Outbound, ScopeKey::Port(_)) => None,
        }
    }
}
