//! Deterministic static discovery of standard SDK two-byte-cell sound-driver
//! link parameters directly from cartridge ROM bytes.
//!
//! Matches the 16-bit x86 instruction patterns of the standard SDK driver
//! (tick, cell fetch, play loop, and voice helpers) without any title-specific
//! tables or addresses. All bounds are checked before indexing.

use crate::drivers::sdk_driver::{MuteTail, SdkGlobals, SdkLink};
use formatkit_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// Jump-sizing variant of the standard cell fetcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchVariant {
    /// Near 16-bit relative jumps (`0xE9`).
    NearJumps,
    /// Short 8-bit relative jumps (`0xEB`).
    ShortJumps,
    /// Indirect 16-bit jump table (`JMP CS:[DI + table]`) for opcodes `0xA0..=0xFF`.
    JumpTable,
    /// Unclassified jump encoding.
    Unknown,
}

/// Table indexing layout inside each ROM1 (`OUT 0xC3`) sound bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BankTableMode {
    /// Each bank holds a flat array of 6-byte track entries starting at `table_offset`.
    TrackTable,
    /// Each bank holds a `u16` song pointer table at `table_offset`; each pointer targets
    /// one song's consecutive 6-byte track entries ending at the first track's sequence offset.
    PointerTable,
}

/// One 6-byte entry in a ROM1 (`OUT 0xC3`) bank directory table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankDirectoryEntry {
    pub threshold: u16,
    pub table_offset: u16,
    pub bank: u8,
}

/// Parsed ROM1 (`OUT 0xC3`) bank directory discovered from a banked SDK play routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankDirectory {
    pub dir_segment: u16,
    pub dir_offset: u16,
    pub mode: BankTableMode,
    pub entries: Vec<BankDirectoryEntry>,
}

/// Complete static discovery result for one standard SDK driver image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkDiscovery {
    pub segment_file_offset: usize,
    pub data_segment: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_data_segments: Vec<u16>,
    pub link: SdkLink,
    pub fetch_variant: FetchVariant,
    pub tick_offset: u16,
    pub fetch_offset: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_voice_offset: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_voice_offset: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bank_directory: Option<BankDirectory>,
    /// Optional offset in `ES:` of an indirect 4-byte `(track_count: u16, entries_ptr: u16)`
    /// song directory table (used when play indexes songs via `song * 4` instead of flat 6-byte tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_directory: Option<u16>,
    /// Resolved 64 KiB ROM file offset holding the `ES:` sequence bank when
    /// `data_segment < 0x4000` (banked ROM0 `0x2000` or ROM1 `0x3000`) and the
    /// track table resides in a different bank than `segment_file_offset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_bank_offset: Option<usize>,
}

impl SdkDiscovery {
    /// Resolve a 64 KiB `ES:` segment to its file offset. Uses the resolved
    /// banked window when `segment == self.data_segment` and
    /// `sequence_bank_offset` is present, resolves linear segments (`>= 0x4000`),
    /// and otherwise falls back to `segment_file_offset`.
    pub fn segment_offset_for(&self, rom_len: usize, segment: u16) -> usize {
        if segment == self.data_segment {
            if let Some(bank_off) = self.sequence_bank_offset {
                if bank_off < rom_len {
                    return bank_off;
                }
            }
        }
        if segment >= 0x4000 {
            let tail = (0x10000usize - usize::from(segment)) << 4;
            if let Some(cand) = rom_len.checked_sub(tail) {
                if cand < rom_len {
                    return cand;
                }
            }
        }
        self.segment_file_offset
    }

    /// File offset of the primary 64 KiB `ES:` segment holding `track_table`
    /// and sequence cells.
    pub fn sequence_segment_offset(&self, rom_len: usize) -> usize {
        self.segment_offset_for(rom_len, self.data_segment)
    }

    /// All discovered sequence data segments (primary first, followed by any
    /// additional RAM-indirect banks).
    pub fn all_sequence_segments(&self) -> Vec<u16> {
        let mut segs = Vec::with_capacity(1 + self.extra_data_segments.len());
        segs.push(self.data_segment);
        for &seg in &self.extra_data_segments {
            if !segs.contains(&seg) {
                segs.push(seg);
            }
        }
        segs
    }
}

/// Byte pattern element for 16-bit x86 machine-code matching.
#[derive(Clone, Copy)]
enum Pat {
    Lit(u8),
    Any,
}

use Pat::{Any, Lit};

fn find_pattern(haystack: &[u8], pattern: &[Pat]) -> Option<usize> {
    if pattern.is_empty() || haystack.len() < pattern.len() {
        return None;
    }
    'outer: for start in 0..=haystack.len() - pattern.len() {
        for (i, &p) in pattern.iter().enumerate() {
            if let Lit(b) = p {
                if haystack[start + i] != b {
                    continue 'outer;
                }
            }
        }
        return Some(start);
    }
    None
}

fn find_all_patterns(haystack: &[u8], pattern: &[Pat], limit: usize) -> Vec<usize> {
    let mut matches = Vec::new();
    if pattern.is_empty() || haystack.len() < pattern.len() || limit == 0 {
        return matches;
    }
    let mut offset = 0usize;
    while offset + pattern.len() <= haystack.len() && matches.len() < limit {
        let Some(rel) = find_pattern(&haystack[offset..], pattern) else {
            break;
        };
        let pos = offset + rel;
        matches.push(pos);
        offset = pos + 1;
    }
    matches
}

fn read_u16(buf: &[u8], at: usize) -> Option<u16> {
    let bytes = buf.get(at..at + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Locate a standard SDK two-byte-cell sound driver in `rom` and extract its
/// linked RAM/table offsets and segment file base.
pub fn discover_sdk_link(rom: &[u8]) -> Result<SdkDiscovery> {
    // Standard cell-fetch prologue:
    //   MOV BX, [SI]       ; 8B 1C
    //   SHL BX, 1          ; D1 E3
    //   ADD BX, [SI+3]     ; 03 5C 03
    //   MOV AX, <es_seg>   ; B8 lo hi
    //   MOV ES, AX         ; 8E C0
    //   INC WORD [SI]      ; FF 04
    //   MOV AL, ES:[BX]    ; 26 8A 07
    //   INC BX             ; 43
    const FETCH_PAT: &[Pat] = &[
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x43),
    ];

    // Variant with XOR AX, AX (33 C0) before INC WORD [SI]:
    const FETCH_PAT_XOR: &[Pat] = &[
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x33),
        Lit(0xc0),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x43),
    ];

    // Variant with ROM1 bank switch (MOV AL,[SI+5]; OUT 0C3h,AL) before INC WORD [SI]:
    const FETCH_PAT_C3: &[Pat] = &[
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x05),
        Lit(0xe6),
        Lit(0xc3),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x43),
    ];

    // Variant with per-slot ES loaded from [SI+2Ah]:
    //   MOV BX,[SI]; SHL BX,1; ADD BX,[SI+3]; MOV AX,[SI+2Ah]; MOV ES,AX; INC WORD [SI]; MOV AL,ES:[BX]; INC BX
    const FETCH_PAT_SLOT_ES: &[Pat] = &[
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0x8b),
        Lit(0x44),
        Lit(0x2a),
        Lit(0x8e),
        Lit(0xc0),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x43),
    ];

    // Variant with RAM-indirect ES loaded from [ram_addr]:
    //   MOV BX,[SI]; SHL BX,1; ADD BX,[SI+3]; MOV AX,[ram]; MOV ES,AX; INC WORD [SI]; MOV AL,ES:[BX]; INC BX
    const FETCH_PAT_RAM_ES: &[Pat] = &[
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0xa1),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x43),
    ];

    // Variant with ES hoisted before BX computation and 16-bit cell-word fetch:
    //   MOV AX,<es_seg>; MOV ES,AX; MOV BX,[SI]; SHL BX,1; ADD BX,[SI+3]; INC WORD [SI]; MOV AX,ES:[BX]; ADD BX,2
    const FETCH_PAT_WORD: &[Pat] = &[
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x8b),
        Lit(0x1c),
        Lit(0xd1),
        Lit(0xe3),
        Lit(0x03),
        Lit(0x5c),
        Lit(0x03),
        Lit(0xff),
        Lit(0x04),
        Lit(0x26),
        Lit(0x8b),
        Lit(0x07),
        Lit(0x83),
        Lit(0xc3),
        Lit(0x02),
    ];

    // Variant using SS: for RAM slots/globals and CS:[BP] for sequence cells:
    //   MOV BP,SS:[SI]; SHL BP,1; ADD BP,SS:[SI+3]; INC WORD SS:[SI]; MOV AL,CS:[BP]; INC BP
    const FETCH_PAT_SS_CS: &[Pat] = &[
        Lit(0x36),
        Lit(0x8b),
        Lit(0x2c),
        Lit(0xd1),
        Lit(0xe5),
        Lit(0x36),
        Lit(0x03),
        Lit(0x6c),
        Lit(0x03),
        Lit(0x36),
        Lit(0xff),
        Lit(0x04),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x46),
        Lit(0x00),
        Lit(0x45),
    ];

    let mut candidates: Vec<(usize, usize, FetchKind)> = Vec::new();
    for pos in find_all_patterns(rom, FETCH_PAT, 16) {
        candidates.push((pos, FETCH_PAT.len(), FetchKind::Immediate));
    }
    for pos in find_all_patterns(rom, FETCH_PAT_XOR, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            candidates.push((pos, FETCH_PAT_XOR.len(), FetchKind::Immediate));
        }
    }
    for pos in find_all_patterns(rom, FETCH_PAT_C3, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            candidates.push((pos, FETCH_PAT_C3.len(), FetchKind::BankedRom1));
        }
    }
    for pos in find_all_patterns(rom, FETCH_PAT_SLOT_ES, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            candidates.push((pos, FETCH_PAT_SLOT_ES.len(), FetchKind::SlotEs));
        }
    }
    for pos in find_all_patterns(rom, FETCH_PAT_RAM_ES, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            if let Some(ram_addr) = read_u16(rom, pos + 8) {
                candidates.push((pos, FETCH_PAT_RAM_ES.len(), FetchKind::RamEs(ram_addr)));
            }
        }
    }
    for pos in find_all_patterns(rom, FETCH_PAT_WORD, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            candidates.push((pos, FETCH_PAT_WORD.len(), FetchKind::WordFetch));
        }
    }
    for pos in find_all_patterns(rom, FETCH_PAT_SS_CS, 16) {
        if !candidates.iter().any(|&(p, _, _)| p == pos) && candidates.len() < 16 {
            candidates.push((pos, FETCH_PAT_SS_CS.len(), FetchKind::SsCs));
        }
    }
    if candidates.is_empty() {
        return Err(Error::Unsupported(
            "no standard SDK sound fetcher found in ROM".into(),
        ));
    }

    let mut best: Option<(usize, bool, SdkDiscovery)> = None;
    let mut last_err: Option<Error> = None;
    for (fetch_file, fetch_pat_len, fetch_kind) in candidates {
        match discover_sdk_link_at(rom, fetch_file, fetch_pat_len, fetch_kind) {
            Ok(disc) => {
                let seq_off = disc.sequence_segment_offset(rom.len());
                let track_count = if let Some(dir) = &disc.bank_directory {
                    dir.entries.len()
                } else {
                    let mut seen = Vec::new();
                    let mut total = 0usize;
                    for seg in disc.all_sequence_segments() {
                        let off = disc.segment_offset_for(rom.len(), seg);
                        if seen.contains(&off) {
                            continue;
                        }
                        seen.push(off);
                        let seq_seg = rom
                            .get(off..off.saturating_add(0x10000).min(rom.len()))
                            .unwrap_or(&[]);
                        total = total.saturating_add(count_valid_track_entries(
                            seq_seg,
                            disc.link.track_table,
                            disc.link.slot_stride,
                        ));
                    }
                    total
                };
                let aligned = disc.segment_file_offset == seq_off;
                let replace = match &best {
                    None => true,
                    Some((best_count, best_aligned, _)) => {
                        (track_count, aligned) > (*best_count, *best_aligned)
                    }
                };
                if replace {
                    best = Some((track_count, aligned, disc));
                }
            }
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }

    if let Some((_, _, disc)) = best {
        Ok(disc)
    } else {
        Err(last_err.unwrap_or_else(|| {
            Error::Unsupported("no standard SDK sound fetcher found in ROM".into())
        }))
    }
}

#[derive(Clone, Copy)]
enum FetchKind {
    Immediate,
    BankedRom1,
    SlotEs,
    RamEs(u16),
    WordFetch,
    SsCs,
}

fn discover_sdk_ss_cs_at(rom: &[u8], fetch_file: usize) -> Result<SdkDiscovery> {
    let segment_file_offset = fetch_file & !0xffff;
    let seg_end = segment_file_offset.saturating_add(0x10000).min(rom.len());
    let seg = &rom[segment_file_offset..seg_end];
    let fetch_off = fetch_file - segment_file_offset;
    let tail = rom.len().saturating_sub(segment_file_offset);
    let data_segment = if (0x10000..=0xc0000).contains(&tail) {
        (0x10000usize - (tail >> 4)) as u16
    } else {
        0xf000
    };

    // Tick head: IN AL,91h; CMP AL,SS:[route]; JE +rel; MOV SS:[route],AL; TEST AL,80h
    const SS_TICK_HEAD: &[Pat] = &[
        Lit(0xe4),
        Lit(0x91),
        Lit(0x36),
        Lit(0x3a),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0x36),
        Lit(0xa2),
        Any,
        Any,
        Lit(0xa8),
        Lit(0x80),
    ];
    // Tick scan: MOV AL,SS:[first]; MOV SS:[trk],AL; MOV BYTE SS:[taken],0; INC BYTE SS:[phase]; MOV SI,slots
    const SS_TICK_SCAN: &[Pat] = &[
        Lit(0x36),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x36),
        Lit(0xa2),
        Any,
        Any,
        Lit(0x36),
        Lit(0xc6),
        Lit(0x06),
        Any,
        Any,
        Lit(0x00),
        Lit(0x36),
        Lit(0xfe),
        Lit(0x06),
        Any,
        Any,
        Lit(0xbe),
        Any,
        Any,
    ];
    let tick_scan_off = find_pattern(seg, SS_TICK_SCAN)
        .ok_or_else(|| Error::Unsupported("SS: SDK tick scan sequence not found".into()))?;
    let first_track = read_u16(seg, tick_scan_off + 2).unwrap();
    let track_index = read_u16(seg, tick_scan_off + 6).unwrap();
    let taken_mask = read_u16(seg, tick_scan_off + 11).unwrap();
    let phase_counter = read_u16(seg, tick_scan_off + 17).unwrap();
    let slots = read_u16(seg, tick_scan_off + 20).unwrap();

    let (tick_off, route_last) = match find_pattern(seg, SS_TICK_HEAD) {
        Some(pos) if pos < tick_scan_off && tick_scan_off - pos < 64 => {
            (pos, read_u16(seg, pos + 5).unwrap())
        }
        _ => (tick_scan_off, 0),
    };

    let tick_end = seg
        .len()
        .min(fetch_off.max(tick_scan_off.saturating_add(0x400)));
    let tick_win = &seg[tick_scan_off..tick_end];

    // Channel index & bits: MOV CL,SS:[SI+2]; AND CL,3; MOV SS:[ch_idx],CL; INC CL; MOV AL,88h; ROL AL,1; DEC CL; JNE -6; MOV SS:[ch_bits],AL
    const SS_CH_PAT: &[Pat] = &[
        Lit(0x36),
        Lit(0x8a),
        Lit(0x4c),
        Lit(0x02),
        Lit(0x80),
        Lit(0xe1),
        Lit(0x03),
        Lit(0x36),
        Lit(0x88),
        Lit(0x0e),
        Any,
        Any,
        Lit(0xfe),
        Lit(0xc1),
        Lit(0xb0),
        Lit(0x88),
        Lit(0xd0),
        Lit(0xc0),
        Lit(0xfe),
        Lit(0xc9),
        Lit(0x75),
        Lit(0xfa),
        Lit(0x36),
        Lit(0xa2),
        Any,
        Any,
    ];
    let ch_pos = find_pattern(tick_win, SS_CH_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK channel-index pattern not found".into()))?;
    let channel_index = read_u16(tick_win, ch_pos + 10).unwrap();
    let channel_bits = read_u16(tick_win, ch_pos + 24).unwrap();

    // Vibrato: MOV BP,<vib>; ADD BP,AX; MOV DX,SS:[SI+10h]; MOV AL,CS:[BP]; CBW; ADD AX,DX; MOV DX,80h
    const SS_VIB_PAT: &[Pat] = &[
        Lit(0xbd),
        Any,
        Any,
        Lit(0x03),
        Lit(0xe8),
        Lit(0x36),
        Lit(0x8b),
        Lit(0x54),
        Lit(0x10),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x46),
        Lit(0x00),
        Lit(0x98),
        Lit(0x03),
        Lit(0xc2),
        Lit(0xba),
        Lit(0x80),
        Lit(0x00),
    ];
    let vib_pos = find_pattern(tick_win, SS_VIB_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK vibrato-table pattern not found".into()))?;
    let vibrato_table = read_u16(tick_win, vib_pos + 1).unwrap();

    // Envelope: MOV DI,<groups>; SUB DI,10h; ADD DI,AX; MOV AH,SS:[SI+8]; MOV AL,CS:[DI]; AND AL,F0h; OR AL,AH; MOV DI,<vols>; XOR AH,AH; ADD DI,AX; MOV AL,CS:[DI]
    const SS_ENV_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x36),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
    ];
    let env_pos = find_pattern(tick_win, SS_ENV_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK envelope-table pattern not found".into()))?;
    let envelope_groups = read_u16(tick_win, env_pos + 1).unwrap();
    let envelope_volumes = read_u16(tick_win, env_pos + 20).unwrap();

    // Slot stride: ADD SI,<stride>; INC BYTE SS:[track_index]; CMP BYTE SS:[track_index],8
    let ti = track_index.to_le_bytes();
    let ss_stride_pat = [
        Lit(0x83),
        Lit(0xc6),
        Any,
        Lit(0x36),
        Lit(0xfe),
        Lit(0x06),
        Lit(ti[0]),
        Lit(ti[1]),
        Lit(0x36),
        Lit(0x80),
        Lit(0x3e),
        Lit(ti[0]),
        Lit(ti[1]),
        Lit(0x08),
    ];
    let stride_pos = find_pattern(tick_win, &ss_stride_pat)
        .ok_or_else(|| Error::Unsupported("SS: SDK slot-stride pattern not found".into()))?;
    let slot_stride = u16::from(tick_win[stride_pos + 2]);
    if slot_stride == 0 {
        return Err(Error::Malformed(
            "discovered SS: SDK slot_stride is zero".into(),
        ));
    }

    // Control merge + deferred apply (with or without voice_active OR):
    const SS_CTRL_PAT_VOICE: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x36),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0x36),
        Lit(0x80),
        Lit(0x3e),
        Any,
        Any,
        Lit(0x00),
        Lit(0x74),
        Any,
        Lit(0x0c),
        Lit(0x22),
        Lit(0xe6),
        Lit(0x90),
        Lit(0x36),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x36),
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbd),
        Any,
        Any,
        Lit(0x36),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    const SS_CTRL_PAT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x36),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xe6),
        Lit(0x90),
        Lit(0x36),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x36),
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbd),
        Any,
        Any,
        Lit(0x36),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    let (
        control_shadow,
        voice_active_ctrl,
        expired_mask,
        deferred_mask,
        deferred_target,
        deferred_value,
        merge_voice_active,
    ) = if let Some(ctrl_pos) = find_pattern(tick_win, SS_CTRL_PAT_VOICE) {
        (
            read_u16(tick_win, ctrl_pos + 5).unwrap(),
            Some(read_u16(tick_win, ctrl_pos + 15).unwrap()),
            read_u16(tick_win, ctrl_pos + 26).unwrap(),
            read_u16(tick_win, ctrl_pos + 31).unwrap(),
            read_u16(tick_win, ctrl_pos + 36).unwrap(),
            read_u16(tick_win, ctrl_pos + 41).unwrap(),
            true,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, SS_CTRL_PAT) {
        (
            read_u16(tick_win, ctrl_pos + 5).unwrap(),
            None,
            read_u16(tick_win, ctrl_pos + 16).unwrap(),
            read_u16(tick_win, ctrl_pos + 21).unwrap(),
            read_u16(tick_win, ctrl_pos + 26).unwrap(),
            read_u16(tick_win, ctrl_pos + 31).unwrap(),
            false,
        )
    } else {
        return Err(Error::Unsupported(
            "SS: SDK control-merge pattern not found".into(),
        ));
    };

    // Voice active guard: CMP BYTE SS:[ch_idx],1; JNE +8; TEST BYTE SS:[voice_active],0FFh
    let ci = channel_index.to_le_bytes();
    let ss_va_pat = [
        Lit(0x36),
        Lit(0x80),
        Lit(0x3e),
        Lit(ci[0]),
        Lit(ci[1]),
        Lit(0x01),
        Lit(0x75),
        Lit(0x08),
        Lit(0x36),
        Lit(0xf6),
        Lit(0x06),
        Any,
        Any,
        Lit(0xff),
    ];
    let voice_active = voice_active_ctrl
        .or_else(|| find_pattern(tick_win, &ss_va_pat).and_then(|p| read_u16(tick_win, p + 11)))
        .unwrap_or(0);

    let prefix_start = fetch_off.saturating_sub(0x200);
    let prefix = &seg[prefix_start..fetch_off];

    // Pitch table: XOR AH,AH; MOV BP,<pitch>; ADD BP,AX; MOV BP,CS:[BP]
    const SS_PITCH_PAT: &[Pat] = &[
        Lit(0x32),
        Lit(0xe4),
        Lit(0xbd),
        Any,
        Any,
        Lit(0x03),
        Lit(0xe8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x6e),
        Lit(0x00),
    ];
    let pitch_pos = find_pattern(prefix, SS_PITCH_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK pitch-table reference not found".into()))?;
    let pitch_table = read_u16(prefix, pitch_pos + 3).unwrap();

    // Wave shadow, wave bank, wave RAM:
    const SS_WAVE_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x36),
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x36),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x25),
        Lit(0x36),
        Lit(0x3a),
        Lit(0x05),
        Lit(0x74),
        Any,
        Lit(0x36),
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    let wave_pos = find_pattern(prefix, SS_WAVE_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK wave-copy pattern not found".into()))?;
    let wave_shadow = read_u16(prefix, wave_pos + 1).unwrap();
    let wave_bank = read_u16(prefix, wave_pos + 28).unwrap();
    let wave_ram = read_u16(prefix, wave_pos + 35).unwrap();

    // Sweep table: OUT 8Dh,AL; MOV AL,AH; AND AX,0Fh; DEC AX; MOV SI,<sweep>; ADD SI,AX; MOV AL,CS:[SI]; OUT 8Ch,AL
    const SS_SWEEP_PAT: &[Pat] = &[
        Lit(0xe6),
        Lit(0x8d),
        Lit(0x8a),
        Lit(0xc4),
        Lit(0x25),
        Lit(0x0f),
        Lit(0x00),
        Lit(0x48),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf0),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x04),
        Lit(0xe6),
        Lit(0x8c),
    ];
    let sweep_pos = find_pattern(prefix, SS_SWEEP_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK sweep-table pattern not found".into()))?;
    let sweep_table = read_u16(prefix, sweep_pos + 9).unwrap();

    // Play loop: PUSH CX; MOV SS:[play_index],AX; MOV DI,<track_table>; SHL AX,1; MOV CX,AX; SHL AX,1; ADD AX,CX; ADD DI,AX
    const SS_PLAY_PAT: &[Pat] = &[
        Lit(0x51),
        Lit(0x36),
        Lit(0xa3),
        Any,
        Any,
        Lit(0xbf),
        Any,
        Any,
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x8b),
        Lit(0xc8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xc1),
        Lit(0x03),
        Lit(0xf8),
    ];
    let play_pos = find_pattern(seg, SS_PLAY_PAT)
        .ok_or_else(|| Error::Unsupported("SS: SDK play-loop pattern not found".into()))?;
    let play_index = read_u16(seg, play_pos + 3).unwrap();
    let track_table = read_u16(seg, play_pos + 6).unwrap();

    Ok(SdkDiscovery {
        segment_file_offset,
        data_segment,
        extra_data_segments: Vec::new(),
        link: SdkLink {
            slots,
            slot_stride,
            globals: SdkGlobals {
                taken_mask,
                control_shadow,
                channel_index,
                channel_bits,
                phase_counter,
                track_index,
                deferred_mask,
                deferred_value,
                expired_mask,
                first_track,
                route_last,
                voice_active,
                play_index,
            },
            wave_shadow,
            wave_ram,
            deferred_target,
            pitch_table,
            wave_bank,
            envelope_groups,
            envelope_volumes,
            vibrato_table,
            sweep_table,
            track_table,
            voice_state: 0,
            voice_table: None,
            envelope_group_table: None,
            extended_opcodes: false,
            branch_selector: None,
            inline_sweep: false,
            merge_voice_active,
            wave_index_unshifted: false,
            packed_envelope_volumes: false,
            mute_tail: MuteTail::LivePointer,
        },
        fetch_variant: FetchVariant::NearJumps,
        tick_offset: tick_off as u16,
        fetch_offset: fetch_off as u16,
        clear_voice_offset: None,
        start_voice_offset: None,
        bank_directory: None,
        song_directory: None,
        sequence_bank_offset: None,
    })
}

fn discover_sdk_link_at(
    rom: &[u8],
    fetch_file: usize,
    fetch_pat_len: usize,
    fetch_kind: FetchKind,
) -> Result<SdkDiscovery> {
    if matches!(fetch_kind, FetchKind::SsCs) {
        return discover_sdk_ss_cs_at(rom, fetch_file);
    }
    let banked_rom1 = matches!(fetch_kind, FetchKind::BankedRom1);

    // Wave-copy ES load preceding fetch: SHL AL,4; ADD DI,AX; MOV AX,<seg>; MOV ES,AX; MOV CX,8
    const WAVE_COPY_SEG_PAT: &[Pat] = &[
        Lit(0xc0),
        Lit(0xe0),
        Lit(0x04),
        Lit(0x03),
        Lit(0xf8),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0xb9),
        Lit(0x08),
        Lit(0x00),
    ];

    let recover_code_seg = || -> Option<u16> {
        let start = fetch_file.saturating_sub(0x200);
        let win = rom.get(start..fetch_file)?;
        let pos = find_pattern(win, WAVE_COPY_SEG_PAT)?;
        read_u16(win, pos + 6)
    };

    let (code_segment, mut data_segment, mut extra_data_segments) = match fetch_kind {
        FetchKind::Immediate | FetchKind::BankedRom1 => {
            let seg = read_u16(rom, fetch_file + 8)
                .ok_or_else(|| Error::Malformed("truncated SDK fetch ES immediate".into()))?;
            (seg, seg, Vec::new())
        }
        FetchKind::WordFetch => {
            let seg = read_u16(rom, fetch_file + 1)
                .ok_or_else(|| Error::Malformed("truncated SDK word-fetch ES immediate".into()))?;
            (seg, seg, Vec::new())
        }
        FetchKind::SlotEs => {
            let seg = recover_code_seg().unwrap_or_else(|| {
                let tail = rom.len().saturating_sub(fetch_file & !0xffff);
                if tail <= 0xc0000 {
                    (0x10000usize - (tail >> 4)) as u16
                } else {
                    0xf000
                }
            });
            (seg, seg, Vec::new())
        }
        FetchKind::RamEs(ram_addr) => {
            let code_seg = recover_code_seg().unwrap_or(0xf000);
            let assigned = find_ram_word_assignments(rom, ram_addr);
            if let Some((&first, rest)) = assigned.split_first() {
                (code_seg, first, rest.to_vec())
            } else {
                (code_seg, code_seg, Vec::new())
            }
        }
        FetchKind::SsCs => unreachable!(),
    };

    let segment_file_offset = compute_segment_offset(rom.len(), fetch_file, code_segment);
    let seg_end = segment_file_offset.saturating_add(0x10000).min(rom.len());
    let seg = &rom[segment_file_offset..seg_end];
    let fetch_off = fetch_file - segment_file_offset;

    // Tick output-route head (standard or masked-bits form):
    //   IN AL, 91h         ; E4 91
    //   CMP AL, [route]    ; 3A 06 lo hi
    //   JE +rel8           ; 74 ??
    //   MOV [route], AL    ; A2 lo hi
    //   [AND AL, 0F6h]     ; (optional: 24 F6)
    //   TEST AL, 80h       ; A8 80
    const TICK_HEAD_PAT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x91),
        Lit(0x3a),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xa2),
        Any,
        Any,
        Lit(0xa8),
        Lit(0x80),
    ];
    const TICK_HEAD_PAT_MASKED: &[Pat] = &[
        Lit(0xe4),
        Lit(0x91),
        Lit(0x3a),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xa2),
        Any,
        Any,
        Lit(0x24),
        Lit(0xf6),
        Lit(0xa8),
        Lit(0x80),
    ];

    // Tick track-scan setup (three compiler/assembler forms):
    // Form A: MOV AL,[first]; MOV [trk],AL; MOV BYTE [taken],0; INC BYTE [phase]; MOV SI,slots
    const TICK_SCAN_A: &[Pat] = &[
        Lit(0xa0),
        Any,
        Any,
        Lit(0xa2),
        Any,
        Any,
        Lit(0xc6),
        Lit(0x06),
        Any,
        Any,
        Lit(0x00),
        Lit(0xfe),
        Lit(0x06),
        Any,
        Any,
        Lit(0xbe),
        Any,
        Any,
    ];
    // Form B: MOV AL,[first]; MOV [trk],AL; XOR AX,AX; MOV [taken],AL; INC BYTE [phase]; MOV SI,slots
    const TICK_SCAN_B: &[Pat] = &[
        Lit(0xa0),
        Any,
        Any,
        Lit(0xa2),
        Any,
        Any,
        Lit(0x33),
        Lit(0xc0),
        Lit(0xa2),
        Any,
        Any,
        Lit(0xfe),
        Lit(0x06),
        Any,
        Any,
        Lit(0xbe),
        Any,
        Any,
    ];
    // Form C: MOV BYTE [trk],0; MOV AL,[first]; MOV [taken],AL; INC BYTE [phase]; MOV SI,slots
    const TICK_SCAN_C: &[Pat] = &[
        Lit(0xc6),
        Lit(0x06),
        Any,
        Any,
        Lit(0x00),
        Lit(0xa0),
        Any,
        Any,
        Lit(0xa2),
        Any,
        Any,
        Lit(0xfe),
        Lit(0x06),
        Any,
        Any,
        Lit(0xbe),
        Any,
        Any,
    ];

    let (tick_scan_off, first_track, track_index, taken_mask, phase_counter, slots) =
        if let Some(pos) = find_pattern(seg, TICK_SCAN_A) {
            (
                pos,
                read_u16(seg, pos + 1).unwrap(),
                read_u16(seg, pos + 4).unwrap(),
                read_u16(seg, pos + 8).unwrap(),
                read_u16(seg, pos + 13).unwrap(),
                read_u16(seg, pos + 16).unwrap(),
            )
        } else if let Some(pos) = find_pattern(seg, TICK_SCAN_B) {
            (
                pos,
                read_u16(seg, pos + 1).unwrap(),
                read_u16(seg, pos + 4).unwrap(),
                read_u16(seg, pos + 9).unwrap(),
                read_u16(seg, pos + 13).unwrap(),
                read_u16(seg, pos + 16).unwrap(),
            )
        } else if let Some(pos) = find_pattern(seg, TICK_SCAN_C) {
            (
                pos,
                read_u16(seg, pos + 6).unwrap(),
                read_u16(seg, pos + 2).unwrap(),
                read_u16(seg, pos + 9).unwrap(),
                read_u16(seg, pos + 13).unwrap(),
                read_u16(seg, pos + 16).unwrap(),
            )
        } else {
            return Err(Error::Unsupported(
                "standard SDK tick scan sequence not found".into(),
            ));
        };

    let (tick_off, route_last) = match find_pattern(seg, TICK_HEAD_PAT)
        .or_else(|| find_pattern(seg, TICK_HEAD_PAT_MASKED))
    {
        Some(pos) if pos < tick_scan_off && tick_scan_off - pos < 64 => {
            (pos, read_u16(seg, pos + 4).unwrap())
        }
        other => {
            // Some builds factor the output-route check into a near helper called
            // immediately before tick_scan (`CALL rel16` = E8 lo hi, 16-bit IP wrap),
            // or place it in a separate routine in the same segment (banked ROM1 builds).
            let factored = if tick_scan_off >= 3 && seg[tick_scan_off - 3] == 0xe8 {
                let rel = read_u16(seg, tick_scan_off - 2).unwrap();
                let target = usize::from((tick_scan_off as u16).wrapping_add(rel));
                seg.get(target..seg.len().min(target.saturating_add(32)))
                    .and_then(|win| {
                        let pos = find_pattern(win, TICK_HEAD_PAT)
                            .or_else(|| find_pattern(win, TICK_HEAD_PAT_MASKED))?;
                        Some((tick_scan_off - 3, read_u16(win, pos + 4)?))
                    })
            } else if banked_rom1 {
                other.and_then(|pos| Some((tick_scan_off, read_u16(seg, pos + 4)?)))
            } else if tick_scan_off >= 2
                && seg[tick_scan_off - 2] == 0x60
                && seg[tick_scan_off - 1] == 0x06
            {
                // Some SDK builds omit the inline IN 0x91 headphone-route check in tick
                // and enter tick_scan directly after `PUSHA; PUSH ES` (60 06).
                Some((tick_scan_off - 2, 0))
            } else {
                None
            };
            factored.ok_or_else(|| {
                Error::Unsupported("standard SDK tick output-route header not found".into())
            })?
        }
    };

    let tick_end = seg
        .len()
        .min(fetch_off.max(tick_scan_off.saturating_add(0x800)));
    let tick_win = &seg[tick_scan_off..tick_end];

    // Channel index & channel bits (ROL loop or SHL AL, CL):
    const CH_PAT: &[Pat] = &[
        Lit(0x8a),
        Lit(0x4c),
        Lit(0x02),
        Lit(0x80),
        Lit(0xe1),
        Lit(0x03),
        Lit(0x88),
        Lit(0x0e),
        Any,
        Any,
        Lit(0xfe),
        Lit(0xc1),
        Lit(0xb0),
        Lit(0x88),
        Lit(0xd0),
        Lit(0xc0),
        Lit(0xfe),
        Lit(0xc9),
        Lit(0x75),
        Lit(0xfa),
        Lit(0xa2),
        Any,
        Any,
    ];
    // 186-optimized shift form:
    //   MOV CL,[SI+2]; AND CL,3; MOV [ch_idx],CL; MOV AL,11h; SHL AL,CL; MOV [ch_bits],AL
    const CH_PAT_SHL: &[Pat] = &[
        Lit(0x8a),
        Lit(0x4c),
        Lit(0x02),
        Lit(0x80),
        Lit(0xe1),
        Lit(0x03),
        Lit(0x88),
        Lit(0x0e),
        Any,
        Any,
        Lit(0xb0),
        Lit(0x11),
        Lit(0xd2),
        Lit(0xe0),
        Lit(0xa2),
        Any,
        Any,
    ];
    // Split ROL form (per-channel guard inserted between channel_index store and ROL loop):
    const CH_PAT_HEAD: &[Pat] = &[
        Lit(0x8a),
        Lit(0x4c),
        Lit(0x02),
        Lit(0x80),
        Lit(0xe1),
        Lit(0x03),
        Lit(0x88),
        Lit(0x0e),
        Any,
        Any,
    ];
    const CH_PAT_ROL_TAIL: &[Pat] = &[
        Lit(0xfe),
        Lit(0xc1),
        Lit(0xb0),
        Lit(0x88),
        Lit(0xd0),
        Lit(0xc0),
        Lit(0xfe),
        Lit(0xc9),
        Lit(0x75),
        Lit(0xfa),
        Lit(0xa2),
        Any,
        Any,
    ];
    let (channel_index, channel_bits) = if let Some(ch_pos) = find_pattern(tick_win, CH_PAT) {
        (
            read_u16(tick_win, ch_pos + 8).unwrap(),
            read_u16(tick_win, ch_pos + 21).unwrap(),
        )
    } else if let Some(ch_pos) = find_pattern(tick_win, CH_PAT_SHL) {
        (
            read_u16(tick_win, ch_pos + 8).unwrap(),
            read_u16(tick_win, ch_pos + 15).unwrap(),
        )
    } else if let Some(ch_pos) = find_pattern(tick_win, CH_PAT_HEAD) {
        let tail_start = ch_pos + CH_PAT_HEAD.len();
        let tail_end = tick_win.len().min(tail_start.saturating_add(48));
        if let Some(rel) = find_pattern(&tick_win[tail_start..tail_end], CH_PAT_ROL_TAIL) {
            (
                read_u16(tick_win, ch_pos + 8).unwrap(),
                read_u16(tick_win, tail_start + rel + 11).unwrap(),
            )
        } else {
            return Err(Error::Unsupported(
                "SDK channel-index pattern not found".into(),
            ));
        }
    } else {
        return Err(Error::Unsupported(
            "SDK channel-index pattern not found".into(),
        ));
    };
    if track_index == channel_index {
        return Err(Error::Malformed(
            "SDK track_index aliases channel_index".into(),
        ));
    }

    // Vibrato table (base+add or CS:[BX+disp16] form):
    const VIB_PAT: &[Pat] = &[
        Lit(0xbb),
        Any,
        Any,
        Lit(0x03),
        Lit(0xd8),
        Lit(0x8b),
        Lit(0x54),
        Lit(0x10),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x98),
        Lit(0x03),
        Lit(0xc2),
        Lit(0xba),
        Lit(0x80),
        Lit(0x00),
    ];
    const VIB_PAT_DISP: &[Pat] = &[
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x87),
        Any,
        Any,
        Lit(0x98),
        Lit(0x03),
        Lit(0x44),
        Lit(0x10),
        Lit(0xba),
        Lit(0x80),
        Lit(0x00),
    ];
    // Pre-loaded DX form (`MOV DX,[SI+10h]` hoisted before vibrato check):
    //   MOV BX,<vib>; ADD BX,AX; MOV AL,CS:[BX]; CBW; ADD DX,AX; MOV AX,DX; MOV DX,80h
    const VIB_PAT_DX: &[Pat] = &[
        Lit(0xbb),
        Any,
        Any,
        Lit(0x03),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x07),
        Lit(0x98),
        Lit(0x03),
        Lit(0xd0),
        Lit(0x8b),
        Lit(0xc2),
        Lit(0xba),
        Lit(0x80),
        Lit(0x00),
    ];
    let vibrato_table = if let Some(vib_pos) =
        find_pattern(tick_win, VIB_PAT).or_else(|| find_pattern(tick_win, VIB_PAT_DX))
    {
        read_u16(tick_win, vib_pos + 1).unwrap()
    } else if let Some(vib_pos) = find_pattern(tick_win, VIB_PAT_DISP) {
        read_u16(tick_win, vib_pos + 3).unwrap()
    } else {
        // Some builds factor vibrato into a near helper placed before tick_scan.
        let pre_start = tick_scan_off.saturating_sub(0x400);
        let pre_win = &seg[pre_start..tick_scan_off];
        if let Some(vib_pos) =
            find_pattern(pre_win, VIB_PAT).or_else(|| find_pattern(pre_win, VIB_PAT_DX))
        {
            read_u16(pre_win, vib_pos + 1).unwrap()
        } else if let Some(vib_pos) = find_pattern(pre_win, VIB_PAT_DISP) {
            read_u16(pre_win, vib_pos + 3).unwrap()
        } else {
            return Err(Error::Unsupported(
                "SDK vibrato-table pattern not found".into(),
            ));
        }
    };

    // Envelope groups & envelope volumes:
    // Direct form (standard SDK), compact form, or indirect form (banked pointer table indexed by [SI+15h]*2).
    const ENV_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x88),
        Lit(0x44),
        Lit(0x26),
    ];
    const ENV_PAT_COMPACT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0x44),
        Lit(0x08),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x88),
        Lit(0x44),
        Lit(0x26),
    ];
    const ENV_IND_PAT: &[Pat] = &[
        Lit(0x50),
        Lit(0xbf),
        Any,
        Any,
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x15),
        Lit(0xd0),
        Lit(0xe0),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x26),
        Lit(0x8b),
        Lit(0x3d),
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x58),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x88),
        Lit(0x44),
        Lit(0x26),
    ];
    // Indirect form with nibble-packed 128-byte envelope volume table:
    const ENV_IND_PACKED_PAT: &[Pat] = &[
        Lit(0x50),
        Lit(0xbf),
        Any,
        Any,
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x15),
        Lit(0xd0),
        Lit(0xe0),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x26),
        Lit(0x8b),
        Lit(0x3d),
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x58),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x53),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x8b),
        Lit(0xd8),
        Lit(0xd1),
        Lit(0xe8),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0xf6),
        Lit(0xc3),
        Lit(0x01),
    ];
    const ENV_ES_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x26),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x88),
        Lit(0x44),
        Lit(0x26),
    ];
    // Direct form without trailing `MOV [SI+26h], AL` (for builds with an inline
    // zero-pitch mute check or wider slot struct offset, or factored into a helper before tick_scan):
    const ENV_PAT_CORE: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x83),
        Lit(0xef),
        Lit(0x10),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x8a),
        Lit(0x64),
        Lit(0x08),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0x24),
        Lit(0xf0),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
    ];
    let (envelope_groups, envelope_group_table, envelope_volumes, packed_envelope_volumes) =
        if let Some(env_pos) =
            find_pattern(tick_win, ENV_PAT).or_else(|| find_pattern(tick_win, ENV_ES_PAT))
        {
            (
                read_u16(tick_win, env_pos + 1).unwrap(),
                None,
                read_u16(tick_win, env_pos + 19).unwrap(),
                false,
            )
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_PAT_COMPACT) {
            (
                read_u16(tick_win, env_pos + 1).unwrap(),
                None,
                read_u16(tick_win, env_pos + 17).unwrap(),
                false,
            )
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_IND_PAT) {
            let table = read_u16(tick_win, env_pos + 2).unwrap();
            let default_groups = read_u16(seg, usize::from(table)).unwrap_or(0);
            let volumes = read_u16(tick_win, env_pos + 38).unwrap();
            (default_groups, Some(table), volumes, false)
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_IND_PACKED_PAT) {
            let table = read_u16(tick_win, env_pos + 2).unwrap();
            let default_groups = read_u16(seg, usize::from(table)).unwrap_or(0);
            let volumes = read_u16(tick_win, env_pos + 39).unwrap();
            (default_groups, Some(table), volumes, true)
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_PAT_CORE) {
            (
                read_u16(tick_win, env_pos + 1).unwrap(),
                None,
                read_u16(tick_win, env_pos + 19).unwrap(),
                false,
            )
        } else {
            let pre_start = tick_scan_off.saturating_sub(0x500);
            let pre_win = &seg[pre_start..tick_scan_off];
            if let Some(env_pos) = find_pattern(pre_win, ENV_PAT_CORE) {
                (
                    read_u16(pre_win, env_pos + 1).unwrap(),
                    None,
                    read_u16(pre_win, env_pos + 19).unwrap(),
                    false,
                )
            } else {
                return Err(Error::Unsupported(
                    "SDK envelope-table pattern not found".into(),
                ));
            }
        };

    // Slot stride: ADD SI,<stride>; INC BYTE [track_index]; CMP BYTE [track_index], 8
    let ti = track_index.to_le_bytes();
    let stride_pat = [
        Lit(0x83),
        Lit(0xc6),
        Any,
        Lit(0xfe),
        Lit(0x06),
        Lit(ti[0]),
        Lit(ti[1]),
        Lit(0x80),
        Lit(0x3e),
        Lit(ti[0]),
        Lit(ti[1]),
        Lit(0x08),
    ];
    let stride_pos = find_pattern(tick_win, &stride_pat)
        .ok_or_else(|| Error::Unsupported("SDK slot-stride pattern not found".into()))?;
    let slot_stride = u16::from(tick_win[stride_pos + 2]);
    if slot_stride == 0 {
        return Err(Error::Malformed(
            "discovered SDK slot_stride is zero".into(),
        ));
    }

    // Control merge + deferred parameter apply (with or without voice_active OR):
    const CTRL_PAT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0x80),
        Lit(0x3e),
        Any,
        Any,
        Lit(0x00),
        Lit(0x74),
        Any,
        Lit(0x0c),
        Lit(0x22),
        Lit(0xe6),
        Lit(0x90),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbb),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    const CTRL_PAT_NO_VOICE: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xe6),
        Lit(0x90),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbb),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    // Factored form: control merge followed by `CALL rel16` to the deferred-apply helper.
    const CTRL_HEAD_CALL_PAT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0x80),
        Lit(0x3e),
        Any,
        Any,
        Lit(0x00),
        Lit(0x74),
        Any,
        Lit(0x0c),
        Lit(0x22),
        Lit(0xe6),
        Lit(0x90),
        Lit(0xe8),
        Any,
        Any,
    ];
    // Factored far-call form: control merge followed by `CALL far seg:off` (9A off seg) to deferred-apply helper.
    const CTRL_HEAD_FAR_CALL_PAT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0x80),
        Lit(0x3e),
        Any,
        Any,
        Lit(0x00),
        Lit(0x74),
        Any,
        Lit(0x0c),
        Lit(0x22),
        Lit(0xe6),
        Lit(0x90),
        Lit(0x9a),
        Any,
        Any,
        Any,
        Any,
    ];
    const DEFERRED_TAIL_PAT: &[Pat] = &[
        Lit(0xa0),
        Any,
        Any,
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbb),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    const CTRL_PAT_COMPACT: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x0a),
        Lit(0xc4),
        Lit(0xe6),
        Lit(0x90),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbb),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    // Voice-guard present (`CMP BYTE [voice_active], 0; JE +0`) without `OR AL, 22h`:
    const CTRL_PAT_VOICE_NOP: &[Pat] = &[
        Lit(0xe4),
        Lit(0x90),
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
        Lit(0x80),
        Lit(0xe4),
        Lit(0x0f),
        Lit(0x0a),
        Lit(0xc4),
        Lit(0x80),
        Lit(0x3e),
        Any,
        Any,
        Lit(0x00),
        Lit(0x74),
        Any,
        Lit(0xe6),
        Lit(0x90),
        Lit(0xa0),
        Any,
        Any,
        Lit(0x22),
        Lit(0x06),
        Any,
        Any,
        Lit(0x74),
        Any,
        Lit(0xbb),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x26),
        Any,
        Any,
    ];
    let (
        control_shadow,
        mut voice_active,
        expired_mask,
        deferred_mask,
        deferred_target,
        deferred_value,
        merge_voice_active,
    ) = if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_PAT) {
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            Some(read_u16(tick_win, ctrl_pos + 13).unwrap()),
            read_u16(tick_win, ctrl_pos + 23).unwrap(),
            read_u16(tick_win, ctrl_pos + 27).unwrap(),
            read_u16(tick_win, ctrl_pos + 32).unwrap(),
            read_u16(tick_win, ctrl_pos + 36).unwrap(),
            true,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_PAT_NO_VOICE) {
        // Extract voice_active from the channel-1 volume guard in the tick loop:
        //   CMP BYTE [ch_idx], 1; JNE +7; TEST BYTE [voice_active], 0FFh
        let ci = channel_index.to_le_bytes();
        let va_pat = [
            Lit(0x80),
            Lit(0x3e),
            Lit(ci[0]),
            Lit(ci[1]),
            Lit(0x01),
            Lit(0x75),
            Lit(0x07),
            Lit(0xf6),
            Lit(0x06),
            Any,
            Any,
            Lit(0xff),
        ];
        let voice_active = match find_pattern(tick_win, &va_pat) {
            Some(va_pos) => Some(read_u16(tick_win, va_pos + 9).unwrap()),
            None if banked_rom1 => None,
            None => {
                return Err(Error::Unsupported(
                    "SDK voice_active guard not found".into(),
                ));
            }
        };
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            voice_active,
            read_u16(tick_win, ctrl_pos + 14).unwrap(),
            read_u16(tick_win, ctrl_pos + 18).unwrap(),
            read_u16(tick_win, ctrl_pos + 23).unwrap(),
            read_u16(tick_win, ctrl_pos + 27).unwrap(),
            false,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_HEAD_CALL_PAT) {
        let rel = read_u16(tick_win, ctrl_pos + 23).unwrap();
        let call_next = (tick_scan_off + ctrl_pos + 25) as u16;
        let target = usize::from(call_next.wrapping_add(rel));
        let tail_win = seg
            .get(target..seg.len().min(target.saturating_add(32)))
            .ok_or_else(|| Error::Unsupported("SDK deferred-apply helper out of bounds".into()))?;
        let tail_pos = find_pattern(tail_win, DEFERRED_TAIL_PAT)
            .ok_or_else(|| Error::Unsupported("SDK deferred-apply tail not found".into()))?;
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            Some(read_u16(tick_win, ctrl_pos + 13).unwrap()),
            read_u16(tail_win, tail_pos + 1).unwrap(),
            read_u16(tail_win, tail_pos + 5).unwrap(),
            read_u16(tail_win, tail_pos + 10).unwrap(),
            read_u16(tail_win, tail_pos + 14).unwrap(),
            true,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_HEAD_FAR_CALL_PAT) {
        let target = usize::from(read_u16(tick_win, ctrl_pos + 23).unwrap());
        let tail_win = seg
            .get(target..seg.len().min(target.saturating_add(32)))
            .ok_or_else(|| Error::Unsupported("SDK deferred-apply helper out of bounds".into()))?;
        let tail_pos = find_pattern(tail_win, DEFERRED_TAIL_PAT)
            .ok_or_else(|| Error::Unsupported("SDK deferred-apply tail not found".into()))?;
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            Some(read_u16(tick_win, ctrl_pos + 13).unwrap()),
            read_u16(tail_win, tail_pos + 1).unwrap(),
            read_u16(tail_win, tail_pos + 5).unwrap(),
            read_u16(tail_win, tail_pos + 10).unwrap(),
            read_u16(tail_win, tail_pos + 14).unwrap(),
            true,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_PAT_VOICE_NOP) {
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            Some(read_u16(tick_win, ctrl_pos + 13).unwrap()),
            read_u16(tick_win, ctrl_pos + 21).unwrap(),
            read_u16(tick_win, ctrl_pos + 25).unwrap(),
            read_u16(tick_win, ctrl_pos + 30).unwrap(),
            read_u16(tick_win, ctrl_pos + 34).unwrap(),
            false,
        )
    } else if let Some(ctrl_pos) = find_pattern(tick_win, CTRL_PAT_COMPACT) {
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            None,
            read_u16(tick_win, ctrl_pos + 11).unwrap(),
            read_u16(tick_win, ctrl_pos + 15).unwrap(),
            read_u16(tick_win, ctrl_pos + 20).unwrap(),
            read_u16(tick_win, ctrl_pos + 24).unwrap(),
            false,
        )
    } else {
        return Err(Error::Unsupported(
            "SDK control-merge pattern not found".into(),
        ));
    };

    // Channel-3 mute tail: IN AX,84h; CMP AX,96h; JB rel8 (absent on earlier builds)
    const MUTE_PAT: &[Pat] = &[
        Lit(0xe5),
        Lit(0x84),
        Lit(0x3d),
        Lit(0x96),
        Lit(0x00),
        Lit(0x72),
        Any,
    ];
    let mute_tail = if let Some(mute_pos) = find_pattern(tick_win, MUTE_PAT) {
        let rel = tick_win[mute_pos + 6] as i8;
        let target_idx = usize::try_from(mute_pos as isize + 7 + isize::from(rel)).ok();
        match target_idx.and_then(|idx| tick_win.get(idx).copied()) {
            Some(0x5e) => MuteTail::SavedPointer,
            Some(0xb8) => MuteTail::LivePointer,
            _ => {
                return Err(Error::Unsupported(
                    "unrecognized SDK channel-3 mute tail opcode".into(),
                ));
            }
        }
    } else {
        MuteTail::None
    };

    // Fetch helpers (normally preceding fetch_off, occasionally placed after fetch_off):
    let prefix_start = fetch_off.saturating_sub(0x200);
    let prefix = &seg[prefix_start..fetch_off];
    let suffix_end = seg.len().min(fetch_off.saturating_add(0x400));
    let suffix = &seg[fetch_off..suffix_end];

    // Pitch table: base+add, SHL AL,1, or CS:[BX+disp16] form:
    const PITCH_PAT: &[Pat] = &[
        Lit(0x32),
        Lit(0xe4),
        Lit(0xbb),
        Any,
        Any,
        Lit(0x03),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x1f),
    ];
    const PITCH_PAT_SHL: &[Pat] = &[
        Lit(0xd0),
        Lit(0xe0),
        Lit(0xbb),
        Any,
        Any,
        Lit(0x03),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x1f),
    ];
    const PITCH_PAT_DISP: &[Pat] = &[
        Lit(0x32),
        Lit(0xe4),
        Lit(0x8b),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x9f),
        Any,
        Any,
    ];
    let pitch_table = if let Some(pitch_pos) =
        find_pattern(prefix, PITCH_PAT).or_else(|| find_pattern(prefix, PITCH_PAT_SHL))
    {
        read_u16(prefix, pitch_pos + 3).unwrap()
    } else if let Some(pitch_pos) = find_pattern(prefix, PITCH_PAT_DISP) {
        read_u16(prefix, pitch_pos + 7).unwrap()
    } else if let Some(pitch_pos) =
        find_pattern(suffix, PITCH_PAT).or_else(|| find_pattern(suffix, PITCH_PAT_SHL))
    {
        read_u16(suffix, pitch_pos + 3).unwrap()
    } else if let Some(pitch_pos) = find_pattern(suffix, PITCH_PAT_DISP) {
        read_u16(suffix, pitch_pos + 7).unwrap()
    } else {
        return Err(Error::Unsupported(
            "SDK pitch-table reference not found".into(),
        ));
    };

    // Wave shadow, wave bank, wave RAM (standard shifted, 186 unshifted SHL AX,4, or PUSH ES compact form):
    const WAVE_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x25),
        Lit(0x3a),
        Lit(0x05),
        Lit(0x74),
        Any,
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    const WAVE_PAT_SHIFT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x25),
        Lit(0x3a),
        Lit(0x05),
        Lit(0x74),
        Any,
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0xc1),
        Lit(0xe0),
        Lit(0x04),
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    const WAVE_PAT_PUSH_ES: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x25),
        Lit(0x3a),
        Lit(0x05),
        Lit(0x74),
        Any,
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x06),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    const WAVE_PAT_PUSH_ES_XOR: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x25),
        Lit(0x3a),
        Lit(0x05),
        Lit(0x74),
        Any,
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x06),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    // Unshifted SHL AX,4 form without JE skip (e.g. wider slot struct with wave index at [SI+27h]):
    const WAVE_PAT_SHIFT_UNCOND: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x8a),
        Lit(0x0e),
        Any,
        Any,
        Lit(0x32),
        Lit(0xed),
        Lit(0x03),
        Lit(0xf9),
        Lit(0x8a),
        Lit(0x44),
        Any,
        Lit(0x3a),
        Lit(0x05),
        Lit(0x88),
        Lit(0x05),
        Lit(0x32),
        Lit(0xe4),
        Lit(0x56),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x32),
        Lit(0xe4),
        Lit(0xc1),
        Lit(0xe0),
        Lit(0x04),
        Lit(0x03),
        Lit(0xf0),
        Lit(0xbf),
        Any,
        Any,
    ];
    let (wave_shadow, wave_bank, wave_ram, wave_index_unshifted) =
        if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT) {
            (
                read_u16(prefix, wave_pos + 1).unwrap(),
                read_u16(prefix, wave_pos + 24).unwrap(),
                read_u16(prefix, wave_pos + 31).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT_SHIFT) {
            (
                read_u16(prefix, wave_pos + 1).unwrap(),
                read_u16(prefix, wave_pos + 24).unwrap(),
                read_u16(prefix, wave_pos + 34).unwrap(),
                true,
            )
        } else if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT_PUSH_ES) {
            (
                read_u16(prefix, wave_pos + 1).unwrap(),
                read_u16(prefix, wave_pos + 25).unwrap(),
                read_u16(prefix, wave_pos + 30).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT_PUSH_ES_XOR) {
            (
                read_u16(prefix, wave_pos + 1).unwrap(),
                read_u16(prefix, wave_pos + 25).unwrap(),
                read_u16(prefix, wave_pos + 32).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT_SHIFT_UNCOND) {
            (
                read_u16(prefix, wave_pos + 1).unwrap(),
                read_u16(prefix, wave_pos + 22).unwrap(),
                read_u16(prefix, wave_pos + 32).unwrap(),
                true,
            )
        } else if let Some(wave_pos) = find_pattern(suffix, WAVE_PAT) {
            (
                read_u16(suffix, wave_pos + 1).unwrap(),
                read_u16(suffix, wave_pos + 24).unwrap(),
                read_u16(suffix, wave_pos + 31).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(suffix, WAVE_PAT_SHIFT) {
            (
                read_u16(suffix, wave_pos + 1).unwrap(),
                read_u16(suffix, wave_pos + 24).unwrap(),
                read_u16(suffix, wave_pos + 34).unwrap(),
                true,
            )
        } else if let Some(wave_pos) = find_pattern(suffix, WAVE_PAT_PUSH_ES) {
            (
                read_u16(suffix, wave_pos + 1).unwrap(),
                read_u16(suffix, wave_pos + 25).unwrap(),
                read_u16(suffix, wave_pos + 30).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(suffix, WAVE_PAT_PUSH_ES_XOR) {
            (
                read_u16(suffix, wave_pos + 1).unwrap(),
                read_u16(suffix, wave_pos + 25).unwrap(),
                read_u16(suffix, wave_pos + 32).unwrap(),
                false,
            )
        } else if let Some(wave_pos) = find_pattern(suffix, WAVE_PAT_SHIFT_UNCOND) {
            (
                read_u16(suffix, wave_pos + 1).unwrap(),
                read_u16(suffix, wave_pos + 22).unwrap(),
                read_u16(suffix, wave_pos + 32).unwrap(),
                true,
            )
        } else {
            return Err(Error::Unsupported("SDK wave-copy pattern not found".into()));
        };

    // Sweep table (SI or DI) or inline 4-bit sign-magnitude sweep:
    const SWEEP_PAT: &[Pat] = &[
        Lit(0xe6),
        Lit(0x8d),
        Lit(0x8a),
        Lit(0xc4),
        Lit(0x25),
        Lit(0x0f),
        Lit(0x00),
        Lit(0x48),
        Lit(0xbe),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf0),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x04),
        Lit(0xe6),
        Lit(0x8c),
    ];
    const SWEEP_PAT_DI: &[Pat] = &[
        Lit(0xe6),
        Lit(0x8d),
        Lit(0x8a),
        Lit(0xc4),
        Lit(0x25),
        Lit(0x0f),
        Lit(0x00),
        Lit(0x48),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf8),
        Lit(0x2e),
        Lit(0x8a),
        Lit(0x05),
        Lit(0xe6),
        Lit(0x8c),
    ];
    const SWEEP_INLINE_PAT: &[Pat] = &[
        Lit(0xe6),
        Lit(0x8d),
        Lit(0x8a),
        Lit(0xc4),
        Lit(0x24),
        Lit(0x07),
        Lit(0xf6),
        Lit(0xc4),
        Lit(0x08),
        Lit(0x74),
        Lit(0x02),
        Lit(0xf6),
        Lit(0xd8),
        Lit(0xe6),
        Lit(0x8c),
    ];
    let (sweep_table, inline_sweep) = if let Some(sweep_pos) =
        find_pattern(prefix, SWEEP_PAT).or_else(|| find_pattern(prefix, SWEEP_PAT_DI))
    {
        (read_u16(prefix, sweep_pos + 9).unwrap(), false)
    } else if let Some(sweep_pos) =
        find_pattern(suffix, SWEEP_PAT).or_else(|| find_pattern(suffix, SWEEP_PAT_DI))
    {
        (read_u16(suffix, sweep_pos + 9).unwrap(), false)
    } else if find_pattern(prefix, SWEEP_INLINE_PAT).is_some()
        || find_pattern(suffix, SWEEP_INLINE_PAT).is_some()
    {
        (0, true)
    } else {
        return Err(Error::Unsupported(
            "SDK sweep-table pattern not found".into(),
        ));
    };

    // Voice clear / start helper calls at the tail of fetch helpers:
    //   CALL clear_voice; MOV CL,AL; XOR CH,CH; MOV AL,[SI+0Ch]; XOR AH,AH; CALL start_voice; RET
    const VCALL_MID: &[Pat] = &[
        Lit(0x8a),
        Lit(0xc8),
        Lit(0x32),
        Lit(0xed),
        Lit(0x8a),
        Lit(0x44),
        Lit(0x0c),
        Lit(0x32),
        Lit(0xe4),
    ];
    let mut clear_voice_offset = None;
    let mut start_voice_offset = None;
    let vcall_loc = find_pattern(prefix, VCALL_MID)
        .map(|mid| (prefix, prefix_start, mid))
        .or_else(|| find_pattern(suffix, VCALL_MID).map(|mid| (suffix, fetch_off, mid)));
    if let Some((vwin, vbase, mid)) = vcall_loc {
        // Preceding call: far (9A off seg) or near (E8 rel16)
        if mid >= 5 && vwin[mid - 5] == 0x9a {
            clear_voice_offset = read_u16(vwin, mid - 4);
        } else if mid >= 3 && vwin[mid - 3] == 0xe8 {
            let rel = read_u16(vwin, mid - 2).unwrap() as i16;
            clear_voice_offset = Some((vbase + mid).wrapping_add(rel as usize) as u16);
        }
        // Following call: far (9A off seg) or near (E8 rel16)
        let after = mid + VCALL_MID.len();
        if after + 5 <= vwin.len() && vwin[after] == 0x9a {
            start_voice_offset = read_u16(vwin, after + 1);
        } else if after + 3 <= vwin.len() && vwin[after] == 0xe8 {
            let rel = read_u16(vwin, after + 1).unwrap() as i16;
            start_voice_offset = Some((vbase + after + 3).wrapping_add(rel as usize) as u16);
        }
    }

    let (voice_state, voice_table, cv_voice_active) = discover_voice_links(
        seg,
        clear_voice_offset,
        start_voice_offset,
        banked_rom1 || voice_active.is_some(),
    )?;
    if voice_active.is_none() {
        voice_active = cv_voice_active;
    }
    let voice_active = match voice_active {
        Some(v) => v,
        None if banked_rom1 => 0,
        None => {
            return Err(Error::Unsupported(
                "SDK voice_active address not found".into(),
            ));
        }
    };

    // Play loop (standard, compact, or banked ROM1 OUT 0xC3 directory):
    // Standard: PUSH CX; MOV [play_index],AX; MOV DI,<track_table>; SHL AX,1; MOV CX,AX; SHL AX,1; ADD AX,CX; ADD DI,AX
    const PLAY_PAT: &[Pat] = &[
        Lit(0x51),
        Lit(0xa3),
        Any,
        Any,
        Lit(0xbf),
        Any,
        Any,
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x8b),
        Lit(0xc8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xc1),
        Lit(0x03),
        Lit(0xf8),
    ];
    // Compact: MOV DI,<track_table>; SHL AX,1; ADD DI,AX; SHL AX,1; ADD DI,AX; MOV AX,<seg>; MOV ES,AX
    const PLAY_PAT_COMPACT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xf8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xf8),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
    ];
    // Standard without immediately preceding `PUSH CX` (e.g. a helper call between PUSH CX and MOV [play_index],AX):
    const PLAY_PAT_NO_PUSH: &[Pat] = &[
        Lit(0xa3),
        Any,
        Any,
        Lit(0xbf),
        Any,
        Any,
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x8b),
        Lit(0xc8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xc1),
        Lit(0x03),
        Lit(0xf8),
    ];
    // Compact with `ADD AX, AX` (03 C0) instead of `SHL AX, 1` (D1 E0):
    const PLAY_PAT_COMPACT_ADD: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0x03),
        Lit(0xc0),
        Lit(0x03),
        Lit(0xf8),
        Lit(0x03),
        Lit(0xc0),
        Lit(0x03),
        Lit(0xf8),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
    ];
    // Indirect 4-byte song directory: ADD AX,AX; ADD AX,AX; MOV DI,<dir>; ADD DI,AX; MOV AX,<seg>; MOV ES,AX; MOV CX,ES:[DI]
    const PLAY_PAT_SONG_DIR: &[Pat] = &[
        Lit(0x03),
        Lit(0xc0),
        Lit(0x03),
        Lit(0xc0),
        Lit(0xbf),
        Any,
        Any,
        Lit(0x03),
        Lit(0xf8),
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
        Lit(0x26),
        Lit(0x8b),
        Lit(0x0d),
    ];
    let (play_index, track_table, bank_directory, song_directory) = if banked_rom1 {
        let (play_idx, dir) = discover_bank_directory(rom, seg, fetch_off)?;
        (play_idx, dir.dir_offset, Some(dir), None)
    } else if let Some(play_pos) = find_pattern(seg, PLAY_PAT) {
        (
            read_u16(seg, play_pos + 2).unwrap(),
            read_u16(seg, play_pos + 5).unwrap(),
            None,
            None,
        )
    } else if let Some(play_pos) = find_pattern(seg, PLAY_PAT_NO_PUSH) {
        (
            read_u16(seg, play_pos + 1).unwrap(),
            read_u16(seg, play_pos + 4).unwrap(),
            None,
            None,
        )
    } else if let Some(play_pos) =
        find_pattern(seg, PLAY_PAT_COMPACT).or_else(|| find_pattern(seg, PLAY_PAT_COMPACT_ADD))
    {
        (0, read_u16(seg, play_pos + 1).unwrap(), None, None)
    } else if let Some(play_pos) = find_pattern(seg, PLAY_PAT_SONG_DIR) {
        let dir_off = read_u16(seg, play_pos + 5).unwrap();
        (0, dir_off, None, Some(dir_off))
    } else {
        return Err(Error::Unsupported("SDK play-loop pattern not found".into()));
    };

    // Jump-table dispatch check (extended SDK): SUB DI, 0xA0; ADD DI, DI; JMP CS:[DI+table]
    const JT_PAT: &[Pat] = &[
        Lit(0x81),
        Lit(0xef),
        Lit(0xa0),
        Lit(0x00),
        Lit(0x03),
        Lit(0xff),
        Lit(0x2e),
        Lit(0xff),
        Lit(0xa5),
    ];
    let fetch_head = &seg[fetch_off..seg.len().min(fetch_off + 0x60)];
    let extended_opcodes = find_pattern(fetch_head, JT_PAT).is_some();
    let fetch_variant = if extended_opcodes {
        FetchVariant::JumpTable
    } else {
        match seg
            .get(fetch_off.saturating_add(fetch_pat_len + 8))
            .copied()
        {
            Some(0xe9) => FetchVariant::NearJumps,
            Some(0xeb) => FetchVariant::ShortJumps,
            _ => FetchVariant::Unknown,
        }
    };

    // Optional global branch selector byte for extended opcode A9 FF:
    //   CMP AL, 0FFh; JNE +rel8; MOV AL, [SI+28h]; JMP +2/+3; MOV AL, [branch_selector]
    const BRANCH_SEL_PAT: &[Pat] = &[
        Lit(0x3c),
        Lit(0xff),
        Lit(0x75),
        Any,
        Lit(0x8a),
        Lit(0x44),
        Lit(0x28),
    ];
    let branch_selector = if extended_opcodes {
        let fetch_body = &seg[fetch_off..seg.len().min(fetch_off + 0x260)];
        find_pattern(fetch_body, BRANCH_SEL_PAT).and_then(|pos| {
            let after = pos + BRANCH_SEL_PAT.len();
            if fetch_body.get(after) == Some(&0xe9) && fetch_body.get(after + 3) == Some(&0xa0) {
                read_u16(fetch_body, after + 4)
            } else if fetch_body.get(after) == Some(&0xeb)
                && fetch_body.get(after + 2) == Some(&0xa0)
            {
                read_u16(fetch_body, after + 3)
            } else {
                None
            }
        })
    } else {
        None
    };

    // For RAM-indirect ES builds, filter assigned segments to those containing a valid track table.
    if matches!(fetch_kind, FetchKind::RamEs(_)) {
        let mut all_segs = Vec::with_capacity(1 + extra_data_segments.len());
        all_segs.push(data_segment);
        all_segs.extend_from_slice(&extra_data_segments);
        let valid_segs: Vec<u16> = all_segs
            .into_iter()
            .filter(|&s| {
                if s < 0x4000 {
                    return false;
                }
                let tail = (0x10000usize - usize::from(s)) << 4;
                let Some(off) = rom.len().checked_sub(tail) else {
                    return false;
                };
                let cand = &rom[off..off.saturating_add(0x10000).min(rom.len())];
                count_valid_track_entries(cand, track_table, slot_stride) > 0
            })
            .collect();
        if let Some((&first, rest)) = valid_segs.split_first() {
            data_segment = first;
            extra_data_segments = rest.to_vec();
        }
    }

    let sequence_bank_offset =
        if bank_directory.is_none() && (data_segment == 0x2000 || data_segment == 0x3000) {
            resolve_low_segment_bank(
                rom,
                segment_file_offset,
                data_segment,
                track_table,
                slot_stride,
            )
        } else {
            None
        };

    Ok(SdkDiscovery {
        segment_file_offset,
        data_segment,
        extra_data_segments,
        link: SdkLink {
            slots,
            slot_stride,
            globals: SdkGlobals {
                taken_mask,
                control_shadow,
                channel_index,
                channel_bits,
                phase_counter,
                track_index,
                deferred_mask,
                deferred_value,
                expired_mask,
                first_track,
                route_last,
                voice_active,
                play_index,
            },
            wave_shadow,
            wave_ram,
            deferred_target,
            pitch_table,
            wave_bank,
            envelope_groups,
            envelope_volumes,
            vibrato_table,
            sweep_table,
            track_table,
            voice_state,
            voice_table,
            envelope_group_table,
            extended_opcodes,
            branch_selector,
            inline_sweep,
            merge_voice_active,
            wave_index_unshifted,
            packed_envelope_volumes,
            mute_tail,
        },
        fetch_variant,
        tick_offset: tick_off as u16,
        fetch_offset: fetch_off as u16,
        clear_voice_offset,
        start_voice_offset,
        bank_directory,
        song_directory,
        sequence_bank_offset,
    })
}

fn discover_bank_directory(
    rom: &[u8],
    seg: &[u8],
    fetch_off: usize,
) -> Result<(u16, BankDirectory)> {
    // Bank directory scan loop before fetch:
    //   MOV DI, <dir_offset>    ; BF lo hi
    //   MOV AX, <dir_segment>   ; B8 lo hi
    //   MOV ES, AX              ; 8E C0
    //   ...
    //   CMP WORD ES:[DI], -1    ; 26 83 3D FF
    //   JE +rel8                ; 74 rel
    const DIR_CMP_PAT: &[Pat] = &[Lit(0x26), Lit(0x83), Lit(0x3d), Lit(0xff), Lit(0x74), Any];
    const PTR_X2_PAT: &[Pat] = &[Lit(0xd1), Lit(0xe2), Lit(0x03), Lit(0xd0)];
    const TRK_X6_CX_PAT: &[Pat] = &[
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x8b),
        Lit(0xc8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xc1),
        Lit(0x03),
        Lit(0xd0),
    ];
    const TRK_X6_BX_PAT: &[Pat] = &[
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x8b),
        Lit(0xd8),
        Lit(0xd1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0xc3),
        Lit(0x03),
        Lit(0xd0),
    ];

    let search_start = fetch_off.saturating_sub(0x1000);
    let win = &seg[search_start..fetch_off];
    let rel_dpos = find_pattern(win, DIR_CMP_PAT)
        .ok_or_else(|| Error::Unsupported("banked SDK bank-directory loop not found".into()))?;
    let dpos = search_start + rel_dpos;

    // Locate `MOV DI, <dir_offset>; MOV AX, <dir_segment>; MOV ES, AX` in the 24 bytes before dpos.
    let head_start = dpos.saturating_sub(24);
    let head = &seg[head_start..dpos];
    const DIR_HEAD_PAT: &[Pat] = &[
        Lit(0xbf),
        Any,
        Any,
        Lit(0xb8),
        Any,
        Any,
        Lit(0x8e),
        Lit(0xc0),
    ];
    let hpos = find_pattern(head, DIR_HEAD_PAT).ok_or_else(|| {
        Error::Unsupported("banked SDK bank-directory base load not found".into())
    })?;
    let dir_offset = read_u16(head, hpos + 1).unwrap();
    let dir_segment = read_u16(head, hpos + 4).unwrap();

    // Optional `PUSH CX; MOV [play_index], AX` immediately before MOV DI.
    let play_index = if hpos >= 4 && head[hpos - 4] == 0x51 && head[hpos - 3] == 0xa3 {
        read_u16(head, hpos - 2).unwrap_or(0)
    } else {
        0
    };

    let je_rel = seg[dpos + 5] as i8;
    let after = usize::try_from(dpos as isize + 6 + isize::from(je_rel))
        .map_err(|_| Error::Malformed("banked SDK directory branch out of segment".into()))?;
    let after_win = seg
        .get(after..seg.len().min(after.saturating_add(40)))
        .ok_or_else(|| Error::Malformed("banked SDK directory branch out of segment".into()))?;
    let mode = if find_pattern(after_win, PTR_X2_PAT).is_some() {
        BankTableMode::PointerTable
    } else if find_pattern(after_win, TRK_X6_CX_PAT).is_some()
        || find_pattern(after_win, TRK_X6_BX_PAT).is_some()
    {
        BankTableMode::TrackTable
    } else {
        return Err(Error::Unsupported(
            "unrecognized banked SDK directory indexing mode".into(),
        ));
    };

    // Resolve linear ROM file offset of `dir_segment:dir_offset` and read up to 32 entries.
    let dir_seg_file = if dir_segment >= 0x4000 {
        let tail = (0x10000usize - usize::from(dir_segment)) << 4;
        rom.len()
            .checked_sub(tail)
            .ok_or_else(|| Error::Malformed("banked SDK directory segment outside ROM".into()))?
    } else {
        return Err(Error::Unsupported(
            "banked SDK directory segment below 0x4000".into(),
        ));
    };
    let dir_file = dir_seg_file.saturating_add(usize::from(dir_offset));
    let mut entries = Vec::new();
    let mut found_terminator = false;
    for i in 0..32usize {
        let p = dir_file.saturating_add(i * 6);
        let Some(threshold) = read_u16(rom, p) else {
            break;
        };
        let Some(table_offset) = read_u16(rom, p + 2) else {
            break;
        };
        let Some(bank_word) = read_u16(rom, p + 4) else {
            break;
        };
        entries.push(BankDirectoryEntry {
            threshold,
            table_offset,
            bank: bank_word as u8,
        });
        if threshold == 0xffff {
            found_terminator = true;
            break;
        }
    }
    if entries.is_empty() || !found_terminator {
        return Err(Error::Malformed(
            "empty or unterminated banked SDK bank directory".into(),
        ));
    }

    Ok((
        play_index,
        BankDirectory {
            dir_segment,
            dir_offset,
            mode,
            entries,
        },
    ))
}

/// Count consecutive valid 6-byte SDK track-table entries at `track_table`.
fn count_valid_track_entries(seg: &[u8], track_table: u16, slot_stride: u16) -> usize {
    if slot_stride == 0 {
        return 0;
    }
    let mut pos = usize::from(track_table);
    let mut count = 0usize;
    while count < 512 && pos.saturating_add(6) <= seg.len() {
        let slot_off = u16::from_le_bytes([seg[pos], seg[pos + 1]]);
        let flags = u16::from_le_bytes([seg[pos + 2], seg[pos + 3]]);
        let seq_off = u16::from_le_bytes([seg[pos + 4], seg[pos + 5]]);
        if !slot_off.is_multiple_of(slot_stride) || slot_off / slot_stride >= 8 {
            break;
        }
        if flags > 0xff || seq_off == 0 || usize::from(seq_off).saturating_add(6) > seg.len() {
            break;
        }
        count += 1;
        pos += 6;
    }
    count
}

/// Validate that a candidate 64 KiB bank holds a genuine SDK track table and
/// non-trivial sequence cells at `track_table`, returning the validated entry count.
fn validate_bank_track_table(bank: &[u8], track_table: u16, slot_stride: u16) -> usize {
    let count = count_valid_track_entries(bank, track_table, slot_stride);
    if count < 2 {
        return 0;
    }
    let table_end = usize::from(track_table).saturating_add(count * 6);
    let mut plausible_seqs = 0usize;
    for i in 0..count {
        let pos = usize::from(track_table) + i * 6;
        let seq_off = usize::from(u16::from_le_bytes([bank[pos + 4], bank[pos + 5]]));
        let Some(head) = bank.get(seq_off..seq_off + 6) else {
            continue;
        };
        let all_zero = head.iter().all(|&b| b == 0x00);
        let all_ff = head.iter().all(|&b| b == 0xff);
        if !all_zero && !all_ff && (seq_off >= table_end || seq_off < usize::from(track_table)) {
            plausible_seqs += 1;
        }
    }
    if plausible_seqs * 2 >= count {
        count
    } else {
        0
    }
}

/// Pre-scan `rom` once for immediate `MOV AL, imm8; OUT port, AL`
/// (`B0 imm8 E6 port`) bank selections, returning a 256-entry bitset.
fn scan_rom_bank_outs(rom: &[u8], port: u8, num_banks: usize) -> [bool; 256] {
    let mut seen = [false; 256];
    if num_banks == 0 || rom.len() < 4 {
        return seen;
    }
    for win in rom.windows(4) {
        if win[0] == 0xb0 && win[2] == 0xe6 && win[3] == port {
            let idx = usize::from(win[1]) % num_banks;
            if idx < seen.len() {
                seen[idx] = true;
            }
        }
    }
    seen
}

/// Resolve the 64 KiB sequence bank for a banked low-segment (`0x2000` or
/// `0x3000`) SDK driver when its `track_table` is not present in
/// `segment_file_offset`.
fn resolve_low_segment_bank(
    rom: &[u8],
    segment_file_offset: usize,
    data_segment: u16,
    track_table: u16,
    slot_stride: u16,
) -> Option<usize> {
    let code_end = segment_file_offset.saturating_add(0x10000).min(rom.len());
    if let Some(code_seg) = rom.get(segment_file_offset..code_end) {
        if count_valid_track_entries(code_seg, track_table, slot_stride) > 0 {
            return None;
        }
    }

    let num_banks = rom.len() / 0x10000;
    if num_banks == 0 {
        return None;
    }
    let out_port = if data_segment == 0x2000 {
        0xc2u8
    } else {
        0xc3u8
    };
    let bank_outs = scan_rom_bank_outs(rom, out_port, num_banks);

    let mut best: Option<(usize, bool, usize)> = None;
    for bank_index in 0..num_banks {
        let bank_off = bank_index * 0x10000;
        let bank_end = bank_off.saturating_add(0x10000).min(rom.len());
        let bank = &rom[bank_off..bank_end];
        let count = validate_bank_track_table(bank, track_table, slot_stride);
        if count == 0 {
            continue;
        }
        let has_out = bank_index < bank_outs.len() && bank_outs[bank_index];
        let replace = match best {
            None => true,
            Some((best_count, best_out, _)) => (count, has_out) > (best_count, best_out),
        };
        if replace {
            best = Some((count, has_out, bank_off));
        }
    }

    best.map(|(_, _, bank_off)| bank_off)
}

fn compute_segment_offset(rom_len: usize, fetch_file: usize, data_segment: u16) -> usize {
    if data_segment >= 0x4000 && (data_segment & 0x0fff) == 0 {
        fetch_file & !0xffff
    } else if data_segment >= 0x4000 {
        let tail = (0x10000usize - usize::from(data_segment)) << 4;
        if let Some(cand) = rom_len.checked_sub(tail) {
            if cand <= fetch_file && fetch_file < cand.saturating_add(0x10000) {
                return cand;
            }
        }
        fetch_file & !0xffff
    } else {
        fetch_file & !0xffff
    }
}

fn find_ram_word_assignments(rom: &[u8], ram_addr: u16) -> Vec<u16> {
    // Match `MOV WORD [ram_addr], imm16` (`C7 06 <ram_lo> <ram_hi> <val_lo> <val_hi>`)
    // where `imm16` is a 64 KiB-aligned linear ROM segment (`>= 0x4000`, `(seg & 0x0FFF) == 0`)
    // that maps inside `rom`.
    let [lo, hi] = ram_addr.to_le_bytes();
    let mut found = Vec::new();
    if rom.len() < 6 {
        return found;
    }
    for i in 0..=rom.len() - 6 {
        if rom[i] == 0xc7 && rom[i + 1] == 0x06 && rom[i + 2] == lo && rom[i + 3] == hi {
            let seg = u16::from_le_bytes([rom[i + 4], rom[i + 5]]);
            if seg >= 0x4000 && (seg & 0x0fff) == 0 {
                let tail = (0x10000usize - usize::from(seg)) << 4;
                if rom.len() >= tail && !found.contains(&seg) {
                    found.push(seg);
                }
            }
        }
    }
    found.sort_unstable();
    found
}

fn discover_voice_links(
    seg: &[u8],
    clear_voice_offset: Option<u16>,
    start_voice_offset: Option<u16>,
    allow_missing_voice: bool,
) -> Result<(u16, Option<u16>, Option<u16>)> {
    // clear_voice: MOV BYTE [voice_active], 0; MOV WORD [voice_state], 0
    const CV_PAT: &[Pat] = &[
        Lit(0xc6),
        Lit(0x06),
        Any,
        Any,
        Lit(0x00),
        Lit(0xc7),
        Lit(0x06),
        Any,
        Any,
        Lit(0x00),
        Lit(0x00),
    ];
    // voice_start table lookup: MOV BX,<voice_table>; MOV AX,[voice_state]; SHL AX,3|4; ADD BX,AX; MOV AX,CS:[BX]
    const VT_PAT_3: &[Pat] = &[
        Lit(0xbb),
        Any,
        Any,
        Lit(0xa1),
        Any,
        Any,
        Lit(0xc1),
        Lit(0xe0),
        Lit(0x03),
        Lit(0x03),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x07),
    ];
    const VT_PAT_4: &[Pat] = &[
        Lit(0xbb),
        Any,
        Any,
        Lit(0xa1),
        Any,
        Any,
        Lit(0xc1),
        Lit(0xe0),
        Lit(0x04),
        Lit(0x03),
        Lit(0xd8),
        Lit(0x2e),
        Lit(0x8b),
        Lit(0x07),
    ];
    // voice_start body: XOR AX,AX; OUT 89h,AL; IN AL,90h; OR AL,22h; OUT 90h,AL
    const VS_BODY_PAT: &[Pat] = &[
        Lit(0x33),
        Lit(0xc0),
        Lit(0xe6),
        Lit(0x89),
        Lit(0xe4),
        Lit(0x90),
        Lit(0x0c),
        Lit(0x22),
        Lit(0xe6),
        Lit(0x90),
    ];

    let mut voice_state = None;
    let mut voice_table = None;
    let mut voice_active = None;

    if let Some(off) = clear_voice_offset.map(usize::from) {
        if off < seg.len() {
            let win = &seg[off..seg.len().min(off + 32)];
            if let Some(pos) = find_pattern(win, CV_PAT) {
                voice_active = read_u16(win, pos + 2);
                voice_state = read_u16(win, pos + 7);
            }
        }
    }
    if let Some(off) = start_voice_offset.map(usize::from) {
        if off < seg.len() {
            let win = &seg[off..seg.len().min(off + 96)];
            if let Some(pos) = find_pattern(win, VT_PAT_3).or_else(|| find_pattern(win, VT_PAT_4)) {
                voice_table = read_u16(win, pos + 1);
                if voice_state.is_none() {
                    voice_state = read_u16(win, pos + 4);
                }
            }
        }
    }
    if voice_state.is_none() || voice_table.is_none() {
        if let Some(vs_pos) = find_pattern(seg, VS_BODY_PAT) {
            if voice_state.is_none() && vs_pos >= 3 && seg[vs_pos - 3] == 0xa3 {
                voice_state = read_u16(seg, vs_pos - 2);
            }
            if voice_table.is_none() {
                let win = &seg[vs_pos..seg.len().min(vs_pos + 96)];
                if let Some(pos) =
                    find_pattern(win, VT_PAT_3).or_else(|| find_pattern(win, VT_PAT_4))
                {
                    voice_table = read_u16(win, pos + 1);
                    if voice_state.is_none() {
                        voice_state = read_u16(win, pos + 4);
                    }
                }
            }
        }
    }

    let voice_state = match voice_state {
        Some(v) => v,
        None if allow_missing_voice => 0,
        None => {
            return Err(Error::Unsupported(
                "SDK voice_state address not found".into(),
            ));
        }
    };
    Ok((voice_state, voice_table, voice_active))
}
