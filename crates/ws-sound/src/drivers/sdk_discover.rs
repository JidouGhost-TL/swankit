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
}

impl SdkDiscovery {
    /// Resolve a linear 64 KiB `ES:` segment (`>= 0x4000`) to its file offset,
    /// falling back to `segment_file_offset` when code and data share a segment.
    pub fn segment_offset_for(&self, rom_len: usize, segment: u16) -> usize {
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

    #[derive(Clone, Copy)]
    enum FetchKind {
        Immediate,
        SlotEs,
        RamEs(u16),
        WordFetch,
    }

    let (fetch_file, fetch_kind) = if let Some(pos) =
        find_pattern(rom, FETCH_PAT).or_else(|| find_pattern(rom, FETCH_PAT_XOR))
    {
        (pos, FetchKind::Immediate)
    } else if let Some(pos) = find_pattern(rom, FETCH_PAT_SLOT_ES) {
        (pos, FetchKind::SlotEs)
    } else if let Some(pos) = find_pattern(rom, FETCH_PAT_RAM_ES) {
        let ram_addr = read_u16(rom, pos + 8)
            .ok_or_else(|| Error::Malformed("truncated SDK RAM-indirect ES address".into()))?;
        (pos, FetchKind::RamEs(ram_addr))
    } else if let Some(pos) = find_pattern(rom, FETCH_PAT_WORD) {
        (pos, FetchKind::WordFetch)
    } else {
        return Err(Error::Unsupported(
            "no standard SDK sound fetcher found in ROM".into(),
        ));
    };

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

    let (code_segment, data_segment, extra_data_segments) = match fetch_kind {
        FetchKind::Immediate => {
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
        _ => {
            // Some builds factor the output-route check into a near helper called
            // immediately before tick_scan (`CALL rel16` = E8 lo hi, 16-bit IP wrap).
            let factored = if tick_scan_off >= 3 && seg[tick_scan_off - 3] == 0xe8 {
                let rel = read_u16(seg, tick_scan_off - 2).unwrap();
                let target = usize::from((tick_scan_off as u16).wrapping_add(rel));
                seg.get(target..seg.len().min(target.saturating_add(32)))
                    .and_then(|win| {
                        let pos = find_pattern(win, TICK_HEAD_PAT)
                            .or_else(|| find_pattern(win, TICK_HEAD_PAT_MASKED))?;
                        Some((tick_scan_off - 3, read_u16(win, pos + 4)?))
                    })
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
        .min(fetch_off.max(tick_scan_off.saturating_add(0x500)));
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
    } else {
        return Err(Error::Unsupported(
            "SDK channel-index pattern not found".into(),
        ));
    };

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
    let vibrato_table = if let Some(vib_pos) = find_pattern(tick_win, VIB_PAT) {
        read_u16(tick_win, vib_pos + 1).unwrap()
    } else if let Some(vib_pos) = find_pattern(tick_win, VIB_PAT_DISP) {
        read_u16(tick_win, vib_pos + 3).unwrap()
    } else {
        return Err(Error::Unsupported(
            "SDK vibrato-table pattern not found".into(),
        ));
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
    let (envelope_groups, envelope_group_table, envelope_volumes) =
        if let Some(env_pos) = find_pattern(tick_win, ENV_PAT) {
            (
                read_u16(tick_win, env_pos + 1).unwrap(),
                None,
                read_u16(tick_win, env_pos + 19).unwrap(),
            )
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_PAT_COMPACT) {
            (
                read_u16(tick_win, env_pos + 1).unwrap(),
                None,
                read_u16(tick_win, env_pos + 17).unwrap(),
            )
        } else if let Some(env_pos) = find_pattern(tick_win, ENV_IND_PAT) {
            let table = read_u16(tick_win, env_pos + 2).unwrap();
            let default_groups = read_u16(seg, usize::from(table)).unwrap_or(0);
            let volumes = read_u16(tick_win, env_pos + 38).unwrap();
            (default_groups, Some(table), volumes)
        } else {
            return Err(Error::Unsupported(
                "SDK envelope-table pattern not found".into(),
            ));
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
        let va_pos = find_pattern(tick_win, &va_pat)
            .ok_or_else(|| Error::Unsupported("SDK voice_active guard not found".into()))?;
        (
            read_u16(tick_win, ctrl_pos + 4).unwrap(),
            Some(read_u16(tick_win, va_pos + 9).unwrap()),
            read_u16(tick_win, ctrl_pos + 14).unwrap(),
            read_u16(tick_win, ctrl_pos + 18).unwrap(),
            read_u16(tick_win, ctrl_pos + 23).unwrap(),
            read_u16(tick_win, ctrl_pos + 27).unwrap(),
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

    // Fetch prefix (preceding fetch_off):
    let prefix_start = fetch_off.saturating_sub(0x200);
    let prefix = &seg[prefix_start..fetch_off];

    // Pitch table: base+add or CS:[BX+disp16] form:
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
    let pitch_table = if let Some(pitch_pos) = find_pattern(prefix, PITCH_PAT) {
        read_u16(prefix, pitch_pos + 3).unwrap()
    } else if let Some(pitch_pos) = find_pattern(prefix, PITCH_PAT_DISP) {
        read_u16(prefix, pitch_pos + 7).unwrap()
    } else {
        return Err(Error::Unsupported(
            "SDK pitch-table reference not found".into(),
        ));
    };

    // Wave shadow, wave bank, wave RAM (standard or PUSH ES compact form):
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
    let (wave_shadow, wave_bank, wave_ram) = if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT)
    {
        (
            read_u16(prefix, wave_pos + 1).unwrap(),
            read_u16(prefix, wave_pos + 24).unwrap(),
            read_u16(prefix, wave_pos + 31).unwrap(),
        )
    } else if let Some(wave_pos) = find_pattern(prefix, WAVE_PAT_PUSH_ES) {
        (
            read_u16(prefix, wave_pos + 1).unwrap(),
            read_u16(prefix, wave_pos + 25).unwrap(),
            read_u16(prefix, wave_pos + 30).unwrap(),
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
    let (sweep_table, inline_sweep) =
        if let Some(sweep_pos) = find_pattern(prefix, SWEEP_PAT)
            .or_else(|| find_pattern(prefix, SWEEP_PAT_DI))
        {
            (read_u16(prefix, sweep_pos + 9).unwrap(), false)
        } else if find_pattern(prefix, SWEEP_INLINE_PAT).is_some() {
            (0, true)
        } else {
            return Err(Error::Unsupported(
                "SDK sweep-table pattern not found".into(),
            ));
        };

    // Voice clear / start helper calls at the tail of fetch prefix:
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
    if let Some(mid) = find_pattern(prefix, VCALL_MID) {
        // Preceding call: far (9A off seg) or near (E8 rel16)
        if mid >= 5 && prefix[mid - 5] == 0x9a {
            clear_voice_offset = read_u16(prefix, mid - 4);
        } else if mid >= 3 && prefix[mid - 3] == 0xe8 {
            let rel = read_u16(prefix, mid - 2).unwrap() as i16;
            clear_voice_offset = Some((prefix_start + mid).wrapping_add(rel as usize) as u16);
        }
        // Following call: far (9A off seg) or near (E8 rel16)
        let after = mid + VCALL_MID.len();
        if after + 5 <= prefix.len() && prefix[after] == 0x9a {
            start_voice_offset = read_u16(prefix, after + 1);
        } else if after + 3 <= prefix.len() && prefix[after] == 0xe8 {
            let rel = read_u16(prefix, after + 1).unwrap() as i16;
            start_voice_offset = Some((prefix_start + after + 3).wrapping_add(rel as usize) as u16);
        }
    }

    let (voice_state, voice_table, cv_voice_active) =
        discover_voice_links(seg, clear_voice_offset, start_voice_offset)?;
    if voice_active.is_none() {
        voice_active = cv_voice_active;
    }
    let voice_active = voice_active
        .ok_or_else(|| Error::Unsupported("SDK voice_active address not found".into()))?;

    // Play loop (standard or compact form):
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
    let (play_index, track_table) = if let Some(play_pos) = find_pattern(seg, PLAY_PAT) {
        (
            read_u16(seg, play_pos + 2).unwrap(),
            read_u16(seg, play_pos + 5).unwrap(),
        )
    } else if let Some(play_pos) = find_pattern(seg, PLAY_PAT_COMPACT) {
        (0, read_u16(seg, play_pos + 1).unwrap())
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
        match seg.get(fetch_off + 26).copied() {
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
            mute_tail,
        },
        fetch_variant,
        tick_offset: tick_off as u16,
        fetch_offset: fetch_off as u16,
        clear_voice_offset,
        start_voice_offset,
    })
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

    let voice_state = voice_state
        .ok_or_else(|| Error::Unsupported("SDK voice_state address not found".into()))?;
    Ok((voice_state, voice_table, voice_active))
}
