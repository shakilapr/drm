//! Build-time ROS 2 message translator
//! ([ros2-integration-plan.md](../../../docs/spec/ros2-integration-plan.md) Phase 5).
//!
//! Parses `.msg` definitions, translates a requested message into a DRM `.drm`
//! schema (named records for nested messages, bounded sequences, explicit
//! limits), and generates straight-line Rust mapping code that converts a ROS 2
//! CDR payload into a canonical DRM sample. A DRM application then reads the
//! generated typed struct without interpreting CDR; malformed or out-of-bound
//! input returns an explicit `CdrError`, never a panic.
//!
//! No runtime reflection is involved: the mapping code is emitted at build time
//! and compiled with the DRM generated codec.
//! REQ: REQ-TOOL-087.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::path::Path;

use crate::canon::{
    self, Region, StructLayout, layout_struct_with, record_layout, string_slot_stride,
    variable_parts_with,
};
use crate::parser::{self, Field, Prim, RecordDef, TopicFile, Type};

/// Translator failure. Every case names the offending message/field.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ros2Error {
    /// Filesystem failure while scanning a message tree.
    Io(String),
    /// `.msg` source line is malformed.
    Parse {
        /// Message key (`pkg/Name`).
        message: String,
        /// 1-based line number.
        line: usize,
        /// Human-readable reason.
        reason: String,
    },
    /// A referenced message was not found in the scanned tree.
    UnknownMessage(String),
    /// A field type is not supported (multi-dimensional array, bad identifier).
    Unsupported(String),
    /// A bounded-sequence or string bound is zero or overflows.
    InvalidBound(String),
    /// Nested message graph is recursive; DRM records are acyclic.
    Recursive(String),
    /// Generated `.drm` schema failed parser validation.
    InvalidSchema(String),
}

impl fmt::Display for Ros2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "ros2: io: {e}"),
            Self::Parse {
                message,
                line,
                reason,
            } => write!(f, "ros2: {message}:{line}: {reason}"),
            Self::UnknownMessage(m) => write!(f, "ros2: unknown message `{m}`"),
            Self::Unsupported(m) => write!(f, "ros2: unsupported: {m}"),
            Self::InvalidBound(m) => write!(f, "ros2: invalid bound: {m}"),
            Self::Recursive(m) => write!(f, "ros2: recursive message type: {m}"),
            Self::InvalidSchema(m) => write!(f, "ros2: generated schema invalid: {m}"),
        }
    }
}

impl std::error::Error for Ros2Error {}

/// ROS primitive types (the 13 wire primitives; `byte`/`char` alias `uint8`).
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosPrim {
    /// `bool`.
    Bool,
    /// `int8`.
    I8,
    /// `uint8` / `byte` / `char`.
    U8,
    /// `int16`.
    I16,
    /// `uint16`.
    U16,
    /// `int32`.
    I32,
    /// `uint32`.
    U32,
    /// `int64`.
    I64,
    /// `uint64`.
    U64,
    /// `float32`.
    F32,
    /// `float64`.
    F64,
}

impl RosPrim {
    /// DRM canonical primitive.
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub const fn drm(self) -> Prim {
        match self {
            Self::Bool => Prim::Bool,
            Self::I8 => Prim::I8,
            Self::U8 => Prim::U8,
            Self::I16 => Prim::I16,
            Self::U16 => Prim::U16,
            Self::I32 => Prim::I32,
            Self::U32 => Prim::U32,
            Self::I64 => Prim::I64,
            Self::U64 => Prim::U64,
            Self::F32 => Prim::F32,
            Self::F64 => Prim::F64,
        }
    }
}

/// ROS array length: fixed `T[N]`, bounded `T[<=N]`, or unbounded `T[]`.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosArrayLen {
    /// `T[N]`.
    Fixed(u32),
    /// `T[<=N]`.
    Bounded(u32),
    /// `T[]` (no bound in ROS).
    Unbounded,
}

/// ROS field type.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosType {
    /// Primitive scalar.
    Prim(RosPrim),
    /// `string` / `wstring`, optionally bounded (`string<=N` / `wstring<=N`).
    Str {
        /// Declared bound, if any.
        bound: Option<u32>,
        /// `wstring` (CDR UTF-16) rather than UTF-8 `string`.
        wide: bool,
    },
    /// Array of an element type.
    Array {
        /// Element type.
        elem: Box<RosType>,
        /// Length form.
        len: RosArrayLen,
    },
    /// Nested message, canonical `pkg/Name`.
    Message(String),
}

/// One ROS message field (constants are not wire fields and are dropped).
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosField {
    /// Field name.
    pub name: String,
    /// Field type.
    pub ty: RosType,
}

/// Parsed ROS message definition.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosMessage {
    /// Package name.
    pub package: String,
    /// Message name.
    pub name: String,
    /// Wire fields, declaration order.
    pub fields: Vec<RosField>,
}

impl RosMessage {
    /// Canonical key `pkg/Name`.
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}/{}", self.package, self.name)
    }
}

/// Bounds policy for unbounded ROS constructs. Every sequence and string needs
/// a concrete DRM bound; the policy supplies defaults (overridable per run).
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundsPolicy {
    /// Default `string[N]` capacity.
    pub string_bound: u32,
    /// Default per-element capacity for string arrays.
    pub string_array_elem: u32,
    /// Default count bound for unbounded string arrays.
    pub string_array_count: u32,
    /// Default count bound for unbounded primitive arrays.
    pub array_bound: u32,
    /// Default count bound for unbounded message arrays.
    pub record_array_bound: u32,
    /// Default capacity for unbounded `uint8[]`/`byte[]` blobs.
    pub bytes_bound: u32,
}

impl Default for BoundsPolicy {
    fn default() -> Self {
        Self {
            string_bound: 64,
            string_array_elem: 64,
            string_array_count: 64,
            array_bound: 64,
            record_array_bound: 16,
            bytes_bound: 65_536,
        }
    }
}

/// A tree of `.msg` definitions scanned from disk.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Default, Clone)]
pub struct Ros2Store {
    raw: BTreeMap<String, String>,
}

impl Ros2Store {
    /// Scans a directory tree for `*/msg/*.msg` files. Any directory named `msg`
    /// contributes its `.msg` files under its parent directory's package name.
    /// Unparseable files stay in the store as raw text; they only fail if a
    /// translation actually needs them.
    /// REQ: REQ-TOOL-087.
    ///
    /// # Errors
    /// [`Ros2Error::Io`] when the root cannot be read.
    pub fn load_dir(root: &Path) -> Result<Self, Ros2Error> {
        let mut store = Self::default();
        walk(root, &mut store)?;
        Ok(store)
    }

    /// Adds one message from source text (tests and embedded definitions).
    /// Source is parsed lazily on first use, so one unsupported message in a
    /// package tree never blocks translating another.
    /// REQ: REQ-TOOL-087.
    pub fn insert_text(&mut self, package: &str, name: &str, text: &str) {
        self.raw
            .insert(format!("{package}/{name}"), text.to_string());
    }

    /// Adds one service definition from `.srv` source text (`req\n---\nresp`).
    /// REQ: REQ-TOOL-087.
    pub fn insert_service(&mut self, package: &str, name: &str, text: &str) {
        self.raw
            .insert(format!("{package}/srv/{name}"), text.to_string());
    }

    /// Adds one action definition from `.action` source text
    /// (`goal\n---\nresult\n---\nfeedback`).
    /// REQ: REQ-TOOL-087.
    pub fn insert_action(&mut self, package: &str, name: &str, text: &str) {
        self.raw
            .insert(format!("{package}/action/{name}"), text.to_string());
    }

    /// Parses a message key (`pkg/Name` or `pkg/msg/Name`) on demand.
    /// REQ: REQ-TOOL-087.
    ///
    /// # Errors
    /// [`Ros2Error::UnknownMessage`] when absent, or a parse error.
    pub fn message(&self, key: &str) -> Result<RosMessage, Ros2Error> {
        let (package, name) = split_key(key);
        let canonical = format!("{package}/{name}");
        let Some(text) = self.raw.get(&canonical) else {
            return Err(Ros2Error::UnknownMessage(canonical));
        };
        parse_msg(&package, &name, text)
    }

    /// All message keys in the store, sorted (`pkg/Name`).
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        self.raw
            .keys()
            .filter(|k| k.split('/').count() == 2)
            .cloned()
            .collect()
    }

    /// All service keys in the store, sorted (`pkg/srv/Name`).
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub fn service_keys(&self) -> Vec<String> {
        self.raw
            .keys()
            .filter(|k| k.split('/').count() == 3 && k.split('/').nth(1) == Some("srv"))
            .cloned()
            .collect()
    }

    /// All action keys in the store, sorted (`pkg/action/Name`).
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub fn action_keys(&self) -> Vec<String> {
        self.raw
            .keys()
            .filter(|k| k.split('/').count() == 3 && k.split('/').nth(1) == Some("action"))
            .cloned()
            .collect()
    }

    /// All interface keys (messages, services, actions), sorted.
    /// REQ: REQ-TOOL-087.
    #[must_use]
    pub fn interface_keys(&self) -> Vec<String> {
        self.raw.keys().cloned().collect()
    }
}

fn walk(dir: &Path, store: &mut Ros2Store) -> Result<(), Ros2Error> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| Ros2Error::Io(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| Ros2Error::Io(e.to_string()))?;
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(dir_name, "msg" | "srv" | "action") {
            let package = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            let files = std::fs::read_dir(&path)
                .map_err(|e| Ros2Error::Io(format!("{}: {e}", path.display())))?;
            for file in files {
                let file = file.map_err(|e| Ros2Error::Io(e.to_string()))?;
                let fpath = file.path();
                if fpath.extension().and_then(|e| e.to_str()) != Some(dir_name) {
                    continue;
                }
                let Some(stem) = fpath.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let text = std::fs::read_to_string(&fpath)
                    .map_err(|e| Ros2Error::Io(format!("{}: {e}", fpath.display())))?;
                let key = if dir_name == "msg" {
                    format!("{package}/{stem}")
                } else {
                    format!("{package}/{dir_name}/{stem}")
                };
                store.raw.entry(key).or_insert(text);
            }
        } else {
            walk(&path, store)?;
        }
    }
    Ok(())
}

fn split_key(key: &str) -> (String, String) {
    let parts: Vec<&str> = key.split('/').collect();
    if let [pkg, "msg", msg] = parts.as_slice() {
        return ((*pkg).to_string(), strip_msg_ext(msg));
    }
    if let [pkg, msg] = parts.as_slice() {
        return ((*pkg).to_string(), strip_msg_ext(msg));
    }
    (String::new(), key.to_string())
}

fn strip_msg_ext(s: &str) -> String {
    s.strip_suffix(".msg").unwrap_or(s).to_string()
}

/// Parses `.msg` source text.
/// REQ: REQ-TOOL-087.
///
/// # Errors
/// [`Ros2Error::Parse`] on a malformed line, [`Ros2Error::Unsupported`] on a
/// construct DRM cannot represent (e.g. multi-dimensional arrays).
pub fn parse_msg(package: &str, name: &str, text: &str) -> Result<RosMessage, Ros2Error> {
    let mut fields = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        // Constants (`TYPE NAME=VALUE`) are not part of the wire payload; the
        // `=` is outside the type token (`string<=16` keeps its bound).
        let mut parts = line.split_whitespace();
        let Some(type_tok) = parts.next() else {
            continue;
        };
        let rest: Vec<&str> = parts.collect();
        // Constants (`TYPE NAME=VALUE` / `TYPE NAME = VALUE`) are not wire
        // fields; a field default value may legitimately contain `=` inside a
        // quoted string, so only the name token / an immediate `=` marks a
        // constant.
        let is_constant = rest.first().is_some_and(|n| n.contains('='))
            || rest.get(1).is_some_and(|t| t.starts_with('='));
        if is_constant {
            continue;
        }
        let Some(field_name) = rest.first().copied() else {
            return Err(Ros2Error::Parse {
                message: format!("{package}/{name}"),
                line: line_no,
                reason: format!("missing field name in `{line}`"),
            });
        };
        let ty = parse_type(type_tok, package).map_err(|e| match e {
            Ros2Error::Parse { reason, .. } => Ros2Error::Parse {
                message: format!("{package}/{name}"),
                line: line_no,
                reason,
            },
            other => other,
        })?;
        fields.push(RosField {
            name: field_name.to_string(),
            ty,
        });
    }
    Ok(RosMessage {
        package: package.to_string(),
        name: name.to_string(),
        fields,
    })
}

/// Strips a `#` comment that is outside single/double quotes (default string
/// values may contain `#`). REQ: REQ-TOOL-087.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (i, ch) in line.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '#' {
            return &line[..i];
        }
    }
    line
}

fn parse_type(tok: &str, current_package: &str) -> Result<RosType, Ros2Error> {
    let (base, len) = parse_array_suffix(tok)?;
    let (base, str_bound) = parse_string_bound(&base)?;
    let elem = match base.as_str() {
        "bool" => RosType::Prim(RosPrim::Bool),
        "int8" => RosType::Prim(RosPrim::I8),
        "uint8" | "byte" | "char" => RosType::Prim(RosPrim::U8),
        "int16" => RosType::Prim(RosPrim::I16),
        "uint16" => RosType::Prim(RosPrim::U16),
        "int32" => RosType::Prim(RosPrim::I32),
        "uint32" => RosType::Prim(RosPrim::U32),
        "int64" => RosType::Prim(RosPrim::I64),
        "uint64" => RosType::Prim(RosPrim::U64),
        "float32" => RosType::Prim(RosPrim::F32),
        "float64" => RosType::Prim(RosPrim::F64),
        "string" => RosType::Str {
            bound: str_bound,
            wide: false,
        },
        "wstring" => RosType::Str {
            bound: str_bound,
            wide: true,
        },
        "time" => RosType::Message("builtin_interfaces/Time".to_string()),
        "duration" => RosType::Message("builtin_interfaces/Duration".to_string()),
        _ => RosType::Message(resolve_message(&base, current_package)),
    };
    Ok(match len {
        None => elem,
        Some(len) => RosType::Array {
            elem: Box::new(elem),
            len,
        },
    })
}

/// Splits one trailing `[...]` array suffix; multiple suffixes (multi-dimensional
/// arrays) are rejected explicitly. REQ: REQ-TOOL-087.
fn parse_array_suffix(tok: &str) -> Result<(String, Option<RosArrayLen>), Ros2Error> {
    let Some(open) = tok.find('[') else {
        return Ok((tok.to_string(), None));
    };
    let close = tok.rfind(']').ok_or_else(|| Ros2Error::Parse {
        message: String::new(),
        line: 0,
        reason: format!("malformed array type `{tok}`"),
    })?;
    if close + 1 != tok.len() || tok[open + 1..close].contains('[') {
        return Err(Ros2Error::Unsupported(format!(
            "multi-dimensional arrays are not supported: `{tok}`"
        )));
    }
    let base = tok[..open].to_string();
    let inner = tok[open + 1..close].trim();
    let len = if inner.is_empty() {
        RosArrayLen::Unbounded
    } else if let Some(n) = inner.strip_prefix("<=") {
        RosArrayLen::Bounded(parse_bound(n, tok)?)
    } else {
        RosArrayLen::Fixed(parse_bound(inner, tok)?)
    };
    Ok((base, Some(len)))
}

fn parse_string_bound(base: &str) -> Result<(String, Option<u32>), Ros2Error> {
    if let Some((name, bound)) = base.split_once("<=")
        && (name == "string" || name == "wstring")
    {
        let parsed = bound.trim().parse::<u32>().map_err(|_| Ros2Error::Parse {
            message: String::new(),
            line: 0,
            reason: format!("invalid string bound in `{base}`"),
        })?;
        return Ok((name.to_string(), Some(parsed)));
    }
    Ok((base.to_string(), None))
}

fn parse_bound(s: &str, tok: &str) -> Result<u32, Ros2Error> {
    s.trim().parse::<u32>().map_err(|_| Ros2Error::Parse {
        message: String::new(),
        line: 0,
        reason: format!("invalid array bound in `{tok}`"),
    })
}

fn resolve_message(base: &str, current_package: &str) -> String {
    match base {
        "Header" => "std_msgs/Header".to_string(),
        "Time" => "builtin_interfaces/Time".to_string(),
        "Duration" => "builtin_interfaces/Duration".to_string(),
        _ => {
            if base.contains('/') {
                let (pkg, name) = split_key(base);
                format!("{pkg}/{name}")
            } else {
                format!("{current_package}/{base}")
            }
        }
    }
}

/// One translated message: DRM schema + generated CDR→canonical mapping code.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone)]
pub struct Translation {
    /// DRM canonical topic path (`pkg/snake_name`).
    pub topic: String,
    /// Topic file stem (snake case message name).
    pub topic_stem: String,
    /// ROS package.
    pub package: String,
    /// ROS message name.
    pub message: String,
    /// Canonical `.drm` schema text.
    pub schema: String,
    /// Parsed topic file.
    pub topic_file: TopicFile,
    /// Canonical topic layout.
    pub layout: StructLayout,
    /// Rust CDR→canonical mapping module source.
    pub rust_mapping: String,
    /// Record identifier per nested message key.
    pub record_idents: BTreeMap<String, String>,
}

/// A translated ROS 2 service: request and response message schemas/mappings.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone)]
pub struct ServiceTranslation {
    /// ROS package.
    pub package: String,
    /// ROS service name.
    pub service: String,
    /// Request message translation.
    pub request: Translation,
    /// Response message translation.
    pub response: Translation,
}

/// A translated ROS 2 action: goal, result, and feedback translations.
/// REQ: REQ-TOOL-087.
#[derive(Debug, Clone)]
pub struct ActionTranslation {
    /// ROS package.
    pub package: String,
    /// ROS action name.
    pub action: String,
    /// Goal message translation.
    pub goal: Translation,
    /// Result message translation.
    pub result: Translation,
    /// Feedback message translation.
    pub feedback: Translation,
}

/// Translates one ROS message into a DRM schema and Rust mapping module.
/// REQ: REQ-TOOL-087.
///
/// # Errors
/// Unknown/recursive messages, unsupported constructs, invalid bounds, or a
/// generated schema that fails parser validation.
pub fn translate(
    store: &Ros2Store,
    target: &str,
    policy: &BoundsPolicy,
) -> Result<Translation, Ros2Error> {
    let (package, message) = split_key(target);
    let top_key = format!("{package}/{message}");
    let top = store.message(&top_key)?;
    let ros_type = format!("{package}/msg/{message}");
    translate_message(store, package, message, &top, policy, &ros_type)
}

fn translate_message(
    store: &Ros2Store,
    package: String,
    message: String,
    top: &RosMessage,
    policy: &BoundsPolicy,
    ros_type: &str,
) -> Result<Translation, Ros2Error> {
    let top_key = format!("{package}/{message}");
    let mut records: Vec<(String, RosMessage)> = Vec::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut visiting: Vec<String> = vec![top_key.clone()];
    collect_records(store, top, &mut records, &mut done, &mut visiting)?;

    // Deterministic record identifiers, unique per file.
    let mut record_idents: BTreeMap<String, String> = BTreeMap::new();
    let mut used: BTreeSet<String> = BTreeSet::new();
    for (key, _) in &records {
        let (pkg, name) = split_key(key);
        let mut ident = format!("{}{}", pascal(&pkg), pascal(&name));
        let mut n = 2;
        while !used.insert(ident.clone()) {
            ident = format!("{}{}{n}", pascal(&pkg), pascal(&name));
            n += 1;
        }
        record_idents.insert(key.clone(), ident);
    }

    // Schema text: records in dependency order, then the topic fields.
    let mut schema_text = String::new();
    for (key, msg) in &records {
        if msg.fields.is_empty() {
            if key == "std_msgs/Empty" {
                let ident = record_idents
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| pascal(&msg.name));
                // ROS uses a field-less message as a marker value (`std_msgs/Empty`).
                // DRM records cannot be empty, so the translator emits a one-byte
                // placeholder that consumes no CDR bytes.
                let _ = writeln!(schema_text, "record {ident} {{\nempty: u8\n}}\n");
                continue;
            }
            return Err(Ros2Error::Unsupported(format!(
                "nested message `{key}` has no fields and cannot be a DRM record"
            )));
        }
        let ident = record_idents
            .get(key)
            .cloned()
            .unwrap_or_else(|| pascal(&msg.name));
        let _ = writeln!(schema_text, "record {ident} {{");
        for field in &msg.fields {
            let ty = drm_type(
                &field.ty,
                policy,
                &record_idents,
                &format!("{key}.{}", field.name),
            )?;
            let _ = writeln!(schema_text, "{}: {ty}", field.name);
        }
        schema_text.push_str("}\n");
    }
    for field in &top.fields {
        let ty = drm_type(
            &field.ty,
            policy,
            &record_idents,
            &format!("{top_key}.{}", field.name),
        )?;
        let _ = writeln!(schema_text, "{}: {ty}", field.name);
    }
    // A field-less ROS message (`std_msgs/Empty`) still needs a legal DRM
    // topic: an attribute makes the file non-empty.
    if top.fields.is_empty() {
        schema_text.push_str("@history: latest\n");
    }

    let topic_file = parser::parse_bytes(schema_text.as_bytes()).map_err(|diags| {
        let rendered: Vec<String> = diags
            .iter()
            .map(|d| format!("{}:{}: {}", d.span.line, d.span.col, d.reason))
            .collect();
        Ros2Error::InvalidSchema(rendered.join("; "))
    })?;
    let layout = layout_struct_with(&topic_file.fields, &topic_file.records)
        .map_err(|e| Ros2Error::InvalidSchema(format!("layout: {e:?}")))?;
    let schema = parser::render_canonical(&topic_file);
    let topic_stem = snake(&message);
    let topic = format!("{package}/{topic_stem}");
    let rust_mapping = generate_rust_mapping(
        top,
        &records,
        &record_idents,
        &topic_file,
        &layout,
        store,
        &topic,
        ros_type,
    )?;

    Ok(Translation {
        topic,
        topic_stem,
        package,
        message,
        schema,
        topic_file,
        layout,
        rust_mapping,
        record_idents,
    })
}

/// Translates a ROS 2 `.srv` definition (`request\n---\nresponse`) into two
/// DRM topic translations (`pkg/<name>_request`, `pkg/<name>_response`).
/// REQ: REQ-TOOL-087.
///
/// # Errors
/// As [`translate`], plus malformed service sections.
pub fn translate_service(
    store: &Ros2Store,
    target: &str,
    policy: &BoundsPolicy,
) -> Result<ServiceTranslation, Ros2Error> {
    let (package, name) = split_interface_key(target, "srv");
    let key = format!("{package}/srv/{name}");
    let text = store
        .raw
        .get(&key)
        .ok_or_else(|| Ros2Error::UnknownMessage(key.clone()))?;
    let parts = split_sections(text, 2, &key)?;
    let request_name = format!("{name}_Request");
    let response_name = format!("{name}_Response");
    let request_msg = parse_msg(&package, &request_name, &parts[0])?;
    let response_msg = parse_msg(&package, &response_name, &parts[1])?;
    let request = translate_message(
        store,
        package.clone(),
        request_name.clone(),
        &request_msg,
        policy,
        &format!("{package}/srv/{request_name}"),
    )?;
    let response = translate_message(
        store,
        package.clone(),
        response_name.clone(),
        &response_msg,
        policy,
        &format!("{package}/srv/{response_name}"),
    )?;
    Ok(ServiceTranslation {
        package,
        service: name,
        request,
        response,
    })
}

/// Translates a ROS 2 `.action` definition (`goal\n---\nresult\n---\nfeedback`)
/// into three DRM topic translations (`pkg/<name>_goal`, `_result`, `_feedback`).
/// REQ: REQ-TOOL-087.
///
/// # Errors
/// As [`translate`], plus malformed action sections.
pub fn translate_action(
    store: &Ros2Store,
    target: &str,
    policy: &BoundsPolicy,
) -> Result<ActionTranslation, Ros2Error> {
    let (package, name) = split_interface_key(target, "action");
    let key = format!("{package}/action/{name}");
    let text = store
        .raw
        .get(&key)
        .ok_or_else(|| Ros2Error::UnknownMessage(key.clone()))?;
    let parts = split_sections(text, 3, &key)?;
    let goal_name = format!("{name}_Goal");
    let result_name = format!("{name}_Result");
    let feedback_name = format!("{name}_Feedback");
    let goal_msg = parse_msg(&package, &goal_name, &parts[0])?;
    let result_msg = parse_msg(&package, &result_name, &parts[1])?;
    let feedback_msg = parse_msg(&package, &feedback_name, &parts[2])?;
    let goal = translate_message(
        store,
        package.clone(),
        goal_name.clone(),
        &goal_msg,
        policy,
        &format!("{package}/action/{goal_name}"),
    )?;
    let result = translate_message(
        store,
        package.clone(),
        result_name.clone(),
        &result_msg,
        policy,
        &format!("{package}/action/{result_name}"),
    )?;
    let feedback = translate_message(
        store,
        package.clone(),
        feedback_name.clone(),
        &feedback_msg,
        policy,
        &format!("{package}/action/{feedback_name}"),
    )?;
    Ok(ActionTranslation {
        package,
        action: name,
        goal,
        result,
        feedback,
    })
}

fn split_interface_key(target: &str, kind: &str) -> (String, String) {
    let parts: Vec<&str> = target.split('/').collect();
    let strip = |s: &str| s.strip_suffix(&format!(".{kind}")).unwrap_or(s).to_string();
    match parts.as_slice() {
        [pkg, k, name] if *k == kind => ((*pkg).to_string(), strip(name)),
        [pkg, name] => ((*pkg).to_string(), strip(name)),
        _ => (String::new(), target.to_string()),
    }
}

fn split_sections(text: &str, expected: usize, key: &str) -> Result<Vec<String>, Ros2Error> {
    let mut parts = vec![String::new()];
    for line in text.lines() {
        if strip_comment(line).trim() == "---" {
            parts.push(String::new());
        } else if let Some(last) = parts.last_mut() {
            last.push_str(line);
            last.push('\n');
        }
    }
    if parts.len() != expected {
        return Err(Ros2Error::Parse {
            message: key.to_string(),
            line: 0,
            reason: format!(
                "expected {expected} sections separated by `---`, found {}",
                parts.len()
            ),
        });
    }
    Ok(parts)
}

fn collect_records(
    store: &Ros2Store,
    msg: &RosMessage,
    out: &mut Vec<(String, RosMessage)>,
    done: &mut BTreeSet<String>,
    visiting: &mut Vec<String>,
) -> Result<(), Ros2Error> {
    for field in &msg.fields {
        let mut refs = Vec::new();
        collect_message_refs(&field.ty, &mut refs);
        for key in refs {
            if visiting.contains(&key) {
                let mut cycle = visiting.clone();
                cycle.push(key);
                return Err(Ros2Error::Recursive(cycle.join(" -> ")));
            }
            if done.contains(&key) {
                continue;
            }
            let nested = store.message(&key)?;
            visiting.push(key.clone());
            collect_records(store, &nested, out, done, visiting)?;
            visiting.pop();
            done.insert(key.clone());
            out.push((key, nested));
        }
    }
    Ok(())
}

fn collect_message_refs(ty: &RosType, out: &mut Vec<String>) {
    match ty {
        RosType::Message(key) => out.push(key.clone()),
        RosType::Array { elem, .. } => collect_message_refs(elem, out),
        RosType::Prim(_) | RosType::Str { .. } => {}
    }
}

fn drm_type(
    ty: &RosType,
    policy: &BoundsPolicy,
    record_idents: &BTreeMap<String, String>,
    context: &str,
) -> Result<String, Ros2Error> {
    let bound = |b: u32, what: &str| -> Result<u32, Ros2Error> {
        if b == 0 {
            Err(Ros2Error::InvalidBound(format!("{context}: {what} is 0")))
        } else {
            Ok(b)
        }
    };
    Ok(match ty {
        RosType::Prim(p) => p.drm().as_str().to_string(),
        RosType::Str { bound: b, .. } => {
            let max = bound(b.unwrap_or(policy.string_bound), "string bound")?;
            format!("string[{max}]")
        }
        RosType::Message(key) => {
            let ident = record_idents
                .get(key)
                .ok_or_else(|| Ros2Error::UnknownMessage(key.clone()))?;
            ident.clone()
        }
        RosType::Array { elem, len } => match elem.as_ref() {
            RosType::Prim(RosPrim::U8) if !matches!(len, RosArrayLen::Fixed(_)) => {
                let max = match len {
                    RosArrayLen::Bounded(n) => bound(*n, "bytes bound")?,
                    RosArrayLen::Unbounded => bound(policy.bytes_bound, "bytes default bound")?,
                    RosArrayLen::Fixed(_) => unreachable!("guard"),
                };
                format!("bytes[<={max}]")
            }
            RosType::Prim(p) => {
                let drm = p.drm().as_str();
                match len {
                    RosArrayLen::Fixed(n) => format!("{drm}[{n}]"),
                    RosArrayLen::Bounded(n) => {
                        format!("{drm}[<={}]", bound(*n, "array bound")?)
                    }
                    RosArrayLen::Unbounded => {
                        format!(
                            "{drm}[<={}]",
                            bound(policy.array_bound, "array default bound")?
                        )
                    }
                }
            }
            RosType::Str { bound: elem_b, .. } => {
                let elem_max = bound(
                    elem_b.unwrap_or(policy.string_array_elem),
                    "string-array element bound",
                )?;
                match len {
                    RosArrayLen::Fixed(n) => format!("string[{elem_max}][{n}]"),
                    RosArrayLen::Bounded(n) => {
                        format!("string[{elem_max}][<={}]", bound(*n, "string-array bound")?)
                    }
                    RosArrayLen::Unbounded => format!(
                        "string[{elem_max}][<={}]",
                        bound(policy.string_array_count, "string-array default bound")?
                    ),
                }
            }
            RosType::Message(key) => {
                let ident = record_idents
                    .get(key)
                    .ok_or_else(|| Ros2Error::UnknownMessage(key.clone()))?;
                match len {
                    RosArrayLen::Fixed(n) => format!("{ident}[{n}]"),
                    RosArrayLen::Bounded(n) => {
                        format!("{ident}[<={}]", bound(*n, "record-array bound")?)
                    }
                    RosArrayLen::Unbounded => format!(
                        "{ident}[<={}]",
                        bound(policy.record_array_bound, "record-array default bound")?
                    ),
                }
            }
            RosType::Array { .. } => {
                return Err(Ros2Error::Unsupported(format!(
                    "{context}: nested array element"
                )));
            }
        },
    })
}

fn pascal(s: &str) -> String {
    let mut out = String::new();
    let mut upper = true;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            if upper {
                out.push(ch.to_ascii_uppercase());
                upper = false;
            } else {
                out.push(ch);
            }
        } else {
            upper = true;
        }
    }
    if out.is_empty() {
        out.push('X');
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'X');
    }
    out
}

fn snake(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("UInt") {
        return format!("uint{}", snake(rest));
    }
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_uppercase() {
            let prev = if i > 0 { chars[i - 1] } else { '\0' };
            let prev_word = i > 0 && (prev.is_ascii_lowercase() || prev.is_ascii_digit());
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
            if i > 0 && (prev_word || (next_lower && prev.is_ascii_uppercase())) {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("msg");
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'x');
    }
    out
}

// ---------------------------------------------------------------------------
// Rust CDR -> canonical DRM mapping generation
// ---------------------------------------------------------------------------

struct VarInfo {
    field_index: usize,
    desc_off: u64,
    multi: bool,
    elem_size: u64,
    elem_align: u32,
    max: u64,
}

fn variable_infos(fields: &[Field], layout: &StructLayout, records: &[RecordDef]) -> Vec<VarInfo> {
    let vars: Vec<(usize, &Field)> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| variable_parts_with(&f.ty, records).is_some())
        .collect();
    let multi = vars.len() > 1;
    let per: u64 = if multi { 8 } else { 4 };
    let nvar = u64::try_from(vars.len()).unwrap_or(0);
    let desc_base = layout.header_end.saturating_sub(nvar * per);
    vars.iter()
        .enumerate()
        .filter_map(|(i, (field_index, f))| {
            let (elem_size, elem_align, max) = variable_parts_with(&f.ty, records)?;
            Some(VarInfo {
                field_index: *field_index,
                desc_off: desc_base + u64::try_from(i).unwrap_or(0) * per,
                multi,
                elem_size,
                elem_align,
                max,
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn generate_rust_mapping(
    top: &RosMessage,
    records: &[(String, RosMessage)],
    record_idents: &BTreeMap<String, String>,
    topic_file: &TopicFile,
    topic_layout: &StructLayout,
    _store: &Ros2Store,
    topic: &str,
    ros_type: &str,
) -> Result<String, Ros2Error> {
    let mut s = String::new();
    s.push_str("// @generated by drm ros2 translator; do not edit.\n");
    let _ = writeln!(s, "// ROS 2 type: {ros_type} -> DRM topic {topic}\n");
    s.push_str("#![allow(dead_code, non_snake_case, non_camel_case_types, unused_variables)]\n\n");
    s.push_str("use drm_cdr::{CdrError, CdrReader};\n\n");
    let _ = writeln!(
        s,
        "pub const SAMPLE_MAX: usize = {};",
        topic_layout.sample_max
    );
    let _ = writeln!(
        s,
        "const HEADER_END: usize = {};\n",
        topic_layout.header_end
    );
    emit_put_helpers(&mut s);

    // Record readers in dependency order (children first).
    for (key, msg) in records {
        let ident = record_idents
            .get(key)
            .cloned()
            .ok_or_else(|| Ros2Error::UnknownMessage(key.clone()))?;
        if msg.fields.is_empty() {
            if key == "std_msgs/Empty" {
                // Placeholder reader: consumes no CDR bytes; writes the single
                // canonical placeholder byte.
                let _ = writeln!(
                    s,
                    "fn read_{ident}(_r: &mut CdrReader<'_>, dst: &mut [u8]) -> Result<usize, CdrError> {{\n    if let Some(first) = dst.first_mut() {{ *first = 0; }}\n    Ok(0)\n}}\n"
                );
                continue;
            }
            return Err(Ros2Error::Unsupported(format!(
                "nested message `{key}` has no fields and cannot be a DRM record"
            )));
        }
        let rec = topic_file
            .records
            .iter()
            .find(|r| r.name == ident)
            .ok_or_else(|| Ros2Error::InvalidSchema(format!("record `{ident}` missing")))?;
        let layout = record_layout(&topic_file.records, &ident)
            .map_err(|e| Ros2Error::InvalidSchema(format!("record layout: {e:?}")))?;
        emit_reader(
            &mut s,
            &format!("fn read_{ident}"),
            msg,
            &rec.fields,
            &layout,
            topic_file,
            record_idents,
            false,
        )?;
        s.push('\n');
    }

    emit_reader(
        &mut s,
        "pub fn cdr_to_drm",
        top,
        &topic_file.fields,
        topic_layout,
        topic_file,
        record_idents,
        true,
    )?;
    Ok(s)
}

#[allow(clippy::too_many_arguments)]
fn emit_reader(
    s: &mut String,
    name: &str,
    msg: &RosMessage,
    drm_fields: &[Field],
    layout: &StructLayout,
    topic_file: &TopicFile,
    record_idents: &BTreeMap<String, String>,
    is_top: bool,
) -> Result<(), Ros2Error> {
    if msg.fields.len() != drm_fields.len() {
        return Err(Ros2Error::InvalidSchema(format!(
            "{name}: {} ROS fields vs {} DRM fields",
            msg.fields.len(),
            drm_fields.len()
        )));
    }
    if is_top {
        let _ = writeln!(
            s,
            "{name}(payload: &[u8], dst: &mut [u8]) -> Result<usize, CdrError> {{"
        );
    } else {
        let _ = writeln!(
            s,
            "{name}(r: &mut CdrReader<'_>, dst: &mut [u8]) -> Result<usize, CdrError> {{"
        );
    }
    let _ = writeln!(
        s,
        "    if dst.len() < {} {{ return Err(CdrError::LengthOverflow); }}",
        layout.sample_max
    );
    let _ = writeln!(
        s,
        "    for b in dst[..{}].iter_mut() {{ *b = 0; }}",
        layout.sample_max
    );
    if is_top {
        let _ = writeln!(s, "    let mut _reader = CdrReader::new(payload)?;");
        let _ = writeln!(s, "    let r = &mut _reader;");
    }
    let _ = writeln!(s, "    let mut cursor: usize = {};", layout.header_end);
    let vars = variable_infos(drm_fields, layout, &topic_file.records);
    for (i, (ros_field, drm_field)) in msg.fields.iter().zip(drm_fields).enumerate() {
        let wide = ros_str_wide(&ros_field.ty);
        if let Some(var) = vars.iter().find(|v| v.field_index == i) {
            emit_variable_field(s, &drm_field.ty, var, record_idents, wide)?;
        } else {
            let off = layout
                .members
                .iter()
                .find(|m| m.region == Region::Header && m.name == drm_field.name)
                .map_or(0, |m| m.offset);
            emit_fixed_field(s, &drm_field.ty, off, topic_file, wide)?;
        }
    }
    if is_top {
        let _ = writeln!(
            s,
            "    if r.remaining() != 0 {{ return Err(CdrError::TrailingBytes); }}"
        );
    }
    let _ = writeln!(s, "    Ok(cursor)");
    let _ = writeln!(s, "}}");
    Ok(())
}

fn prim_read(p: Prim) -> &'static str {
    match p {
        Prim::Bool => "read_bool",
        Prim::I8 => "read_i8",
        Prim::U8 => "read_u8",
        Prim::I16 => "read_i16",
        Prim::U16 => "read_u16",
        Prim::I32 => "read_i32",
        Prim::U32 => "read_u32",
        Prim::I64 => "read_i64",
        Prim::U64 => "read_u64",
        Prim::F32 => "read_f32",
        Prim::F64 => "read_f64",
    }
}

fn prim_put(p: Prim) -> &'static str {
    match p {
        Prim::Bool => "put_bool",
        Prim::I8 => "put_i8",
        Prim::U8 => "put_u8",
        Prim::I16 => "put_i16",
        Prim::U16 => "put_u16",
        Prim::I32 => "put_i32",
        Prim::U32 => "put_u32",
        Prim::I64 => "put_i64",
        Prim::U64 => "put_u64",
        Prim::F32 => "put_f32",
        Prim::F64 => "put_f64",
    }
}

/// Whether a ROS field is a `wstring` (or an array of `wstring`), which CDR
/// encodes as UTF-16 rather than UTF-8.
/// REQ: REQ-TOOL-087.
fn ros_str_wide(ty: &RosType) -> bool {
    match ty {
        RosType::Str { wide, .. } => *wide,
        RosType::Array { elem, .. } => matches!(elem.as_ref(), RosType::Str { wide: true, .. }),
        RosType::Prim(_) | RosType::Message(_) => false,
    }
}

fn emit_fixed_field(
    s: &mut String,
    ty: &Type,
    off: u64,
    topic_file: &TopicFile,
    wide: bool,
) -> Result<(), Ros2Error> {
    match ty {
        Type::Prim(p) => {
            let _ = writeln!(
                s,
                "    let _v = r.{}()?; {}(dst, {off}, _v);",
                prim_read(*p),
                prim_put(*p)
            );
        }
        Type::Enum { .. } => {
            return Err(Ros2Error::Unsupported(
                "enums are not produced by the translator".to_string(),
            ));
        }
        Type::FixedArray { elem, n } => {
            let es = canon::prim_layout(*elem).size;
            let _ = writeln!(s, "    for _i in 0..{n}u64 {{");
            let _ = writeln!(s, "        let _v = r.{}()?;", prim_read(*elem));
            let _ = writeln!(
                s,
                "        {}(dst, {off} + _i as usize * {es}, _v);",
                prim_put(*elem)
            );
            let _ = writeln!(s, "    }}");
        }
        Type::Record { name } => {
            let max = record_layout(&topic_file.records, name)
                .map_err(|e| Ros2Error::InvalidSchema(format!("record layout: {e:?}")))?
                .sample_max;
            let _ = writeln!(s, "    read_{name}(r, &mut dst[{off}..{}])?;", off + max);
        }
        Type::RecordFixedArray { record, n } => {
            let max = record_layout(&topic_file.records, record)
                .map_err(|e| Ros2Error::InvalidSchema(format!("record layout: {e:?}")))?
                .sample_max;
            let _ = writeln!(s, "    for _i in 0..{n}u64 {{");
            let _ = writeln!(s, "        let _o = {off} + _i as usize * {max};");
            let _ = writeln!(s, "        read_{record}(r, &mut dst[_o.._o + {max}])?;");
            let _ = writeln!(s, "    }}");
        }
        Type::StringFixedArray { elem_max, n } => {
            let stride = string_slot_stride(*elem_max).unwrap_or(0);
            let read = if wide { "read_wstring" } else { "read_string" };
            let _ = writeln!(s, "    for _i in 0..{n}u64 {{");
            let _ = writeln!(s, "        let _s = r.{read}()?;");
            let _ = writeln!(s, "        let _b = _s.as_bytes();");
            let _ = writeln!(
                s,
                "        if _b.len() > {elem_max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            let _ = writeln!(s, "        let _slot = {off} + _i as usize * {stride};");
            let _ = writeln!(s, "        put_u32(dst, _slot, _b.len() as u32);");
            let _ = writeln!(
                s,
                "        dst[_slot + 4.._slot + 4 + _b.len()].copy_from_slice(_b);"
            );
            let _ = writeln!(s, "    }}");
        }
        _ => {
            return Err(Ros2Error::InvalidSchema(
                "variable member passed to fixed writer".to_string(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn emit_variable_field(
    s: &mut String,
    ty: &Type,
    var: &VarInfo,
    _record_idents: &BTreeMap<String, String>,
    wide: bool,
) -> Result<(), Ros2Error> {
    let desc = var.desc_off;
    let multi = var.multi;
    let align = var.elem_align;
    let es = var.elem_size;
    let max = var.max;
    let emit_desc = |s: &mut String| {
        let _ = writeln!(s, "    let _off = align_up(cursor, {align}usize);");
        let _ = writeln!(s, "    put_u32(dst, {desc}usize, cnt as u32);");
        if multi {
            let _ = writeln!(s, "    put_u32(dst, {}usize, _off as u32);", desc + 4);
        }
    };
    match ty {
        Type::String { .. } => {
            let read = if wide { "read_wstring" } else { "read_string" };
            let _ = writeln!(s, "    let _s = r.{read}()?;");
            let _ = writeln!(s, "    let _b = _s.as_bytes();");
            let _ = writeln!(s, "    let cnt = _b.len();");
            let _ = writeln!(
                s,
                "    if cnt > {max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            emit_desc(s);
            let _ = writeln!(s, "    dst[_off.._off + cnt].copy_from_slice(_b);");
            let _ = writeln!(s, "    cursor = _off + cnt;");
        }
        Type::Bytes { .. } => {
            let _ = writeln!(s, "    let cnt = r.read_sequence_len()?;");
            let _ = writeln!(
                s,
                "    if cnt > {max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            emit_desc(s);
            let _ = writeln!(s, "    for _i in 0..cnt {{");
            let _ = writeln!(s, "        dst[_off + _i] = r.read_u8()?;");
            let _ = writeln!(s, "    }}");
            let _ = writeln!(s, "    cursor = _off + cnt;");
        }
        Type::Bounded { elem, .. } => {
            let _ = writeln!(s, "    let cnt = r.read_sequence_len()?;");
            let _ = writeln!(
                s,
                "    if cnt > {max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            emit_desc(s);
            let _ = writeln!(s, "    for _i in 0..cnt {{");
            let _ = writeln!(s, "        let _v = r.{}()?;", prim_read(*elem));
            let _ = writeln!(
                s,
                "        {}(dst, _off + _i * {es}usize, _v);",
                prim_put(*elem)
            );
            let _ = writeln!(s, "    }}");
            let _ = writeln!(s, "    cursor = _off + cnt * {es}usize;");
        }
        Type::RecordBounded { record, .. } => {
            let _ = writeln!(s, "    let cnt = r.read_sequence_len()?;");
            let _ = writeln!(
                s,
                "    if cnt > {max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            emit_desc(s);
            let _ = writeln!(s, "    for _i in 0..cnt {{");
            let _ = writeln!(s, "        let _o = _off + _i * {es}usize;");
            let _ = writeln!(
                s,
                "        read_{record}(r, &mut dst[_o.._o + {es}usize])?;"
            );
            let _ = writeln!(s, "    }}");
            let _ = writeln!(s, "    cursor = _off + cnt * {es}usize;");
        }
        Type::StringBoundedArray { elem_max, .. } => {
            let read = if wide { "read_wstring" } else { "read_string" };
            let _ = writeln!(s, "    let cnt = r.read_sequence_len()?;");
            let _ = writeln!(
                s,
                "    if cnt > {max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            emit_desc(s);
            let _ = writeln!(s, "    for _i in 0..cnt {{");
            let _ = writeln!(s, "        let _s = r.{read}()?;");
            let _ = writeln!(s, "        let _b = _s.as_bytes();");
            let _ = writeln!(
                s,
                "        if _b.len() > {elem_max}usize {{ return Err(CdrError::BoundExceeded); }}"
            );
            let _ = writeln!(s, "        let _slot = _off + _i * {es}usize;");
            let _ = writeln!(s, "        put_u32(dst, _slot, _b.len() as u32);");
            let _ = writeln!(
                s,
                "        dst[_slot + 4.._slot + 4 + _b.len()].copy_from_slice(_b);"
            );
            let _ = writeln!(s, "    }}");
            let _ = writeln!(s, "    cursor = _off + cnt * {es}usize;");
        }
        _ => {
            return Err(Ros2Error::InvalidSchema(
                "fixed member passed to variable writer".to_string(),
            ));
        }
    }
    Ok(())
}

fn emit_put_helpers(s: &mut String) {
    let _ = writeln!(
        s,
        "fn align_up(x: usize, a: usize) -> usize {{ (x + (a - 1)) & !(a - 1) }}"
    );
    let _ = writeln!(
        s,
        "fn put_bool(dst: &mut [u8], off: usize, v: bool) {{ dst[off] = u8::from(v); }}"
    );
    let _ = writeln!(
        s,
        "fn put_u8(dst: &mut [u8], off: usize, v: u8) {{ dst[off] = v; }}"
    );
    let _ = writeln!(
        s,
        "fn put_i8(dst: &mut [u8], off: usize, v: i8) {{ dst[off] = v as u8; }}"
    );
    let _ = writeln!(
        s,
        "fn put_u16(dst: &mut [u8], off: usize, v: u16) {{ dst[off..off + 2].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_i16(dst: &mut [u8], off: usize, v: i16) {{ dst[off..off + 2].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_u32(dst: &mut [u8], off: usize, v: u32) {{ dst[off..off + 4].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_i32(dst: &mut [u8], off: usize, v: i32) {{ dst[off..off + 4].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_u64(dst: &mut [u8], off: usize, v: u64) {{ dst[off..off + 8].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_i64(dst: &mut [u8], off: usize, v: i64) {{ dst[off..off + 8].copy_from_slice(&v.to_le_bytes()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_f32(dst: &mut [u8], off: usize, v: f32) {{ put_u32(dst, off, v.to_bits()); }}"
    );
    let _ = writeln!(
        s,
        "fn put_f64(dst: &mut [u8], off: usize, v: f64) {{ put_u64(dst, off, v.to_bits()); }}"
    );
    s.push('\n');
}
