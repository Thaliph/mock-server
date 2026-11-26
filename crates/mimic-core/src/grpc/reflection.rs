//! gRPC server reflection (spec §6.5, GRP-49, GRP-50): the requests and responses of
//! `ServerReflectionInfo`, and the rounds and the budget of one lookup, without I/O.

use std::collections::BTreeMap;
use std::fmt;

use super::wire::WireError;

pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_FILES: usize = 256;
pub const MAX_SERVICES: usize = 64;
pub const MAX_DEPENDENCY_ROUNDS: usize = 6;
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
    pub fn path(self) -> &'static str {
        ""
    }

    pub fn label(self) -> &'static str {
        ""
    }
}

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
        ""
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    ListServices,
    FileContainingSymbol(&'a str),
    FileByFilename(&'a str),
}

impl Request<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Services(Vec<String>),
    Files(Vec<Vec<u8>>),
    Error,
    Other,
}

impl Response {
    pub fn decode(_payload: &[u8]) -> Result<Response, ReflectionError> {
        Err(ReflectionError::Malformed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectionError {
    TooLarge,
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    pub version: Version,
    pub body: Vec<u8>,
}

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

#[derive(Debug, Default)]
pub struct Lookup {}

impl Lookup {
    pub fn new() -> Lookup {
        Lookup {}
    }

    pub fn next(&mut self) -> Action {
        Action::Done(Err(LookupResult::Unavailable))
    }

    pub fn remaining(&self) -> usize {
        0
    }

    pub fn answer(&mut self, _answer: Answer<'_>) {}
}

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

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.files.iter().map(|(n, b)| (n.as_str(), b.as_slice()))
    }
}

impl fmt::Debug for Files {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Files").finish_non_exhaustive()
    }
}
