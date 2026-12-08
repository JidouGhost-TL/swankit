use serde_json::{json, Value};
use ws_saves::Format;

/// Build a synthetic `swankit-save-def/2` definition backed purely by declarative `schema_rules`.
pub fn schema_format(schema_rules: Value) -> Format {
    Format::from_json(&schema_definition(schema_rules).to_string()).unwrap()
}

pub fn schema_definition(schema_rules: Value) -> Value {
    json!({
        "schema": "swankit-save-def/2",
        "id": "synthetic",
        "implementation": "declarative",
        "media": [{"kind": "cartridge-eeprom", "sizes": [128]}],
        "fields": [
            {
                "name": "setting",
                "medium": "cart EEPROM",
                "offset": 1,
                "size": 1,
                "type": "unsigned",
                "encoding": "u8",
                "meaning": "setting",
                "confidence": "synthetic",
                "evidence": "synthetic"
            }
        ],
        "records": [],
        "blocks": [],
        "checksums": {},
        "primitives": {},
        "validity": {"policy": "schema", "exclude": []},
        "schema_rules": schema_rules,
    })
}
