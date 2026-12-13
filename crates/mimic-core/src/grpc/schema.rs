//! The schema of a port, from the files of a reflection lookup (spec §6.5, GRP-51 to GRP-53):
//! a bounded reader of `FileDescriptorProto` on the wire primitives of §6.2, and the field
//! names of a decoded message. Pure. The kept `Schema` holds the method keys and the field
//! names only: no package, no message name and no descriptor byte.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::redact::{Direction, FieldNames, is_identifier};
use super::reflection::{LookupResult, MAX_FILES};
use super::wire::{MAX_DEPTH, MAX_FIELD_NUMBER, MAX_FIELDS, Message, Raw, Reader, Value};

/// Message declarations, nested ones included.
pub const MAX_MESSAGE_TYPES: usize = 2048;
pub const MAX_FIELD_DECLS: usize = 8192;
pub const MAX_METHODS: usize = 1024;
/// Levels of nested message declarations; a top-level message is level 1.
pub const MAX_NESTING: usize = 32;
/// Bytes of a package, file, service, method, message or kept field name.
pub const MAX_NAME_LEN: usize = 128;

/// The `type` of a field whose type is a message (`TYPE_MESSAGE`).
const TYPE_MESSAGE: u64 = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaError {
    TooLarge,
    Invalid,
}

impl SchemaError {
    /// The `result` of the lookup whose files gave this error.
    pub fn result(self) -> LookupResult {
        match self {
            SchemaError::TooLarge => LookupResult::TooLarge,
            SchemaError::Invalid => LookupResult::Invalid,
        }
    }
}

/// The methods and the message types of a port. Its `Debug` shows counts only (§6.5 custody).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Schema {
    /// `pkg.Service/Method`; `Service/Method` without a package.
    methods: BTreeMap<String, Method>,
    /// Index = message id.
    types: Vec<MessageType>,
    services: usize,
    /// Field declarations read.
    fields: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Method {
    input: Option<u32>,
    output: Option<u32>,
}

#[derive(Clone, PartialEq, Eq)]
struct MessageType {
    /// Sorted by field number; first declaration kept on duplicates.
    fields: Vec<FieldDecl>,
}

#[derive(Clone, PartialEq, Eq)]
struct FieldDecl {
    number: u32,
    name: Option<Box<str>>,
    message: Option<u32>,
}

impl fmt::Debug for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Schema")
            .field("services", &self.services)
            .field("messages", &self.types.len())
            .field("fields", &self.fields)
            .finish()
    }
}

/// A field declaration as read, its strings borrowed from the input.
struct RawField<'a> {
    /// 0 when the number is absent or out of range: the declaration is not kept.
    number: u32,
    name: &'a str,
    type_: Option<u64>,
    type_name: Option<&'a str>,
}

struct RawMethod<'a> {
    key: String,
    input: &'a str,
    output: &'a str,
}

/// What the build holds until every file is read.
#[derive(Default)]
struct Build<'a> {
    files: BTreeSet<&'a str>,
    /// (parent node, segment) -> node; node 0 is the root.
    index: BTreeMap<(u32, &'a str), u32>,
    /// The message of each node, if any; index = node.
    nodes: Vec<Option<u32>>,
    /// The fields of each message; index = message id.
    messages: Vec<Vec<RawField<'a>>>,
    methods: Vec<RawMethod<'a>>,
    services: usize,
    fields: usize,
}

fn text(raw: Raw<'_>) -> Result<&str, SchemaError> {
    match raw {
        Raw::Len(bytes) => std::str::from_utf8(bytes).map_err(|_| SchemaError::Invalid),
        _ => Err(SchemaError::Invalid),
    }
}

/// A bounded name: at most `MAX_NAME_LEN` bytes.
fn name(raw: Raw<'_>) -> Result<&str, SchemaError> {
    let name = text(raw)?;
    if name.len() > MAX_NAME_LEN {
        return Err(SchemaError::TooLarge);
    }
    Ok(name)
}

fn bytes(raw: Raw<'_>) -> Result<&[u8], SchemaError> {
    match raw {
        Raw::Len(bytes) => Ok(bytes),
        _ => Err(SchemaError::Invalid),
    }
}

fn varint(raw: Raw<'_>) -> Result<u64, SchemaError> {
    match raw {
        Raw::Varint(v) => Ok(v),
        _ => Err(SchemaError::Invalid),
    }
}

/// Calls `f` on each field of `bytes`; a wire error is an invalid file.
fn each<'a>(
    bytes: &'a [u8],
    mut f: impl FnMut(u32, Raw<'a>) -> Result<(), SchemaError>,
) -> Result<(), SchemaError> {
    let mut reader = Reader::new(bytes);
    while let Some((number, raw)) = reader.next().map_err(|_| SchemaError::Invalid)? {
        f(number, raw)?;
    }
    Ok(())
}

impl<'a> Build<'a> {
    fn file(&mut self, file: &'a [u8]) -> Result<(), SchemaError> {
        // Pass 1: the file name and the package (protobuf permits any field order).
        let mut file_name = "";
        let mut package = "";
        each(file, |number, raw| {
            match number {
                1 => file_name = name(raw)?,
                2 => package = name(raw)?,
                _ => {}
            }
            Ok(())
        })?;
        if !self.files.insert(file_name) {
            return Ok(());
        }
        if self.files.len() > MAX_FILES {
            return Err(SchemaError::TooLarge);
        }
        let mut node = 0;
        if !package.is_empty() {
            for segment in package.split('.') {
                node = self.child(node, segment);
            }
        }
        // Pass 2: the messages and the services.
        each(file, |number, raw| match number {
            4 => self.message(bytes(raw)?, Some(node), 1),
            6 => self.service(bytes(raw)?, package),
            _ => Ok(()),
        })
    }

    /// The node `(parent, segment)`, made when absent.
    fn child(&mut self, parent: u32, segment: &'a str) -> u32 {
        let next = u32::try_from(self.nodes.len()).unwrap_or(u32::MAX);
        let node = *self.index.entry((parent, segment)).or_insert(next);
        if node == next {
            self.nodes.push(None);
        }
        node
    }

    /// A `DescriptorProto` at nesting `level`, under the node `parent` (`None` below a message
    /// whose name is not an identifier: no reference reaches it).
    fn message(
        &mut self,
        declared: &'a [u8],
        parent: Option<u32>,
        level: usize,
    ) -> Result<(), SchemaError> {
        // The bounds come before the descent.
        if level > MAX_NESTING || self.messages.len() == MAX_MESSAGE_TYPES {
            return Err(SchemaError::TooLarge);
        }
        let mut message_name = "";
        each(declared, |number, raw| {
            if number == 1 {
                message_name = name(raw)?;
            }
            Ok(())
        })?;
        let id = u32::try_from(self.messages.len()).unwrap_or(u32::MAX);
        self.messages.push(Vec::new());
        let node = match parent {
            Some(parent) if is_identifier(message_name) => {
                let node = self.child(parent, message_name);
                let slot = &mut self.nodes[node as usize];
                if slot.is_some() {
                    return Err(SchemaError::Invalid);
                }
                *slot = Some(id);
                Some(node)
            }
            _ => None,
        };
        each(declared, |number, raw| match number {
            2 => self.field(bytes(raw)?, id),
            3 => self.message(bytes(raw)?, node, level + 1),
            _ => Ok(()),
        })
    }

    fn field(&mut self, declared: &'a [u8], message: u32) -> Result<(), SchemaError> {
        self.fields += 1;
        if self.fields > MAX_FIELD_DECLS {
            return Err(SchemaError::TooLarge);
        }
        let mut field = RawField {
            number: 0,
            name: "",
            type_: None,
            type_name: None,
        };
        each(declared, |number, raw| {
            match number {
                1 => field.name = text(raw)?,
                3 => {
                    field.number = u32::try_from(varint(raw)?)
                        .ok()
                        .filter(|n| (1..=MAX_FIELD_NUMBER).contains(n))
                        .unwrap_or(0);
                }
                5 => field.type_ = Some(varint(raw)?),
                6 => field.type_name = Some(text(raw)?),
                _ => {}
            }
            Ok(())
        })?;
        if field.number != 0 {
            self.messages[message as usize].push(field);
        }
        Ok(())
    }

    fn service(&mut self, declared: &'a [u8], package: &str) -> Result<(), SchemaError> {
        self.services += 1;
        let mut service_name = "";
        each(declared, |number, raw| {
            if number == 1 {
                service_name = name(raw)?;
            }
            Ok(())
        })?;
        each(declared, |number, raw| {
            if number != 2 {
                return Ok(());
            }
            if self.methods.len() == MAX_METHODS {
                return Err(SchemaError::TooLarge);
            }
            let mut method_name = "";
            let mut input = "";
            let mut output = "";
            each(bytes(raw)?, |number, raw| {
                match number {
                    1 => method_name = name(raw)?,
                    2 => input = text(raw)?,
                    3 => output = text(raw)?,
                    _ => {}
                }
                Ok(())
            })?;
            let key = if package.is_empty() {
                format!("{service_name}/{method_name}")
            } else {
                format!("{package}.{service_name}/{method_name}")
            };
            self.methods.push(RawMethod { key, input, output });
            Ok(())
        })
    }

    /// The message of a fully qualified reference (`.pkg.Msg`), if the schema holds it.
    fn resolve(&self, reference: &str) -> Option<u32> {
        let path = reference.strip_prefix('.')?;
        let mut node = 0;
        for segment in path.split('.') {
            node = *self.index.get(&(node, segment))?;
        }
        self.nodes[node as usize]
    }

    /// The kept declaration: a name that is an identifier of at most `MAX_NAME_LEN` bytes, a
    /// message type when the `type` is a message (or absent) and the reference resolves.
    fn decl(&self, field: &RawField<'_>) -> FieldDecl {
        let name = (field.name.len() <= MAX_NAME_LEN && is_identifier(field.name))
            .then(|| field.name.into());
        let message = match field.type_ {
            None | Some(TYPE_MESSAGE) => field.type_name.and_then(|r| self.resolve(r)),
            Some(_) => None,
        };
        FieldDecl {
            number: field.number,
            name,
            message,
        }
    }

    fn finish(mut self) -> Schema {
        let types = self
            .messages
            .iter()
            .map(|fields| {
                let mut decls: Vec<FieldDecl> =
                    fields.iter().map(|field| self.decl(field)).collect();
                decls.sort_by_key(|d| d.number);
                decls.dedup_by_key(|d| d.number);
                MessageType { fields: decls }
            })
            .collect();
        let mut methods = BTreeMap::new();
        for method in std::mem::take(&mut self.methods) {
            let resolved = Method {
                input: self.resolve(method.input),
                output: self.resolve(method.output),
            };
            // A duplicate key: the first read is used.
            methods.entry(method.key).or_insert(resolved);
        }
        Schema {
            methods,
            types,
            services: self.services,
            fields: self.fields,
        }
    }
}

/// What a walk of `names` carries.
struct Walk<'s> {
    schema: &'s Schema,
    names: FieldNames,
    path: Vec<u32>,
    budget: usize,
}

impl Walk<'_> {
    /// The fields of `message`, of the type `id`, at `depth` (the top level is 1).
    fn message(&mut self, message: &Message, id: u32, depth: usize) {
        let Some(declared) = self.schema.types.get(id as usize) else {
            return;
        };
        for field in &message.fields {
            if self.budget == 0 {
                return;
            }
            self.budget -= 1;
            let Ok(idx) = declared
                .fields
                .binary_search_by_key(&field.number, |d| d.number)
            else {
                continue;
            };
            let decl = &declared.fields[idx];
            self.path.push(field.number);
            // Always record the declared field name regardless of decoded value type so name-based
            // redaction still fires when wire::classify falls back to Str/Bytes (§6.3, GRP-53).
            self.entry(decl);
            if let (Some(inner_id), Value::Message(inner)) = (decl.message, &field.value)
                && depth < MAX_DEPTH
            {
                self.message(inner, inner_id, depth + 1);
            }
            self.path.pop();
        }
    }

    /// The name of the field at `path`: one entry for all the values of a repeated field.
    fn entry(&mut self, decl: &FieldDecl) {
        if let Some(name) = &decl.name {
            self.names
                .entry(self.path.clone())
                .or_insert_with(|| name.to_string());
        }
    }
}

impl Schema {
    /// Reads the files of a lookup within the bounds of §6.5. A file name read before is
    /// skipped.
    pub fn read<'a>(files: impl IntoIterator<Item = &'a [u8]>) -> Result<Schema, SchemaError> {
        let mut build = Build {
            nodes: vec![None],
            ..Build::default()
        };
        for file in files {
            build.file(file)?;
        }
        Ok(build.finish())
    }

    pub fn services(&self) -> usize {
        self.services
    }

    pub fn messages(&self) -> usize {
        self.types.len()
    }

    pub fn fields(&self) -> usize {
        self.fields
    }

    /// The names of the fields that `message` holds. `method` is the gRPC path
    /// `/<package.Service>/<Method>`; the leading `/` is optional.
    pub fn names(&self, method: &str, direction: Direction, message: &Message) -> FieldNames {
        let key = method.strip_prefix('/').unwrap_or(method);
        let side = self.methods.get(key).and_then(|m| match direction {
            Direction::Request => m.input,
            Direction::Response => m.output,
        });
        let mut walk = Walk {
            schema: self,
            names: FieldNames::new(),
            path: Vec::new(),
            budget: MAX_FIELDS,
        };
        if let Some(id) = side {
            walk.message(message, id, 1);
        }
        walk.names
    }
}
