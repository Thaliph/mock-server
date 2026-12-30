//! The request signature (spec §8): what of a request is compared with the samples, redacted
//! as the recorder would have redacted it, and the fields of a request or of a sample.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use xxhash_rust::xxh3::xxh3_64;

use crate::discovery::observed::{Content, MAX_ITEMS, MAX_LEVEL, parse, pointer_token};
use crate::discovery::placeholder::is_marked;
use crate::discovery::redact::{self, Redactor};
use crate::discovery::schema::{cut_name, query_pairs};
use crate::discovery::scope::authority_key;
use crate::discovery::template::split_path;

use super::Request;

/// The media type that a body is compared under (spec §8): the media types of a gRPC message,
/// `application/grpc` and `application/grpc+proto`, are one.
pub(super) fn compared_media(media: &str) -> &str {
    if media == "application/grpc+proto" {
        "application/grpc"
    } else {
        media
    }
}

/// A field name of a list of the endpoint (`volatile`, `redacted`) with the media type of a
/// gRPC body in the compared form.
pub(super) fn compared_name(name: &str) -> String {
    match name.strip_prefix("request.body/application/grpc+proto/") {
        Some(rest) => format!("request.body/application/grpc/{rest}"),
        None => name.to_string(),
    }
}

/// One field: the name it has in the endpoint's `volatile` and `redacted` lists (array
/// indices written `*`), its values in order, and whether one of them holds the marker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    star: String,
    values: Vec<String>,
    marked: bool,
}

/// The query and body fields of a request or of a sample's request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Fields {
    entries: BTreeMap<String, Entry>,
}

/// Fields as they are compared: sorted `(name hash, value hash)`, and the sorted hashes of
/// the names whose value holds the marker.
#[derive(Debug, Default)]
pub(super) struct Hashed {
    pub fields: Vec<(u64, u64)>,
    pub marked: Vec<u64>,
}

fn hash_values(values: &[String]) -> u64 {
    // A string is never `0xFF` in UTF-8: the separator cannot be part of a value.
    xxh3_64(values.join("\u{ff}").as_bytes())
}

impl Fields {
    fn add(&mut self, name: String, star: String, value: String) {
        let marked = is_marked(&value);
        let entry = self.entries.entry(name).or_insert_with(|| Entry {
            star,
            values: Vec::new(),
            marked: false,
        });
        entry.marked |= marked;
        entry.values.push(value);
    }

    /// `query/<key>`, values in order.
    pub(super) fn query<'a>(&mut self, pairs: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (key, value) in pairs {
            let name = format!("query/{key}");
            self.add(name.clone(), name, value.to_string());
        }
    }

    /// `request.header/<lower-name>`, values in order (#989).
    pub(super) fn headers<'a>(&mut self, pairs: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (key, value) in pairs {
            let name = format!("request.header/{key}");
            self.add(name.clone(), name, value.to_string());
        }
    }

    /// `request.body/<media>/<key>` of a form.
    pub(super) fn form<'a>(
        &mut self,
        media: &str,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) {
        for (key, value) in pairs {
            let name = format!("request.body/{media}/{key}");
            self.add(name.clone(), name, value.to_string());
        }
    }

    /// `request.body/<media><pointer>` of every scalar leaf of a JSON body, as the recorder
    /// names them.
    pub(super) fn json(&mut self, media: &str, value: &Value) {
        let prefix = format!("request.body/{}", compared_media(media));
        self.leaves(&prefix, (String::new(), String::new()), value, 1);
    }

    fn leaves(&mut self, prefix: &str, at: (String, String), value: &Value, level: usize) {
        if level > MAX_LEVEL {
            return;
        }
        let (pointer, star) = &at;
        match value {
            Value::Object(map) => {
                for (key, v) in map {
                    let token = pointer_token(cut_name(key));
                    let next = (format!("{pointer}/{token}"), format!("{star}/{token}"));
                    self.leaves(prefix, next, v, level + 1);
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().take(MAX_ITEMS).enumerate() {
                    let next = (format!("{pointer}/{i}"), format!("{star}/*"));
                    self.leaves(prefix, next, v, level + 1);
                }
            }
            leaf => self.add(
                format!("{prefix}{pointer}"),
                format!("{prefix}{star}"),
                leaf.to_string(),
            ),
        }
    }

    /// The fields to compare for an endpoint: those whose name is not in `excluded`, and
    /// `path/<n>` for the segments of `path` at the parameter `positions` of its template.
    pub(super) fn hashed(
        &self,
        excluded: &BTreeSet<String>,
        path: (&[String], &[usize]),
    ) -> Hashed {
        let mut out = Hashed::default();
        let mut push = |name: &str, values: &[String], marked: bool| {
            let name = xxh3_64(name.as_bytes());
            out.fields.push((name, hash_values(values)));
            if marked {
                out.marked.push(name);
            }
        };
        for (name, entry) in &self.entries {
            if !excluded.contains(entry.star.as_str()) {
                push(name, &entry.values, entry.marked);
            }
        }
        let (segments, positions) = path;
        for position in positions {
            if let Some(segment) = segments.get(*position) {
                let marked = is_marked(segment);
                push(
                    &format!("path/{}", position + 1),
                    std::slice::from_ref(segment),
                    marked,
                );
            }
        }
        out.fields.sort_unstable();
        out.marked.sort_unstable();
        out.marked.dedup();
        out
    }
}

/// A request as it is looked up: redacted as the recorder redacts an outbound request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    authority: String,
    path: String,
    segments: Vec<String>,
    grpc: bool,
    media: Option<String>,
    fields: Fields,
}

impl Signature {
    /// The scope key of the request (spec §6.1).
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The path, redacted.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The query and body fields compared, by name, with their values in order.
    pub fn fields(&self) -> BTreeMap<&str, &[String]> {
        self.fields
            .entries
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.values.as_slice()))
            .collect()
    }

    pub(super) fn is_grpc(&self) -> bool {
        self.grpc
    }

    pub(super) fn segments(&self) -> &[String] {
        &self.segments
    }

    /// The media type of the parsed body, when it has one.
    pub(super) fn media(&self) -> Option<&str> {
        self.media.as_deref()
    }

    pub(super) fn request_fields(&self) -> &Fields {
        &self.fields
    }
}

/// A gRPC request: HTTP/2 with, among the values of `content-type`, `application/grpc` or
/// `application/grpc+…`.
pub fn is_grpc<'a>(h2: bool, mut content_types: impl Iterator<Item = &'a str>) -> bool {
    h2 && content_types.any(|value| {
        let media = value.split(';').next().unwrap_or_default().trim();
        media.to_ascii_lowercase().starts_with("application/grpc")
    })
}

/// The signature of a request. `redactor` holds the names of `MIMIC_DISCOVERY_REDACT_NAMES`;
/// the outbound request view of spec §6.1 is added here.
pub fn signature(redactor: &Redactor, req: &Request<'_>) -> Signature {
    signature_with_headers(redactor, req, &[])
}

/// The signature of a request including any explicitly allowlisted non-secret business headers
/// from `spec.mock.matchHeaders` (#989).
pub fn signature_with_headers(
    redactor: &Redactor,
    req: &Request<'_>,
    match_headers: &[String],
) -> Signature {
    let allowed =
        super::matching::sanitize_match_headers(match_headers.iter().map(String::as_str), redactor);
    let redactor = redactor
        .with_allowed_outbound_headers(allowed.iter().map(String::as_str))
        .outbound_request();
    let default_port = if req.tls { 443 } else { 80 };
    let authority = authority_key(req.target, default_port, req.sni, req.dst);
    let path = redact::path(req.path);
    let segments = split_path(&path).into_iter().map(str::to_string).collect();

    let content_types = req
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| *value);

    let mut fields = Fields::default();
    let query = query_pairs(&redactor, req.query);
    fields.query(query.iter().map(|p| (p.key.as_str(), p.value.as_str())));
    if !allowed.is_empty() {
        for (name, value) in req.headers {
            let lower = name.to_ascii_lowercase();
            if allowed.binary_search(&lower).is_ok() {
                let redacted = redactor.header(&lower, value);
                fields.headers([(lower.as_str(), redacted.as_str())]);
            }
        }
    }
    let mut media = None;
    if let Some(parsed) = req
        .body
        .and_then(|body| parse(&redactor, req.headers, body, None))
    {
        match &parsed.content {
            Content::Opaque => {}
            Content::Json { value, .. } => {
                fields.json(&parsed.media, value);
                media = Some(compared_media(&parsed.media).to_string());
            }
            Content::Form { pairs, .. } => {
                fields.form(
                    &parsed.media,
                    pairs.iter().map(|p| (p.key.as_str(), p.value.as_str())),
                );
                media = Some(parsed.media.clone());
            }
        }
    }
    Signature {
        authority,
        path,
        segments,
        grpc: is_grpc(req.h2, content_types),
        media,
        fields,
    }
}
