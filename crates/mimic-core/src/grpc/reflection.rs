//! gRPC server reflection (spec §6.5, GRP-49, GRP-50): the requests and responses of
//! `ServerReflectionInfo`, and the rounds and the budget of one lookup, without I/O. The
//! caller (the sidecar) sends each `Round` on its own stream and hands back the answer; every
//! bound of the spec is enforced here, on the untrusted answers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::frame::{HEADER, encode_frame};
use super::schema::MAX_NAME_LEN;
use super::wire::{Field, Message, Raw, Reader, Value, WireError};

/// All answer bodies of one lookup, 5-byte frame headers included.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Outbound request body bytes of one round.
pub const MAX_ROUND_BYTES: usize = 64 * 1024;
/// Distinct file names held.
pub const MAX_FILES: usize = 256;
/// `file_containing_symbol` requests.
pub const MAX_SERVICES: usize = 64;
pub const MAX_DEPENDENCY_ROUNDS: usize = 6;
/// Maximum gRPC frames accepted in one answer body.
const MAX_ANSWER_FRAMES: usize = 1024;
/// Maximum entries decoded in a single `ListServiceResponse` or `FileDescriptorResponse`.
const MAX_RESPONSE_ENTRIES: usize = 1024;
/// Listed by a reflection server but never asked.
pub const REFLECTION_SERVICES: [&str; 2] = [
    "grpc.reflection.v1.ServerReflection",
    "grpc.reflection.v1alpha.ServerReflection",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V1,
    V1Alpha,
}

impl Version {
    /// The gRPC path of `ServerReflectionInfo`.
    pub fn path(self) -> &'static str {
        match self {
            Version::V1 => "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            Version::V1Alpha => "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
        }
    }

    /// The `version` of the `grpc reflection loaded` line.
    pub fn label(self) -> &'static str {
        match self {
            Version::V1 => "v1",
            Version::V1Alpha => "v1alpha",
        }
    }
}

/// The `result` label of `mimic_grpc_reflection_total` (§6.5). Step 5 gives `Loaded`, `Timeout`, `Limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupResult {
    Loaded,
    Unavailable,
    Timeout,
    TooLarge,
    Invalid,
    Limit,
}

impl LookupResult {
    pub fn label(self) -> &'static str {
        match self {
            LookupResult::Loaded => "loaded",
            LookupResult::Unavailable => "unavailable",
            LookupResult::Timeout => "timeout",
            LookupResult::TooLarge => "too_large",
            LookupResult::Invalid => "invalid",
            LookupResult::Limit => "limit",
        }
    }
}

/// One `ServerReflectionRequest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    ListServices,
    FileContainingSymbol(&'a str),
    FileByFilename(&'a str),
}

impl Request<'_> {
    /// The `ServerReflectionRequest` payload, without its frame.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let (number, text) = match *self {
            Request::ListServices => (7, ""),
            Request::FileContainingSymbol(symbol) => (4, symbol),
            Request::FileByFilename(name) => (3, name),
        };
        Message {
            fields: vec![Field {
                number,
                value: Value::Str(text.to_string()),
            }],
        }
        .encode()
    }
}

/// One `ServerReflectionResponse`, as far as a lookup reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// The service names of a `list_services_response`, in wire order.
    Services(Vec<String>),
    /// The `file_descriptor_proto` bytes of a `file_descriptor_response`, in wire order.
    Files(Vec<Vec<u8>>),
    /// An `error_response`; its code and message are not kept.
    Error,
    /// No response that a lookup reads.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectionError {
    TooLarge,
    Malformed,
}

impl From<WireError> for ReflectionError {
    fn from(_: WireError) -> ReflectionError {
        ReflectionError::Malformed
    }
}

/// The bytes of a length-delimited field; another wire type is malformed.
fn bytes(raw: Raw<'_>) -> Result<&[u8], ReflectionError> {
    match raw {
        Raw::Len(bytes) => Ok(bytes),
        _ => Err(ReflectionError::Malformed),
    }
}

fn string(raw: Raw<'_>) -> Result<&str, ReflectionError> {
    std::str::from_utf8(bytes(raw)?).map_err(|_| ReflectionError::Malformed)
}

impl Response {
    /// Reads a payload with the wire reader. Of the fields 4 to 7 the last one decides the
    /// response (a oneof); the same field again appends to its list (protobuf merge).
    pub fn decode(payload: &[u8]) -> Result<Response, ReflectionError> {
        if payload.len() > MAX_RESPONSE_BYTES {
            return Err(ReflectionError::TooLarge);
        }
        let mut response = Response::Other;
        let mut reader = Reader::new(payload);
        while let Some((number, raw)) = reader.next()? {
            match number {
                1 | 2 => {
                    bytes(raw)?;
                }
                4 => {
                    let used = match &response {
                        Response::Files(held) => held.len(),
                        _ => 0,
                    };
                    let limit = MAX_RESPONSE_ENTRIES.saturating_sub(used);
                    let files = file_descriptors(bytes(raw)?, limit)?;
                    match &mut response {
                        Response::Files(held) => held.extend(files),
                        _ => response = Response::Files(files),
                    }
                }
                5 => {
                    bytes(raw)?;
                    response = Response::Other;
                }
                6 => {
                    let used = match &response {
                        Response::Services(held) => held.len(),
                        _ => 0,
                    };
                    let limit = MAX_RESPONSE_ENTRIES.saturating_sub(used);
                    let services = services(bytes(raw)?, limit)?;
                    match &mut response {
                        Response::Services(held) => held.extend(services),
                        _ => response = Response::Services(services),
                    }
                }
                7 => {
                    check_error(bytes(raw)?)?;
                    response = Response::Error;
                }
                _ => {}
            }
        }
        Ok(response)
    }
}

/// `FileDescriptorResponse`: the bytes of each `file_descriptor_proto` (1).
fn file_descriptors(payload: &[u8], limit: usize) -> Result<Vec<Vec<u8>>, ReflectionError> {
    let mut files = Vec::new();
    let mut reader = Reader::new(payload);
    while let Some((number, raw)) = reader.next()? {
        if number == 1 {
            if files.len() >= limit {
                return Err(ReflectionError::TooLarge);
            }
            files.push(bytes(raw)?.to_vec());
        }
    }
    Ok(files)
}

/// `ListServiceResponse`: the `name` (1) of each `ServiceResponse` (1).
fn services(payload: &[u8], limit: usize) -> Result<Vec<String>, ReflectionError> {
    let mut names = Vec::new();
    let mut reader = Reader::new(payload);
    while let Some((number, raw)) = reader.next()? {
        if number != 1 {
            continue;
        }
        if names.len() >= limit {
            return Err(ReflectionError::TooLarge);
        }
        let mut name = String::new();
        let mut service = Reader::new(bytes(raw)?);
        while let Some((number, raw)) = service.next()? {
            if number == 1 {
                string(raw)?.clone_into(&mut name);
            }
        }
        names.push(name);
    }
    Ok(names)
}

/// `ErrorResponse`: `error_code` (1) and `error_message` (2) are checked, then dropped.
fn check_error(payload: &[u8]) -> Result<(), ReflectionError> {
    let mut reader = Reader::new(payload);
    while let Some((number, raw)) = reader.next()? {
        match (number, raw) {
            (1, Raw::Varint(_)) | (2, Raw::Len(_)) => {}
            (1 | 2, _) => return Err(ReflectionError::Malformed),
            _ => {}
        }
    }
    Ok(())
}

/// The `name` (1) of a `FileDescriptorProto`, checking UTF-8 on `name` (1) and `dependency` (3).
fn file_head_name(file: &[u8]) -> Result<&str, ReflectionError> {
    let mut name = "";
    let mut reader = Reader::new(file);
    while let Some((number, raw)) = reader.next()? {
        match number {
            1 => name = string(raw)?,
            3 => {
                string(raw)?;
            }
            _ => {}
        }
    }
    Ok(name)
}

/// Visits each `dependency` (3) of a `FileDescriptorProto` without allocating.
fn visit_file_deps<'a>(file: &'a [u8], mut f: impl FnMut(&'a str)) {
    let mut reader = Reader::new(file);
    while let Ok(Some((number, raw))) = reader.next() {
        if number == 3
            && let Ok(dep) = string(raw)
        {
            f(dep);
        }
    }
}

/// The requests of one round, one §6.2 frame each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    pub version: Version,
    pub body: Vec<u8>,
}

/// The end of the round sent last: the HTTP status, the raw `grpc-status` (from the trailers,
/// or the headers of a trailers-only answer) and the body read.
#[derive(Debug, Clone, Copy)]
pub struct Answer<'a> {
    pub http_status: u16,
    pub grpc_status: Option<&'a str>,
    pub body: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Send(Round),
    Done(Result<Files, LookupResult>),
}

/// The files of a loaded lookup, by file name. Its `Debug` shows the version and the count
/// only: a descriptor never reaches a log (§6.5 custody).
#[derive(Clone, PartialEq, Eq)]
pub struct Files {
    version: Version,
    files: BTreeMap<String, Vec<u8>>,
}

impl Files {
    pub fn version(&self) -> Version {
        self.version
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The files in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
    }
}

impl fmt::Debug for Files {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Files")
            .field("version", &self.version)
            .field("files", &self.files.len())
            .finish()
    }
}

/// Where a lookup stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Round 1: `list_services`.
    List,
    /// Round 2: one `file_containing_symbol` per service.
    Symbols,
    /// A dependency round (1 to `MAX_DEPENDENCY_ROUNDS`): `file_by_filename`.
    Imports(usize),
}

/// The rounds of one lookup (§6.5): `next` gives the round to send, `answer` takes its end.
#[derive(Debug)]
pub struct Lookup {
    version: Version,
    stage: Stage,
    /// The round to send; `None` once the lookup is done.
    round: Option<Round>,
    /// True once `round` was given by `next` and until its answer.
    waiting: bool,
    done: Option<Result<Files, LookupResult>>,
    answered: usize,
    files: BTreeMap<String, Vec<u8>>,
    /// The file names asked by `file_by_filename`.
    asked: BTreeSet<String>,
}

impl Default for Lookup {
    fn default() -> Lookup {
        Lookup::new()
    }
}

impl Lookup {
    pub fn new() -> Lookup {
        let mut lookup = Lookup {
            version: Version::V1,
            stage: Stage::List,
            round: None,
            waiting: false,
            done: None,
            answered: 0,
            files: BTreeMap::new(),
            asked: BTreeSet::new(),
        };
        lookup.plan(&[Request::ListServices]);
        lookup
    }

    /// The round to send, or the result. After `Done`, always the same `Done`.
    // Not an iterator: it never ends, `Done` repeats.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Action {
        if let Some(done) = &self.done {
            return Action::Done(done.clone());
        }
        match &self.round {
            Some(round) => {
                self.waiting = true;
                Action::Send(round.clone())
            }
            None => Action::Done(Err(LookupResult::Invalid)),
        }
    }

    /// `MAX_RESPONSE_BYTES` minus the bytes answered: the caller reads at most one more.
    pub fn remaining(&self) -> usize {
        MAX_RESPONSE_BYTES.saturating_sub(self.answered)
    }

    /// The end of the round sent last; ignored when no round waits.
    pub fn answer(&mut self, answer: Answer<'_>) {
        if self.done.is_some() || !self.waiting {
            return;
        }
        self.waiting = false;
        if let Err(result) = self.read(answer) {
            self.finish(Err(result));
        }
    }

    fn finish(&mut self, result: Result<(), LookupResult>) {
        self.round = None;
        self.done = Some(result.map(|()| Files {
            version: self.version,
            files: std::mem::take(&mut self.files),
        }));
    }

    /// Sets the next round, or ends the lookup with the files when it has no request.
    fn plan(&mut self, requests: &[Request<'_>]) {
        if requests.is_empty() {
            return self.finish(Ok(()));
        }
        let mut body = Vec::new();
        for request in requests {
            let Some(frame) = request
                .encode()
                .ok()
                .and_then(|payload| encode_frame(false, &payload).ok())
            else {
                return self.finish(Err(LookupResult::TooLarge));
            };
            if body.len().saturating_add(frame.len()) > MAX_ROUND_BYTES {
                return self.finish(Err(LookupResult::TooLarge));
            }
            body.extend(frame);
        }
        self.round = Some(Round {
            version: self.version,
            body,
        });
    }

    fn read(&mut self, answer: Answer<'_>) -> Result<(), LookupResult> {
        self.answered = self.answered.saturating_add(answer.body.len());
        if self.answered > MAX_RESPONSE_BYTES {
            return Err(LookupResult::TooLarge);
        }
        if answer.http_status == 404 || answer.grpc_status == Some("12") {
            if self.stage == Stage::List && self.version == Version::V1 {
                self.version = Version::V1Alpha;
                self.plan(&[Request::ListServices]);
                return Ok(());
            }
            return Err(LookupResult::Unavailable);
        }
        if answer.http_status != 200 || answer.grpc_status != Some("0") {
            return Err(LookupResult::Unavailable);
        }
        validate_frames(answer.body)?;
        let mut services = BTreeSet::new();
        visit_frames(answer.body, |payload| {
            let response = match Response::decode(payload) {
                Ok(response) => response,
                Err(ReflectionError::TooLarge) => return Err(LookupResult::TooLarge),
                Err(ReflectionError::Malformed) => return Err(LookupResult::Invalid),
            };
            match response {
                Response::Services(names) if self.stage == Stage::List => {
                    for name in names {
                        if REFLECTION_SERVICES.contains(&name.as_str()) {
                            continue;
                        }
                        if services.len() < MAX_SERVICES {
                            services.insert(name);
                        } else if let Some(last) = services.last()
                            && name < *last
                            && !services.contains(&name)
                        {
                            services.pop_last();
                            services.insert(name);
                        }
                    }
                }
                Response::Files(more) => self.keep(more)?,
                _ => {}
            }
            Ok(())
        })?;
        match self.stage {
            Stage::List => {
                let requests: Vec<Request<'_>> = services
                    .iter()
                    .map(|name| Request::FileContainingSymbol(name))
                    .collect();
                self.stage = Stage::Symbols;
                self.plan(&requests);
            }
            Stage::Symbols => self.imports(1),
            Stage::Imports(n) if n < MAX_DEPENDENCY_ROUNDS => self.imports(n + 1),
            Stage::Imports(_) => self.finish(Ok(())),
        }
        Ok(())
    }

    /// Holds the files not held yet; a name already held keeps its first copy. Every head is
    /// read before one file is held.
    fn keep(&mut self, files: Vec<Vec<u8>>) -> Result<(), LookupResult> {
        for file in &files {
            file_head_name(file).map_err(|_| LookupResult::Invalid)?;
        }
        for file in files {
            let name = file_head_name(&file).map_err(|_| LookupResult::Invalid)?;
            if self.files.contains_key(name) {
                continue;
            }
            if self.files.len() == MAX_FILES {
                return Err(LookupResult::TooLarge);
            }
            self.files.insert(name.to_string(), file);
        }
        Ok(())
    }

    /// Plans dependency round `n`: the imports of the held files that are neither held nor
    /// asked, in byte order, bounded by `MAX_FILES` and `MAX_NAME_LEN`.
    fn imports(&mut self, n: usize) {
        let cap = MAX_FILES.saturating_sub(self.asked.len());
        self.stage = Stage::Imports(n);
        if cap == 0 {
            return self.plan(&[]);
        }
        let mut missing = BTreeSet::new();
        for file in self.files.values() {
            visit_file_deps(file, |dep| {
                if dep.len() > MAX_NAME_LEN
                    || self.files.contains_key(dep)
                    || self.asked.contains(dep)
                {
                    return;
                }
                if missing.len() < cap {
                    missing.insert(dep.to_string());
                } else if let Some(last) = missing.last()
                    && dep < last.as_str()
                    && !missing.contains(dep)
                {
                    missing.pop_last();
                    missing.insert(dep.to_string());
                }
            });
        }
        self.asked.extend(missing.iter().cloned());
        let requests: Vec<Request<'_>> = missing
            .iter()
            .map(|name| Request::FileByFilename(name))
            .collect();
        self.plan(&requests);
    }
}

/// Validates all frame headers and bounds without copying payloads.
fn validate_frames(mut body: &[u8]) -> Result<(), LookupResult> {
    let mut count = 0usize;
    while !body.is_empty() {
        if body.len() < HEADER {
            return Err(LookupResult::Invalid);
        }
        let flag = body[0];
        let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        if flag != 0 {
            return Err(LookupResult::Invalid);
        }
        if len > MAX_RESPONSE_BYTES {
            return Err(LookupResult::TooLarge);
        }
        count += 1;
        if count > MAX_ANSWER_FRAMES {
            return Err(LookupResult::TooLarge);
        }
        let rest = &body[HEADER..];
        if rest.len() < len {
            return Err(LookupResult::Invalid);
        }
        body = &rest[len..];
    }
    Ok(())
}

/// Calls `f` on each frame payload in `body` (must have passed `validate_frames`).
fn visit_frames<'a>(
    mut body: &'a [u8],
    mut f: impl FnMut(&'a [u8]) -> Result<(), LookupResult>,
) -> Result<(), LookupResult> {
    while body.len() >= HEADER {
        let (header, rest) = body.split_at(HEADER);
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let (payload, tail) = rest.split_at(len);
        f(payload)?;
        body = tail;
    }
    Ok(())
}
