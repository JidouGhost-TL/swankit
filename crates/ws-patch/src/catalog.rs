//! Owner identity for explicit product catalog composition.
use crate::{bps::BpsPatch, Patch};
use formatkit_catalog::{
    Category, Confidence, DecoderRequirement, FormatCapabilities, FormatDescriptor, FormatId, Probe,
};

pub const IPS_ID: FormatId = FormatId::new("ws-patch-ips");
pub const BPS_ID: FormatId = FormatId::new("ws-patch-bps");

pub fn probe(bytes: &[u8]) -> bool {
    Patch::parse(bytes).is_ok()
}

pub fn probe_bps(bytes: &[u8]) -> bool {
    BpsPatch::parse(bytes).is_ok()
}

pub const IPS_FORMAT: FormatDescriptor = FormatDescriptor {
    id: IPS_ID,
    category: Category::Data,
    decoder: Some("ws-patch"),
    precedence: 100,
    probes: &[Probe::Structural {
        name: "ips-records",
        check: probe,
    }],
    extension_hints: &["ips"],
    requirement: DecoderRequirement::None,
    ambiguity_group: None,
    capabilities: FormatCapabilities {
        parse: true,
        decode: true,
        edit: true,
        write: true,
        round_trip: true,
        corpus: true,
        bindings: false,
        confidence: Confidence::CorpusBacked,
    },
};

pub const BPS_FORMAT: FormatDescriptor = FormatDescriptor {
    id: BPS_ID,
    category: Category::Data,
    decoder: Some("ws-patch"),
    precedence: 100,
    probes: &[Probe::Structural {
        name: "bps-records",
        check: probe_bps,
    }],
    extension_hints: &["bps"],
    requirement: DecoderRequirement::None,
    ambiguity_group: None,
    capabilities: FormatCapabilities {
        parse: true,
        decode: true,
        edit: true,
        write: true,
        round_trip: true,
        corpus: false,
        bindings: false,
        confidence: Confidence::ExactMagic,
    },
};
