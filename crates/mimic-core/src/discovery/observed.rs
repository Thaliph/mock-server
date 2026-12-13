//! What one endpoint has shown of its query, headers and bodies (spec §6): schemas and
//! volatility, merged as one value. Everything is redacted before it is inferred or hashed.

use crate::compact::{Name, SortedMap, SortedSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use xxhash_rust::xxh3::xxh3_64;

use super::check::Violation;
use super::placeholder::is_marked;
use super::redact::Redactor;
use super::schema::{
    MAX_NAME, MAX_NODES, MAX_PARAMS, Pair, Params, Schema, cut_name, header_pairs, query_pairs,
};
use super::volatile::{MAX_FIELDS, Volatility};
use crate::grpc::redact::{Direction as GrpcDirection, FieldNames, GrpcRedactor};
use crate::grpc::schema::Schema as GrpcSchema;
use crate::grpc::wire::{MAX_DEPTH, MAX_FIELDS as MAX_GRPC_FIELDS, Message, Value as WireValue};

/// A body over this is not parsed (encoded or decoded): media type and size only.
pub const MAX_BODY: usize = 256 * 1024;
/// Media types kept per side of an endpoint (the first in byte order).
const MAX_MEDIA: usize = 16;
/// Longest media type kept.
const MAX_MEDIA_LEN: usize = 100;
/// Levels and array items walked for volatile leaves, as for schemas.
pub(crate) const MAX_LEVEL: usize = 16;
pub(crate) const MAX_ITEMS: usize = 256;

/// Upper bound of the serialised `Observed` of one endpoint, from the caps of spec §6: 512
/// nodes per body schema, 64 keys per query, form or header set, 128 volatile fields, 16 media
/// types per side. A name (key, header, field) is at most `MAX_NAME` bytes (spec §6), six times
/// that once escaped in JSON, and is counted twice in a schema node (`properties` and
/// `required`). A volatile field is a path of up to `MAX_LEVEL` names.
pub const fn state_bound() -> usize {
    const NAME: usize = 6 * MAX_NAME;
    const NODE: usize = 2 * NAME + 300;
    const SCHEMA: usize = MAX_NODES * NODE;
    const PARAMS: usize = MAX_PARAMS * (NAME + NODE) + 100;
    const MEDIA: usize = MAX_MEDIA_LEN + 100 + SCHEMA + PARAMS;
    const FIELD: usize = MAX_MEDIA_LEN + 16 + (MAX_LEVEL + 1) * (NAME + 1) + 32 * 24 + 100;
    // Query, then request and response headers, then two sides of media types.
    3 * PARAMS + 2 * MAX_MEDIA * MEDIA + MAX_FIELDS * FIELD + 1024
}

/// One exchange as the schemas see it. Bodies are already content-decoded.
#[derive(Debug, Clone, Default)]
pub struct Observation<'a> {
    pub query: &'a str,
    pub req_headers: &'a [(&'a str, &'a str)],
    pub req_body: Option<&'a [u8]>,
    pub resp_headers: &'a [(&'a str, &'a str)],
    pub resp_body: Option<&'a [u8]>,
    /// HTTP/2 response trailers (gRPC, spec §6.4); empty without.
    pub resp_trailers: &'a [(&'a str, &'a str)],
    /// When the response body bytes arrived, for a gRPC stream (spec §6.4); empty without.
    pub resp_marks: &'a [crate::grpc::record::Mark],
}

/// The bodies of one media type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Media {
    count: u64,
    bytes: u64,
    /// JSON bodies.
    json: Option<Schema>,
    /// Form bodies: the schema of the equivalent query.
    form: Option<Params>,
}

impl Media {
    fn merge(mut self, other: Self) -> Self {
        self.count = self.count.saturating_add(other.count);
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.json = merge_opt(self.json, other.json, Schema::merge);
        self.form = merge_opt(self.form, other.form, Params::merge);
        self
    }
}

fn merge_opt<T>(a: Option<T>, b: Option<T>, f: impl FnOnce(T, T) -> T) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(f(a, b)),
        (a, b) => a.or(b),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Side {
    headers: Params,
    bodies: SortedMap<Name, Media>,
}

impl Side {
    fn merge(mut self, other: Self) -> Self {
        self.headers = self.headers.merge(other.headers);
        for (media, m) in other.bodies {
            let merged = match self.bodies.remove(&media) {
                Some(mine) => mine.merge(m),
                None => m,
            };
            self.bodies.insert(media, merged);
        }
        while self.bodies.len() > MAX_MEDIA {
            self.bodies.pop_last();
        }
        self
    }

    fn check(&self) -> Result<(), Violation> {
        self.headers.check()?;
        if self.bodies.len() > MAX_MEDIA {
            return Err(Violation::MediaTypes);
        }
        for media in self.bodies.values() {
            if let Some(schema) = &media.json {
                schema.check()?;
            }
            if let Some(form) = &media.form {
                form.check()?;
            }
        }
        Ok(())
    }

    fn redact_names(&mut self, redactor: &Redactor) {
        self.headers.redact_header_names(redactor);
        for media in self.bodies.values_mut() {
            if let Some(schema) = &mut media.json {
                schema.redact_names(redactor);
            }
            if let Some(form) = &mut media.form {
                form.redact_names(redactor);
            }
        }
    }

    fn to_json(&self) -> Value {
        let bodies: Map<String, Value> = self
            .bodies
            .iter()
            .map(|(media, m)| {
                let mut o = Map::new();
                o.insert("count".into(), json!(m.count));
                o.insert("bytes".into(), json!(m.bytes));
                if let Some(s) = &m.json {
                    o.insert("schema".into(), s.to_json());
                } else if let Some(p) = &m.form {
                    o.insert("schema".into(), p.to_json());
                }
                (media.to_string(), o.into())
            })
            .collect();
        json!({"headers": self.headers.to_json(), "body": bodies})
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    query: Params,
    request: Side,
    response: Side,
    fields: Volatility,
}

/// True when a redacted value carries a placeholder or the legacy marker (the whole value or a
/// part of it).
fn redacted(value: &str) -> bool {
    is_marked(value)
}

/// The fields of one exchange that were counted already: `n` counts an exchange once.
pub(super) type Seen = SortedSet<Name>;

fn observe(fields: &mut Volatility, seen: &mut Seen, field: Name, value: &str, redacted: bool) {
    if seen.contains(&field) {
        fields.observe_again(&field, value, redacted);
    } else {
        fields.observe(&field, value, redacted);
        seen.insert(field);
    }
}

pub(super) fn observe_pairs(
    fields: &mut Volatility,
    seen: &mut Seen,
    prefix: &str,
    pairs: &[Pair],
) {
    for p in pairs {
        let field = format!("{prefix}/{}", p.key);
        observe(fields, seen, field.into(), &p.value, redacted(&p.value));
    }
}

pub(crate) fn pointer_token(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// Observes the scalar leaves of a redacted JSON value; array indices are `*`.
pub(super) fn observe_leaves(
    fields: &mut Volatility,
    seen: &mut Seen,
    prefix: &str,
    pointer: &str,
    value: &Value,
    level: usize,
) {
    if level > MAX_LEVEL {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let p = format!("{pointer}/{}", pointer_token(cut_name(k)));
                observe_leaves(fields, seen, prefix, &p, v, level + 1);
            }
        }
        Value::Array(items) => {
            let p = format!("{pointer}/*");
            for v in items.iter().take(MAX_ITEMS) {
                observe_leaves(fields, seen, prefix, &p, v, level + 1);
            }
        }
        leaf => {
            let text = leaf.to_string();
            let is_redacted = leaf.as_str().is_some_and(redacted);
            observe(
                fields,
                seen,
                format!("{prefix}{pointer}").into(),
                &text,
                is_redacted,
            );
        }
    }
}

fn header<'a>(headers: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}

/// What a body turned out to be, redacted.
pub(crate) enum Content {
    /// Not parsed: another media type, or over `MAX_BODY`.
    Opaque,
    Json {
        value: Value,
        schema: Schema,
    },
    Form {
        pairs: Vec<Pair>,
        params: Params,
    },
}

/// A body with a `content-type`, parsed once for both the schemas and the samples.
pub(crate) struct Parsed {
    pub media: String,
    pub size: usize,
    pub content: Content,
    /// XXH3 of the schema skeleton; 0 for an opaque body.
    pub shape: u64,
    /// Field names held by the redacted gRPC message (spec §6.5); empty otherwise.
    pub fields: FieldNames,
}

/// True for the media types whose bodies are parsed (JSON and urlencoded forms); the others
/// are kept as media type and size only.
pub(super) fn parsed_media(media: &str) -> bool {
    media == "application/json"
        || media.ends_with("+json")
        || media == "application/x-www-form-urlencoded"
        || crate::grpc::record::is_protobuf_media(media)
}

/// XXH3 of the schema skeleton of a redacted body: a JSON value, or the pairs of a form.
pub(super) fn body_shape(media: &str, value: &Value, form: Option<Vec<Pair>>) -> u64 {
    if let Some(pairs) = form {
        return xxh3_64(Params::from_pairs(&pairs).to_json().to_string().as_bytes());
    }
    if parsed_media(media) {
        return xxh3_64(Schema::infer(value).to_json().to_string().as_bytes());
    }
    0
}

/// The field that a volatile field is recorded under once names are redacted: itself when its
/// query key, header or form field is redacted, the field of the first redacted key on the
/// way to a JSON leaf. `None` when no name is redacted.
fn named_secret(redactor: &Redactor, field: &str) -> Option<String> {
    if let Some(name) = field.strip_prefix("query/") {
        return redactor.name_matches(name).then(|| field.to_string());
    }
    if let Some(name) = field
        .strip_prefix("request.header/")
        .or_else(|| field.strip_prefix("response.header/"))
    {
        return redactor
            .header_name_matches(name)
            .then(|| field.to_string());
    }
    let rest = field
        .strip_prefix("request.body/")
        .or_else(|| field.strip_prefix("response.body/"))?;
    // The media type is `type/subtype`; a form field is the whole rest, a JSON key a token.
    let mut parts = rest.splitn(3, '/');
    let (Some(_), Some(media), Some(keys)) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if media == "x-www-form-urlencoded" {
        return redactor.name_matches(keys).then(|| field.to_string());
    }
    let start = field.len() - keys.len();
    let mut end = start;
    for token in keys.split('/') {
        end += token.len();
        if token != "*" && redactor.name_matches(&token.replace("~1", "/").replace("~0", "~")) {
            return Some(field[..end].to_string());
        }
        end += 1;
    }
    None
}

/// The names context of one side.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Naming<'a> {
    pub schema: &'a GrpcSchema,
    pub method: &'a str,
    pub direction: GrpcDirection,
}

/// The subset of `names` whose paths exist as fields in the redacted `message` (spec §6.5).
fn held(names: &FieldNames, message: &Message) -> FieldNames {
    fn walk(
        names: &FieldNames,
        message: &Message,
        path: &mut Vec<u32>,
        depth: usize,
        budget: &mut usize,
        out: &mut FieldNames,
    ) {
        for field in &message.fields {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            path.push(field.number);
            if let Some(name) = names.get(path.as_slice()) {
                out.entry(path.clone()).or_insert_with(|| name.clone());
            }
            if let WireValue::Message(inner) = &field.value
                && depth < MAX_DEPTH
            {
                walk(names, inner, path, depth + 1, budget, out);
            }
            path.pop();
        }
    }
    let mut out = FieldNames::new();
    let mut budget = MAX_GRPC_FIELDS;
    walk(names, message, &mut Vec::new(), 1, &mut budget, &mut out);
    out
}

/// The canonical JSON of the redacted message and the held field names, as §6.4 and §6.5 keep them.
pub(super) fn grpc_redacted(
    redactor: &Redactor,
    message: &Message,
    names: &FieldNames,
) -> Option<(Value, FieldNames)> {
    let redacted = GrpcRedactor::new(redactor.clone(), Vec::new())
        .message("", GrpcDirection::Request, message, names)
        .ok()?;
    let fields = if names.is_empty() {
        FieldNames::new()
    } else {
        held(names, &redacted)
    };
    Some((redacted.to_json(), fields))
}

/// The canonical JSON of the redacted first message of a gRPC body (spec §6.4) and its held names.
fn grpc_value(
    redactor: &Redactor,
    encoding: Option<&str>,
    body: &[u8],
    naming: Option<Naming<'_>>,
) -> Option<(Value, FieldNames)> {
    let message = crate::grpc::record::first_message(encoding, body).ok()?;
    let names = naming
        .map(|n| n.schema.names(n.method, n.direction, &message))
        .unwrap_or_default();
    grpc_redacted(redactor, &message, &names)
}

/// Parses a body (already content-decoded) by its `content-type`; nothing without one.
pub(crate) fn parse(
    redactor: &Redactor,
    headers: &[(&str, &str)],
    body: &[u8],
    naming: Option<Naming<'_>>,
) -> Option<Parsed> {
    let media = header(headers, "content-type")?
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media.is_empty() || media.len() > MAX_MEDIA_LEN {
        return None;
    }
    let mut content = Content::Opaque;
    let mut shape = 0;
    let mut fields = FieldNames::new();
    if body.len() <= MAX_BODY {
        if crate::grpc::record::is_protobuf_media(&media) {
            // The first message, redacted before anything keeps it (spec §6.4).
            if let Some((value, kept)) =
                grpc_value(redactor, header(headers, "grpc-encoding"), body, naming)
            {
                let schema = Schema::infer(&value);
                shape = xxh3_64(schema.to_json().to_string().as_bytes());
                content = Content::Json { value, schema };
                fields = kept;
            }
        } else if media == "application/json" || media.ends_with("+json") {
            if let Ok(mut value) = serde_json::from_slice::<Value>(body) {
                redactor.json(&mut value);
                let schema = Schema::infer(&value);
                shape = xxh3_64(schema.to_json().to_string().as_bytes());
                content = Content::Json { value, schema };
            }
        } else if media == "application/x-www-form-urlencoded" {
            let text = String::from_utf8_lossy(body);
            let pairs = query_pairs(redactor, &text);
            let params = Params::from_pairs(&pairs);
            shape = xxh3_64(params.to_json().to_string().as_bytes());
            content = Content::Form { pairs, params };
        }
    }
    Some(Parsed {
        media,
        size: body.len(),
        content,
        shape,
        fields,
    })
}

impl Observed {
    /// Records one exchange: the same as merging the one-exchange value.
    pub fn record(&mut self, redactor: &Redactor, o: &Observation<'_>) {
        self.record_parsed(redactor, redactor, o, None);
    }

    /// As `record`, and hands back the parsed request and response bodies for the samples.
    pub(super) fn record_parsed(
        &mut self,
        request_redactor: &Redactor,
        response_redactor: &Redactor,
        o: &Observation<'_>,
        naming: Option<(&GrpcSchema, &str)>,
    ) -> (Option<Parsed>, Option<Parsed>) {
        let query = query_pairs(request_redactor, o.query);
        let mut seen = Seen::new();
        observe_pairs(&mut self.fields, &mut seen, "query", &query);
        self.query = std::mem::take(&mut self.query).merge(Params::from_pairs(&query));

        let req = header_pairs(request_redactor, o.req_headers);
        observe_pairs(&mut self.fields, &mut seen, "request.header", &req);
        let resp = header_pairs(response_redactor, o.resp_headers);
        observe_pairs(&mut self.fields, &mut seen, "response.header", &resp);

        let mut request = Side {
            headers: Params::from_pairs(&req),
            ..Side::default()
        };
        let mut response = Side {
            headers: Params::from_pairs(&resp),
            ..Side::default()
        };
        let req_body = self.body(
            request_redactor,
            &mut seen,
            "request.body",
            &mut request,
            o.req_headers,
            o.req_body,
            naming.map(|(schema, method)| Naming {
                schema,
                method,
                direction: GrpcDirection::Request,
            }),
        );
        let resp_body = self.body(
            response_redactor,
            &mut seen,
            "response.body",
            &mut response,
            o.resp_headers,
            o.resp_body,
            naming.map(|(schema, method)| Naming {
                schema,
                method,
                direction: GrpcDirection::Response,
            }),
        );
        self.request = std::mem::take(&mut self.request).merge(request);
        self.response = std::mem::take(&mut self.response).merge(response);
        (req_body, resp_body)
    }

    #[allow(clippy::too_many_arguments)]
    fn body(
        &mut self,
        redactor: &Redactor,
        seen: &mut Seen,
        prefix: &str,
        side: &mut Side,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        naming: Option<Naming<'_>>,
    ) -> Option<Parsed> {
        let parsed = parse(redactor, headers, body?, naming)?;
        let field = format!("{prefix}/{}", parsed.media);
        let mut m = Media {
            count: 1,
            bytes: parsed.size as u64,
            ..Media::default()
        };
        match &parsed.content {
            Content::Json { value, schema } => {
                observe_leaves(&mut self.fields, seen, &field, "", value, 1);
                m.json = Some(schema.clone());
            }
            Content::Form { pairs, params } => {
                observe_pairs(&mut self.fields, seen, &field, pairs);
                m.form = Some(params.clone());
            }
            Content::Opaque => {}
        }
        side.bodies.insert(Name::from(parsed.media.as_str()), m);
        Some(parsed)
    }

    /// The query, headers, bodies and volatile fields are within their bounds.
    pub(super) fn check(&self) -> Result<(), Violation> {
        self.query.check()?;
        self.request.check()?;
        self.response.check()?;
        self.fields.check()
    }

    /// The §6 redaction again on the volatile fields: those named after a name of `redactor`,
    /// and `changed` (reached by a sample that re-redaction changed), become redacted and
    /// lose the hashes of their values.
    pub(super) fn re_redact(
        &mut self,
        request_redactor: &Redactor,
        response_redactor: &Redactor,
        changed: &SortedSet<Name>,
    ) {
        self.query.redact_names(request_redactor);
        self.request.redact_names(request_redactor);
        self.response.redact_names(response_redactor);
        self.fields.redact(|field| {
            let redactor = if field.starts_with("response.") {
                response_redactor
            } else {
                request_redactor
            };
            named_secret(redactor, field)
                .or_else(|| changed.contains(field).then(|| field.to_string()))
        });
    }

    pub fn volatility(&self) -> &Volatility {
        &self.fields
    }

    pub fn merge(self, other: Self) -> Self {
        Self {
            query: self.query.merge(other.query),
            request: self.request.merge(other.request),
            response: self.response.merge(other.response),
            fields: self.fields.merge(other.fields),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "query": self.query.to_json(),
            "request": self.request.to_json(),
            "response": self.response.to_json(),
            "fields": self.fields.to_json(),
        })
    }
}
