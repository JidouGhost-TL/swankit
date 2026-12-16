//! Decide whether a loader can use the image without rewriting strict diagnostics.
use super::{bad, bytes_at, Format, Result};
use formatkit_schema::VerificationReport;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Signature {
    Text(String),
    Bytes(Vec<u8>),
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Record {
    Checksum(String),
    Signed {
        name: String,
        offset: usize,
        signature: Signature,
        #[serde(default)]
        field_shift: Option<usize>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fill {
    offset: usize,
    length: usize,
    value: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inactive {
    when: Vec<Fill>,
    fields: Vec<String>,
}

impl Record {
    fn usable(&self, format: &Format, bytes: &[u8], report: &VerificationReport) -> Result<bool> {
        let name = match self {
            Self::Checksum(name) | Self::Signed { name, .. } => name,
        };
        if name.is_empty() {
            return Err(bad("empty record checksum name"));
        }
        let mut present = true;
        if let Self::Signed {
            offset,
            signature,
            field_shift,
            ..
        } = self
        {
            let marker = match signature {
                Signature::Text(text) => text.as_bytes(),
                Signature::Bytes(data) => data.as_slice(),
            };
            if marker.is_empty() {
                return Err(bad("empty record signature"));
            }
            present = bytes_at(bytes, *offset, marker.len())? == marker;
            // Repeated slots share the first slot's constrained field layout.
            if let Some(shift) = field_shift {
                let shifted = bytes
                    .get(*shift..)
                    .ok_or_else(|| bad("invalid record offset"))?;
                for (index, field) in format.fields.iter().enumerate() {
                    if format.field_constraint(index).is_some() {
                        let value = field.read(shifted)?;
                        present &= format.validate_field_value(index, &value).is_ok();
                    }
                }
            }
        }
        Ok(present && report.checksums.iter().any(|c| c.ok && c.name == *name))
    }
}

pub(super) fn usable(format: &Format, bytes: &[u8], report: &VerificationReport) -> Result<bool> {
    let policy = &format.definition["validity"];
    if let Some(raw) = policy.get("required_header") {
        let header: Vec<u8> =
            serde_json::from_value(raw.clone()).map_err(|_| bad("invalid save header"))?;
        if header.is_empty() {
            return Err(bad("empty save header"));
        }
        if !bytes.starts_with(&header) {
            return Ok(false);
        }
    }
    let mut inactive = Vec::new();
    if let Some(raw) = policy.get("inactive_fields") {
        let groups: Vec<Inactive> =
            serde_json::from_value(raw.clone()).map_err(|_| bad("invalid inactive field rules"))?;
        for group in groups {
            if group.when.is_empty() || group.fields.is_empty() {
                return Err(bad("empty inactive field rule"));
            }
            let mut unused = true;
            for fill in group.when {
                if fill.length == 0 {
                    return Err(bad("empty inactive field condition"));
                }
                unused &= bytes_at(bytes, fill.offset, fill.length)?
                    .iter()
                    .all(|b| *b == fill.value);
            }
            if unused {
                inactive.extend(group.fields);
            }
        }
    }
    let records = policy.get("any_record_checksum");
    if let Some(raw) = records {
        let records: Vec<Record> =
            serde_json::from_value(raw.clone()).map_err(|_| bad("invalid record checksum list"))?;
        if records.is_empty() {
            return Err(bad("invalid record checksum list"));
        }
        let mut loaded = false;
        for record in records {
            loaded |= record.usable(format, bytes, report)?;
        }
        if !loaded {
            return Ok(false);
        }
    } else if inactive.is_empty() {
        return Ok(report.ok);
    }
    // A failed guard, hook or active field still vetoes recognition.
    Ok(report.outer_guards_ok
        && report.inner_guards_ok
        && report.issues.iter().all(|issue| {
            let Some(path) = issue.path.as_deref() else {
                return false;
            };
            match issue.category.as_str() {
                "bounds" => inactive.iter().any(|name| name == path),
                "checksum" if records.is_some() => {
                    report.checksums.iter().any(|c| !c.ok && path == c.name)
                }
                _ => false,
            }
        }))
}
