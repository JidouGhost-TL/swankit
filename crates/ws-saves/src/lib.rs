//! Declarative WonderSwan game save grammars backed by `formatkit-schema`.
#![forbid(unsafe_code)]
pub mod freya;
mod transform;

use formatkit_core::{bytes_at, Endian, Error, Result};
use formatkit_layout::{patch_bytes, U16Field, U32Field, U8Field};
use serde_json::Value as Json;
use std::{collections::HashMap, sync::OnceLock};

pub(crate) const MAX_ITEMS: usize = 1_048_576;
pub(crate) fn bad(message: impl Into<String>) -> Error {
    Error::Malformed(message.into())
}

/// A generated fixed field; symbolic/conditional fields live in the semantic program.
#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub medium: String,
    pub offset: usize,
    pub size: usize,
    pub encoding: String,
}
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Constraint {
    UnsignedRange {
        minimum: u64,
        maximum: u64,
    },
    Enum {
        values: Vec<u64>,
    },
    PackedBcd {
        digits: u8,
        byte_order: String,
        minimum: u64,
        maximum: u64,
    },
}
impl Field {
    pub fn read(&self, bytes: &[u8]) -> Result<Json> {
        Ok(match (self.size, self.encoding.as_str()) {
            (1, "u8") => serde_json::json!(U8Field::new(self.offset).read(bytes)?),
            (2, "u16le") => {
                serde_json::json!(U16Field::new(self.offset, Endian::Little).read(bytes)?)
            }
            (4, "u32le") => {
                serde_json::json!(U32Field::new(self.offset, Endian::Little).read(bytes)?)
            }
            _ => serde_json::json!(bytes_at(bytes, self.offset, self.size)?),
        })
    }
    /// Edit the stored representation without changing surrounding bytes.
    pub fn write(&self, bytes: &mut [u8], value: &Json) -> Result<()> {
        let n = || {
            value
                .as_u64()
                .ok_or_else(|| bad("field requires unsigned scalar"))
        };
        match (self.size, self.encoding.as_str()) {
            (1, "u8") => U8Field::new(self.offset).write(
                bytes,
                u8::try_from(n()?).map_err(|_| bad("u8 field overflow"))?,
            ),
            (2, "u16le") => U16Field::new(self.offset, Endian::Little).write(
                bytes,
                u16::try_from(n()?).map_err(|_| bad("u16 field overflow"))?,
            ),
            (4, "u32le") => U32Field::new(self.offset, Endian::Little).write(
                bytes,
                u32::try_from(n()?).map_err(|_| bad("u32 field overflow"))?,
            ),
            _ => {
                let v = value
                    .as_array()
                    .ok_or_else(|| bad("field requires byte array"))?;
                if v.len() != self.size {
                    return Err(bad("field edit extent"));
                }
                let data = v
                    .iter()
                    .map(|v| {
                        v.as_u64()
                            .and_then(|n| u8::try_from(n).ok())
                            .ok_or_else(|| bad("byte edit range"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                patch_bytes(bytes, self.offset, &data)
            }
        }
    }
}
/// Compact build-time summary of a declared save medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaSummary {
    pub kind: &'static str,
    pub sizes: &'static [u64],
}

/// Compact build-time metadata for a bundled save definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatSummary {
    pub id: &'static str,
    pub media: &'static [MediaSummary],
    pub field_count: usize,
}

impl FormatSummary {
    pub fn accepts_size(&self, length: usize) -> bool {
        let len = length as u64;
        self.media.iter().any(|m| m.sizes.contains(&len))
    }

    pub fn accepts_primary_size(&self, length: usize) -> bool {
        let len = length as u64;
        let cartridge = self
            .media
            .iter()
            .any(|m| matches!(m.kind, "cartridge-sram" | "cartridge-eeprom"));
        self.media
            .iter()
            .filter(|m| !cartridge || m.kind != "internal-eeprom")
            .any(|m| m.sizes.contains(&len))
    }
}

/// Game identity and its generated grammar.
#[derive(Debug)]
pub struct Format {
    pub id: String,
    pub fields: Vec<Field>,
    pub records: Vec<(String, usize)>,
    constraints: Vec<Option<Constraint>>,
    copy_groups: Vec<CopyGroup>,
    definition: Json,
}
#[derive(Debug, Clone)]
pub struct CopyGroup {
    pub name: String,
    pub fields: Vec<usize>,
}
include!(concat!(env!("OUT_DIR"), "/definitions.rs"));

fn decode_bundled_blob(index: usize) -> Result<Format> {
    let raw = miniz_oxide::inflate::decompress_to_vec(DEFINITION_BLOBS[index])
        .map_err(|_| bad("bundled save definition inflate error"))?;
    let json = std::str::from_utf8(&raw).map_err(|_| bad("bundled save definition utf-8 error"))?;
    Format::from_json(json)
}

fn load_slot(index: usize) -> Result<&'static Format> {
    static SLOTS: [OnceLock<Result<Format>>; DEFINITION_COUNT] =
        [const { OnceLock::new() }; DEFINITION_COUNT];
    SLOTS[index]
        .get_or_init(|| decode_bundled_blob(index))
        .as_ref()
        .map_err(|e| bad(e.to_string()))
}

fn models() -> &'static Result<Vec<Format>> {
    static MODELS: OnceLock<Result<Vec<Format>>> = OnceLock::new();
    MODELS.get_or_init(|| (0..DEFINITION_COUNT).map(decode_bundled_blob).collect())
}

/// Lightweight metadata for all bundled save definitions without decompressing or parsing JSON.
pub fn format_summaries() -> &'static [FormatSummary] {
    DEFINITION_SUMMARIES
}

pub fn formats() -> Result<&'static [Format]> {
    models().as_deref().map_err(|e| bad(e.to_string()))
}

pub fn format(id: &str) -> Result<&'static Format> {
    let index = DEFINITION_SUMMARIES
        .iter()
        .position(|s| s.id == id)
        .ok_or_else(|| bad("unknown save format"))?;
    load_slot(index)
}

/// External semantic tables, such as ROM-derived password-hash lookup data.
#[derive(Debug, Default)]
pub struct DecodeContext {
    pub tables: HashMap<String, Vec<u8>>,
    pub images: HashMap<String, Vec<u8>>,
}
impl Format {
    /// Load a versioned definition; parsing and semantic limits reject malformed data.
    pub fn from_json(json: &str) -> Result<Self> {
        if json.len() > 4 * MAX_ITEMS {
            return Err(bad("definition size limit"));
        }
        let definition: Json =
            serde_json::from_str(json).map_err(|e| bad(format!("save definition: {e}")))?;
        let version = definition["schema"]
            .as_str()
            .ok_or_else(|| bad("save definition schema missing"))?;
        if !matches!(version, "swankit-save-def/1" | "swankit-save-def/2") {
            return Err(bad("unsupported save definition schema"));
        }
        if version == "swankit-save-def/2" {
            const TOP_LEVEL_KEYS: &[&str] = &[
                "schema",
                "id",
                "implementation",
                "media",
                "entry",
                "fields",
                "records",
                "blocks",
                "checksums",
                "validity",
                "primitives",
                "program",
                "copy_groups",
                "schema_rules",
            ];
            let object = definition
                .as_object()
                .ok_or_else(|| bad("save definition must be an object"))?;
            if object
                .keys()
                .any(|key| !TOP_LEVEL_KEYS.contains(&key.as_str()))
            {
                return Err(bad("unknown save definition property"));
            }
            let field_keys = [
                "name",
                "medium",
                "offset",
                "size",
                "encoding",
                "type",
                "meaning",
                "confidence",
                "evidence",
                "array",
                "constraint",
            ];
            for field in definition["fields"]
                .as_array()
                .ok_or_else(|| bad("definition array"))?
            {
                let object = field
                    .as_object()
                    .ok_or_else(|| bad("field definition must be an object"))?;
                if object.keys().any(|key| !field_keys.contains(&key.as_str())) {
                    return Err(bad("unknown field property"));
                }
            }
        }
        if [
            "replica_groups",
            "copy_policy",
            "read_policy",
            "write_policy",
        ]
        .iter()
        .any(|key| definition.get(*key).is_some())
        {
            return Err(bad("unknown copy policy; use copy_groups"));
        }
        let text = |v: &Json| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| bad("definition string"))
        };
        let extent = |v: &Json| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= MAX_ITEMS)
                .ok_or_else(|| bad("definition extent"))
        };
        fn array(v: &Json) -> Result<&[Json]> {
            v.as_array()
                .map(Vec::as_slice)
                .ok_or_else(|| bad("definition array"))
        }
        let media = array(&definition["media"])?;
        if media.is_empty() {
            return Err(bad("definition has no media"));
        }
        for m in media {
            if !matches!(
                m["kind"].as_str(),
                Some("cartridge-sram" | "cartridge-eeprom" | "internal-eeprom")
            ) {
                return Err(bad("medium kind"));
            }
            let sizes = array(&m["sizes"])?;
            if sizes.is_empty() {
                return Err(bad("medium has no sizes"));
            }
            for size in sizes {
                if extent(size)? == 0 {
                    return Err(bad("empty medium"));
                }
            }
        }
        for key in ["primitives", "checksums", "validity"] {
            if !definition[key].is_object() {
                return Err(bad("definition policy object"));
            }
        }
        array(&definition["blocks"])?;
        if definition.get("program").is_some_and(|v| !v.is_null()) {
            if definition["program"]["t"] != "Module" {
                return Err(bad("definition program root"));
            }
            array(&definition["program"]["body"])?;
        } else if !definition["schema_rules"].is_object() {
            return Err(bad("definition requires schema_rules or program"));
        }
        if definition.get("entry").is_some_and(|v| !v.is_null())
            && !matches!(
                definition["entry"]["mode"].as_str(),
                Some("program" | "sys-argv" | "arguments" | "direct" | "schema")
            )
        {
            return Err(bad("definition entry mode"));
        }
        let raw_fields = array(&definition["fields"])?;
        let fields = raw_fields
            .iter()
            .map(|f| {
                let offset = extent(&f["offset"])?;
                let size = extent(&f["size"])?;
                if size == 0 || offset.checked_add(size).is_none_or(|end| end > MAX_ITEMS) {
                    return Err(bad("field extent"));
                }
                Ok(Field {
                    name: text(&f["name"])?,
                    medium: text(&f["medium"])?,
                    offset,
                    size,
                    encoding: text(&f["encoding"])?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let constraints = raw_fields
            .iter()
            .zip(&fields)
            .map(|(raw, field)| {
                let Some(value) = raw.get("constraint") else {
                    return Ok(None);
                };
                if version != "swankit-save-def/2" {
                    return Err(bad("field constraints require swankit-save-def/2"));
                }
                let policy: Constraint = serde_json::from_value(value.clone())
                    .map_err(|_| bad("malformed field constraint"))?;
                let field_type = raw["type"].as_str();
                let numeric_storage = matches!(
                    (field.size, field.encoding.as_str()),
                    (1, "u8") | (2, "u16le") | (4, "u32le")
                );
                let scalar = numeric_storage && field_type == Some("unsigned");
                let limit = match field.size {
                    1 => u8::MAX as u64,
                    2 => u16::MAX as u64,
                    4 => u32::MAX as u64,
                    _ => 0,
                };
                match &policy {
                    Constraint::UnsignedRange { minimum, maximum } => {
                        if !scalar || minimum > maximum || *maximum > limit {
                            return Err(bad(
                                "invalid unsigned-range constraint for field representation",
                            ));
                        }
                    }
                    Constraint::Enum { values } => {
                        if !scalar
                            || values.is_empty()
                            || values.iter().any(|n| *n > limit)
                            || values
                                .iter()
                                .collect::<std::collections::HashSet<_>>()
                                .len()
                                != values.len()
                        {
                            return Err(bad("invalid enum constraint for field representation"));
                        }
                    }
                    Constraint::PackedBcd {
                        digits,
                        byte_order,
                        minimum,
                        maximum,
                    } => {
                        if numeric_storage
                            || field_type != Some("bytes")
                            || *digits == 0
                            || *digits > 16
                            || usize::from(*digits) > field.size.saturating_mul(2)
                            || !matches!(byte_order.as_str(), "little" | "big")
                            || minimum > maximum
                            || *maximum > 99_999_999_999_999_999u64
                        {
                            return Err(bad(
                                "invalid packed-bcd constraint for field representation",
                            ));
                        }
                        let cap = 10u64
                            .checked_pow(u32::from(*digits))
                            .and_then(|n| n.checked_sub(1))
                            .ok_or_else(|| bad("packed-bcd digit limit"))?;
                        if *maximum > cap {
                            return Err(bad("packed-bcd range exceeds declared digits"));
                        }
                    }
                }
                Ok(Some(policy))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut copy_groups = Vec::new();
        if version == "swankit-save-def/2" {
            if let Some(raw_groups) = definition.get("copy_groups") {
                let groups = raw_groups
                    .as_array()
                    .ok_or_else(|| bad("copy_groups must be an array"))?;
                let mut group_names = std::collections::HashSet::new();
                let mut claimed = std::collections::HashSet::new();
                for group in groups {
                    if !group.is_object()
                        || group
                            .as_object()
                            .is_some_and(|m| m.keys().any(|key| key != "name" && key != "fields"))
                    {
                        return Err(bad("unknown copy group property"));
                    }
                    let name = group["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| bad("copy group name"))?
                        .to_owned();
                    if !group_names.insert(name.clone()) {
                        return Err(bad("duplicate copy group name"));
                    }
                    let members = group["fields"]
                        .as_array()
                        .ok_or_else(|| bad("copy group fields must be an array"))?;
                    if members.len() < 2 {
                        return Err(bad("copy group requires at least two fields"));
                    }
                    let mut indexes = Vec::new();
                    for member in members {
                        let member = member
                            .as_str()
                            .ok_or_else(|| bad("copy group member must be a field name"))?;
                        let matches: Vec<_> = fields
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| f.name == member)
                            .map(|(i, _)| i)
                            .collect();
                        if matches.is_empty() {
                            return Err(bad(format!("dangling copy group member: {member}")));
                        }
                        if matches.len() != 1 {
                            return Err(bad(format!("ambiguous copy group member: {member}")));
                        }
                        let i = matches[0];
                        if !claimed.insert(i) || indexes.contains(&i) {
                            return Err(bad("duplicate copy group membership"));
                        }
                        for previous in &indexes {
                            let a: &Field = &fields[*previous];
                            let b: &Field = &fields[i];
                            if (a.size, a.encoding.as_str(), a.medium.as_str())
                                != (b.size, b.encoding.as_str(), b.medium.as_str())
                            {
                                return Err(bad("incompatible copy group member representation"));
                            }
                            let a_end = a
                                .offset
                                .checked_add(a.size)
                                .ok_or_else(|| bad("copy group field extent"))?;
                            let b_end = b
                                .offset
                                .checked_add(b.size)
                                .ok_or_else(|| bad("copy group field extent"))?;
                            if a.offset < b_end && b.offset < a_end {
                                return Err(bad("overlapping copy group member extents"));
                            }
                        }
                        indexes.push(i);
                    }
                    copy_groups.push(CopyGroup {
                        name,
                        fields: indexes,
                    });
                }
            }
        } else if definition.get("copy_groups").is_some() {
            return Err(bad("copy groups require swankit-save-def/2"));
        }
        for block in array(&definition["blocks"])? {
            if extent(&block["field"])? >= fields.len() {
                return Err(bad("block field index"));
            }
        }
        let records = array(&definition["records"])?
            .iter()
            .map(|r| {
                let width = extent(&r["width"])?;
                if width == 0 {
                    return Err(bad("empty record"));
                }
                Ok((text(&r["name"])?, width))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            id: text(&definition["id"])?,
            fields,
            records,
            constraints,
            copy_groups,
            definition,
        })
    }
    /// Portable source definition, including symbolic semantics and policy.
    pub fn definition(&self) -> &Json {
        &self.definition
    }
    pub fn copy_group_for_field(&self, field: usize) -> Option<&CopyGroup> {
        self.copy_groups
            .iter()
            .find(|group| group.fields.contains(&field))
    }
    pub fn copy_groups(&self) -> &[CopyGroup] {
        &self.copy_groups
    }
    pub(crate) fn field_constraint(&self, field: usize) -> Option<&Constraint> {
        self.constraints.get(field).and_then(Option::as_ref)
    }
    pub fn validate_field_value(&self, field: usize, value: &Json) -> Result<()> {
        let f = self
            .fields
            .get(field)
            .ok_or_else(|| bad("unknown field index"))?;
        let Some(policy) = self.constraints.get(field).and_then(Option::as_ref) else {
            return Ok(());
        };
        match policy {
            Constraint::UnsignedRange { minimum, maximum } => {
                let n = value
                    .as_u64()
                    .ok_or_else(|| bad("field constraint requires unsigned integer"))?;
                if n < *minimum || n > *maximum {
                    return Err(bad(format!(
                        "value {n} is outside field constraint {minimum}..={maximum}"
                    )));
                }
            }
            Constraint::Enum { values } => {
                let n = value
                    .as_u64()
                    .ok_or_else(|| bad("field constraint requires unsigned integer"))?;
                if !values.contains(&n) {
                    return Err(bad(format!("value {n} is not an allowed field value")));
                }
            }
            Constraint::PackedBcd {
                digits,
                byte_order,
                minimum,
                maximum,
            } => {
                let input = value
                    .as_array()
                    .ok_or_else(|| bad("packed BCD field requires byte array"))?;
                schema_bridge::parse_packed_bcd_array_json(
                    input, f.size, *digits, byte_order, *minimum, *maximum,
                )?;
            }
        }
        Ok(())
    }
    /// Edit an explicitly selected stored field. Field names need not be unique.
    pub fn set_field(&self, bytes: &mut [u8], field: usize, value: &Json) -> Result<()> {
        self.set_field_with_options(bytes, field, value, false)
    }
    /// Edit a stored field, optionally bypassing only its semantic value policy.
    /// Storage bounds and representation checks always apply.
    pub fn set_field_with_options(
        &self,
        bytes: &mut [u8],
        field: usize,
        value: &Json,
        skip_validation: bool,
    ) -> Result<()> {
        schema_bridge::patch_single_field_via_schema(self, bytes, field, value, skip_validation)
    }
    /// Collect every decoded validity/checksum flag with its JSON pointer.
    pub fn verify(&self, bytes: &[u8], name: &str) -> Result<Json> {
        self.verify_with_context(bytes, name, &DecodeContext::default())
    }
    pub fn verify_with_context(
        &self,
        bytes: &[u8],
        name: &str,
        context: &DecodeContext,
    ) -> Result<Json> {
        fn flags(v: &Json, path: &str, out: &mut serde_json::Map<String, Json>) {
            match v {
                Json::Object(m) => {
                    for (k, v) in m {
                        let p = format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
                        if matches!(
                            k.as_str(),
                            "valid"
                                | "checksum_ok"
                                | "signature_valid"
                                | "ok"
                                | "crc_ok"
                                | "checksum_valid"
                        ) && v.is_boolean()
                        {
                            out.insert(p.clone(), v.clone());
                        }
                        flags(v, &p, out);
                    }
                }
                Json::Array(a) => {
                    for (i, v) in a.iter().enumerate() {
                        flags(v, &format!("{path}/{i}"), out);
                    }
                }
                _ => {}
            }
        }
        let decoded = self.decode_with_context(bytes, name, context)?;
        let mut result = serde_json::Map::new();
        flags(&decoded, "", &mut result);
        Ok(Json::Object(result))
    }

    /// Decode to structured JSON via `formatkit-schema`. Only the transport key `file` is removed.
    pub fn decode(&self, bytes: &[u8], name: &str) -> Result<Json> {
        self.decode_with_context(bytes, name, &DecodeContext::default())
    }
    // A partial schema can have no applicable checks. Never let that make a
    // short companion image look like a valid primary save.
    fn require_primary_size(&self, length: usize) -> Result<()> {
        if !self.accepts_primary_size(length) {
            return Err(bad("unexpected primary save image size"));
        }
        Ok(())
    }

    pub fn decode_with_context(
        &self,
        bytes: &[u8],
        _name: &str,
        context: &DecodeContext,
    ) -> Result<Json> {
        if bytes.len() > MAX_ITEMS {
            return Err(bad("save image size limit"));
        }
        self.require_primary_size(bytes.len())?;
        for data in context.tables.values().chain(context.images.values()) {
            if data.len() > MAX_ITEMS {
                return Err(bad("context image limit"));
            }
        }
        let report = schema_bridge::verify_via_schema(self, bytes, context)?;
        let fields_map = match schema_bridge::decode_via_schema(self, bytes, context) {
            Ok(doc) => match doc.value.to_json() {
                Json::Object(map) => map,
                other => {
                    let mut m = serde_json::Map::new();
                    m.insert("value".into(), other);
                    m
                }
            },
            Err(_) => {
                let mut m = serde_json::Map::new();
                for field in &self.fields {
                    if field
                        .offset
                        .checked_add(field.size)
                        .is_some_and(|end| end <= bytes.len())
                    {
                        if let Ok(val) = field.read(bytes) {
                            m.entry(field.name.clone()).or_insert(val);
                        }
                    }
                }
                m
            }
        };
        let mut checks_map = serde_json::Map::with_capacity(report.checksums.len());
        for c in &report.checksums {
            checks_map.insert(c.name.clone(), serde_json::json!({ "ok": c.ok }));
        }
        let mut out = serde_json::Map::new();
        out.insert("id".into(), Json::String(self.id.clone()));
        // Some loaders select a copy by its header before checking individual
        // pages. Keep every failed page in the strict report and checksum_ok.
        let mut usable = report.ok;
        if let Some(names) = self.definition["validity"].get("any_record_checksum") {
            #[derive(serde::Deserialize)]
            #[serde(untagged, deny_unknown_fields)]
            enum Record {
                Checksum(String),
                Signed {
                    name: String,
                    offset: usize,
                    signature: String,
                },
            }
            let records: Vec<Record> = serde_json::from_value(names.clone())
                .map_err(|_| bad("invalid record checksum list"))?;
            if records.is_empty() {
                return Err(bad("invalid record checksum list"));
            }
            let mut header_ok = false;
            for record in records {
                let (name, present) = match record {
                    Record::Checksum(name) => (name, true),
                    Record::Signed {
                        name,
                        offset,
                        signature,
                    } => {
                        if signature.is_empty() {
                            return Err(bad("empty record signature"));
                        }
                        (
                            name,
                            bytes_at(bytes, offset, signature.len())? == signature.as_bytes(),
                        )
                    }
                };
                if name.is_empty() {
                    return Err(bad("empty record checksum name"));
                }
                // Both facts must come from the same slot.
                header_ok |= present && report.checksums.iter().any(|c| c.ok && c.name == name);
            }
            // Only measured checksum mismatches can be diagnostic. A
            // failed guard, bounds error or missing checksum hook is fatal.
            usable = header_ok
                && report.issues.iter().all(|issue| {
                    issue.category == "checksum"
                        && report
                            .checksums
                            .iter()
                            .any(|c| !c.ok && issue.path.as_deref() == Some(c.name.as_str()))
                });
        }
        out.insert("valid".into(), Json::Bool(usable));
        out.insert("outer_guards_ok".into(), Json::Bool(report.outer_guards_ok));
        out.insert("inner_guards_ok".into(), Json::Bool(report.inner_guards_ok));
        if !report.checksums.is_empty() {
            let checksum_ok = report.checksums.iter().all(|c| c.ok);
            out.insert("checksum_ok".into(), Json::Bool(checksum_ok));
        }
        out.insert("checks".into(), Json::Object(checks_map));
        out.insert("fields".into(), Json::Object(fields_map));
        if !report.issues.is_empty() {
            let issues: Vec<Json> = report
                .issues
                .iter()
                .map(|issue| {
                    serde_json::json!({
                        "category": issue.category,
                        "path": issue.path,
                        "message": issue.message,
                    })
                })
                .collect();
            out.insert("issues".into(), Json::Array(issues));
        }
        let mut value = Json::Object(out);
        normalize(&mut value);
        Ok(value)
    }
    /// Whether this save definition declares a checksum/mirror repair routine
    /// (false for checksum-less definitions without repair support).
    pub fn repair_supported(&self) -> bool {
        if let Some(supported) = self.definition["schema_rules"]["repair_supported"].as_bool() {
            return supported;
        }
        if let Some(checksums) = self.definition["schema_rules"]["checksums"].as_array() {
            if !checksums.is_empty() {
                return true;
            }
        }
        if let Some(checksums) = self.definition["checksums"].as_object() {
            if !checksums.is_empty() {
                return true;
            }
        }
        if schema_bridge::detect_xor_rotate_feedback_primitive(self).is_some()
            || !schema_bridge::detect_input_table_keys(self).is_empty()
            || schema_bridge::detect_freya_carrier(self).is_some_and(|c| c.has_linear_seed_stream)
        {
            return true;
        }
        false
    }
    /// Apply the title's documented declarative repair transactionally, preserving image length.
    pub fn fix(&self, bytes: &mut [u8], name: &str) -> Result<()> {
        self.fix_with_context(bytes, name, &DecodeContext::default())
    }
    pub fn fix_with_context(
        &self,
        bytes: &mut [u8],
        _name: &str,
        context: &DecodeContext,
    ) -> Result<()> {
        if bytes.len() > MAX_ITEMS {
            return Err(bad("save image size limit"));
        }
        self.require_primary_size(bytes.len())?;
        for data in context.tables.values().chain(context.images.values()) {
            if data.len() > MAX_ITEMS {
                return Err(bad("context image limit"));
            }
        }
        if !self.repair_supported() {
            return Err(bad("title provides no repair operation"));
        }
        match schema_bridge::repair_via_schema_strict(self, bytes, context) {
            Ok(()) => Ok(()),
            Err(strict_err) => {
                let report = schema_bridge::verify_via_schema(self, bytes, context)?;
                let is_blank = bytes.iter().all(|&b| b == 0x00) || bytes.iter().all(|&b| b == 0xFF);
                if report.ok
                    && report.outer_guards_ok
                    && report.inner_guards_ok
                    && report.issues.is_empty()
                    && report.checksums.is_empty()
                    && !is_blank
                {
                    Ok(())
                } else {
                    Err(strict_err)
                }
            }
        }
    }
    pub fn record<'a>(
        &self,
        bytes: &'a [u8],
        record: &str,
        start: usize,
        index: usize,
    ) -> Result<&'a [u8]> {
        let width = self
            .records
            .iter()
            .find(|(name, _)| name == record)
            .map(|(_, width)| *width)
            .ok_or_else(|| bad("unknown save record"))?;
        schema_bridge::read_record_slice(bytes, start, width, index)
    }

    /// Return this definition's structural schema migration tier.
    #[must_use]
    pub fn migration_tier(&self) -> schema_bridge::MigrationTier {
        schema_bridge::migration_tier(self)
    }

    /// Return `true` when this definition executes through `formatkit-schema`
    /// (all 193 bundled definitions across Tiers 1–8).
    #[must_use]
    pub fn is_schema_migrated(&self) -> bool {
        self.migration_tier().is_schema_migrated()
    }

    /// Compile this definition into a `formatkit-schema` [`formatkit_schema::SchemaDoc`].
    pub fn schema_doc(&self) -> Result<formatkit_schema::SchemaDoc> {
        schema_bridge::def_to_schema_doc(self)
    }

    /// Compile this definition into a `formatkit-schema` [`formatkit_schema::SchemaDoc`]
    /// filtered to fields matching `image_len`.
    pub fn schema_doc_for_len(&self, image_len: usize) -> Result<formatkit_schema::SchemaDoc> {
        schema_bridge::def_to_schema_doc_for_len(self, image_len)
    }

    /// Decode `bytes` through `formatkit-schema` using [`schema_bridge::WsSaveHooks`].
    pub fn decode_schema(&self, bytes: &[u8]) -> Result<formatkit_schema::DecodedDoc> {
        schema_bridge::decode_via_schema(self, bytes, &DecodeContext::default())
    }

    /// Decode `bytes` through `formatkit-schema` with an explicit [`DecodeContext`].
    pub fn decode_schema_with_context(
        &self,
        bytes: &[u8],
        context: &DecodeContext,
    ) -> Result<formatkit_schema::DecodedDoc> {
        schema_bridge::decode_via_schema(self, bytes, context)
    }

    /// Verify `bytes` through `formatkit-schema` using [`schema_bridge::WsSaveHooks`].
    pub fn verify_schema(&self, bytes: &[u8]) -> Result<formatkit_schema::VerificationReport> {
        schema_bridge::verify_via_schema(self, bytes, &DecodeContext::default())
    }

    /// Verify `bytes` through `formatkit-schema` with an explicit [`DecodeContext`].
    pub fn verify_schema_with_context(
        &self,
        bytes: &[u8],
        context: &DecodeContext,
    ) -> Result<formatkit_schema::VerificationReport> {
        schema_bridge::verify_via_schema(self, bytes, context)
    }

    /// Patch `bytes` transactionally through `formatkit-schema` (copy-group mirror
    /// sync, constraint enforcement, conditional checksum re-signing, and conservation).
    pub fn patch_schema(
        &self,
        bytes: &[u8],
        edits: &[formatkit_schema::FieldEdit],
    ) -> Result<Vec<u8>> {
        schema_bridge::patch_via_schema(self, bytes, edits, &DecodeContext::default())
    }

    /// Patch `bytes` transactionally through `formatkit-schema` with an explicit [`DecodeContext`].
    pub fn patch_schema_with_context(
        &self,
        bytes: &[u8],
        edits: &[formatkit_schema::FieldEdit],
        context: &DecodeContext,
    ) -> Result<Vec<u8>> {
        schema_bridge::patch_via_schema(self, bytes, edits, context)
    }

    /// Repair `bytes` through the schema-backed execution path, preserving image length.
    pub fn repair_schema(&self, bytes: &mut [u8], name: &str) -> Result<()> {
        self.require_primary_size(bytes.len())?;
        schema_bridge::repair_via_schema(self, bytes, name, &DecodeContext::default())
    }

    /// Repair `bytes` through the schema-backed execution path with an explicit [`DecodeContext`].
    pub fn repair_schema_with_context(
        &self,
        bytes: &mut [u8],
        name: &str,
        context: &DecodeContext,
    ) -> Result<()> {
        self.require_primary_size(bytes.len())?;
        schema_bridge::repair_via_schema(self, bytes, name, context)
    }
}
/// Normalize transport metadata; semantic keys, values, arrays and validity are exact.
pub fn normalize(value: &mut Json) {
    if let Json::Object(map) = value {
        map.remove("file");
    }
}

pub mod catalog;
mod detection;
pub mod schema_bridge;
pub use detection::ValidityEvidence;
