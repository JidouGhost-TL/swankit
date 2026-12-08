//! High-level, WASM-safe ROM sound discovery and bounded 16-bit PCM WAV synthesis.
//!
//! Discovers linked sound drivers directly from ROM bytes, enumerates playable
//! BGM/SFX track groups, and synthesizes bounded 24 kHz stereo WAV previews
//! without filesystem access or panics on malformed inputs.

use crate::drivers::{
    action_dma_psg::{
        discover_action_dma_psg, render_action_dma_psg_track_wav, ActionDmaPsgDiscovery,
    },
    adsr_psg::{discover_adsr_psg, render_adsr_psg_track_wav, AdsrPsgDiscovery},
    arc_psg::{discover_arc_psg, render_arc_psg_track_wav, ArcPsgDiscovery},
    banked_5byte_psg::{
        discover_banked_5byte_psg, render_banked_5byte_track_wav, Banked5ByteDiscovery,
    },
    banked_seq_psg::{
        discover_banked_seq_psg, render_banked_seq_psg_track_wav, BankedSeqPsgDiscovery,
    },
    cmd_psg::{discover_cmd_psg, render_cmd_psg_track_wav, CmdPsgDiscovery},
    common::{render_events_to_wav, vblank_max_ticks, with_render_context, RenderContext},
    compact_psg::{discover_compact_psg, render_compact_psg_track_wav, CompactPsgDiscovery},
    compact_v2_psg::{
        discover_compact_v2_psg, render_compact_v2_psg_track_wav, CompactV2Discovery,
    },
    dma_psg::{discover_dma_psg, render_dma_psg_track_wav, DmaPsgDiscovery},
    dpcm_stream::{discover_dpcm_stream, render_dpcm_stream_track_wav, DpcmStreamDiscovery},
    dual4_psg::{discover_dual4_psg, render_dual4_track_wav, Dual4Discovery},
    early_psg::{discover_early_psg, render_early_psg_track_wav, EarlyPsgDiscovery},
    far_psg::{discover_far_psg, render_far_psg_track_wav, FarPsgDiscovery},
    far_slot8_psg::{discover_far_slot8_psg, render_far_slot8_track_wav, FarSlot8Discovery},
    far_table_psg::{discover_far_table_psg, render_far_table_psg_track_wav, FarTablePsgDiscovery},
    flag_psg::{discover_flag_psg, render_flag_psg_track_wav, FlagPsgDiscovery},
    midi_psg::{discover_midi_psg, render_midi_psg_track_wav, MidiPsgDiscovery},
    music_chunk_psg::{
        discover_music_chunk_psg, render_music_chunk_track_wav, MusicChunkDiscovery,
    },
    note_dma_psg::{discover_note_dma_psg, render_note_dma_track_wav, NoteDmaDiscovery},
    pair_psg::{discover_pair_psg, render_pair_psg_track_wav, PairPsgDiscovery},
    pcm_dma_psg::{discover_pcm_dma_psg, render_pcm_dma_psg_track_wav, PcmDmaPsgDiscovery},
    pcm_table::{discover_pcm_table, render_pcm_table_track_wav, PcmTableDiscovery},
    quad_record_psg::{
        discover_quad_record_psg, render_quad_record_track_wav, QuadRecordDiscovery,
    },
    sdk_discover::{discover_sdk_link, BankDirectory, BankTableMode, FetchVariant, SdkDiscovery},
    sdk_driver::{field, SdkDriver, Target, VoiceTrigger},
    slot8_env_psg::{discover_slot8_env_psg, render_slot8_env_track_wav, Slot8EnvDiscovery},
    slot8_psg::{discover_slot8_psg, render_slot8_psg_track_wav, Slot8PsgDiscovery},
    soundil::{discover_soundil, render_soundil_track_wav, SoundIlDiscovery},
    stream_pcm::{discover_stream_pcm, render_stream_pcm_track_wav, StreamPcmDiscovery},
    stream_psg::{discover_stream_psg, render_stream_psg_track_wav, StreamPsgDiscovery},
    sun_psg::{discover_sun_psg, render_sun_psg_track_wav, SunPsgDiscovery},
    table_psg::{discover_table_psg, render_table_psg_track_wav, TablePsgDiscovery},
    voice_psg::{discover_voice_psg, render_voice_psg_track_wav, VoicePsgDiscovery},
    wave_stream_pcm::{
        discover_wave_stream_pcm, render_wave_stream_track_wav, WaveStreamDiscovery,
    },
};
use crate::render::{Action, CycleEvent, RenderOptions};
use crate::WaveBank;
use formatkit_core::{Error, Result};
use serde::{Deserialize, Serialize};
use ws_rom::{BankState, RomGeometry};

pub use crate::drivers::common::PREVIEW_MAX_EVENTS;

/// Default WonderSwan VBlank frame length in CPU cycles (159 scanlines * 256 cycles).
pub const DEFAULT_CYCLES_PER_TICK: u64 = 40_704;
/// WonderSwan scanline length in CPU cycles (WSdev Timing).
const CYCLES_PER_SCANLINE: u64 = 256;
/// Maximum chained voice descriptors followed per voice trigger.
const MAX_VOICE_CHAIN: usize = 64;
/// Maximum raw track-table entries scanned during discovery.
const MAX_SCANNED_TRACK_ENTRIES: usize = 512;
/// Per-fetch cell limit during bounded preview synthesis (prevents CPU DoS on pathological loops).
const PREVIEW_MAX_CELLS_PER_TICK: usize = 512;
/// Default render duration when caller passes `<= 0.0` or non-finite seconds.
pub const DEFAULT_MAX_SECONDS: f32 = 30.0;
/// Minimum clamped render duration in seconds.
pub const MIN_RENDER_SECONDS: f32 = 1.0;
/// Maximum clamped render duration in seconds.
pub const MAX_RENDER_SECONDS: f32 = 180.0;
/// Brief tail (in VBlank ticks) appended after all slots finish so SFX release cleanly.
const SILENCE_TAIL_TICKS: u32 = 15;

/// One playable song or sound-effect group discovered in a ROM's sound table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredTrack {
    pub index: usize,
    pub name: String,
    pub offset: usize,
    pub first_track: u16,
    pub track_count: u16,
    pub channels: Vec<u8>,
    pub estimated_seconds: f32,
    pub kind: String,
}

/// Complete sound-driver discovery report for a ROM image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundDiscovery {
    pub driver: String,
    pub driver_label: String,
    pub segment_file_offset: usize,
    pub data_segment: u16,
    pub tracks: Vec<DiscoveredTrack>,
}

#[derive(Debug, Clone, Copy)]
struct RawTrackEntry {
    track_index: u16,
    slot: u16,
    channel: u8,
    sequence_offset: u16,
}

fn driver_label(disc: &SdkDiscovery) -> &'static str {
    if disc.bank_directory.is_some() {
        return "Extended SDK 2-byte-cell (banked ROM1)";
    }
    match disc.fetch_variant {
        FetchVariant::NearJumps => "Standard SDK 2-byte-cell (near jumps)",
        FetchVariant::ShortJumps => "Standard SDK 2-byte-cell (short jumps)",
        FetchVariant::JumpTable => "Extended SDK 2-byte-cell (jump table)",
        FetchVariant::Unknown => "Standard SDK 2-byte-cell",
    }
}

type BankedTrackSlot = (u16, u8, u16, u8);

/// True when an SDK sequence stream terminates (`0xFF`) within its initial setup
/// cells without playing any audible note or branching/looping.
fn is_sdk_immediate_stop_stub(seg: &[u8], seq_off: u16) -> bool {
    let mut pos = usize::from(seq_off).saturating_add(4);
    for _ in 0..16 {
        let Some(&op) = seg.get(pos) else {
            return true;
        };
        if op == 0xff {
            return true;
        }
        if op < 0xa0 {
            if (op & 0x0f) < 0x0c {
                return false;
            }
        } else if matches!(op, 0xa9 | 0xac | 0xad | 0xb0..=0xbf) {
            return false;
        }
        pos = pos.saturating_add(2);
    }
    false
}

/// Basic sanity check that `seq_off` does not point at an x86 NOP sled.
fn looks_like_x86_nop_sled(seg: &[u8], seq_off: u16) -> bool {
    let pos = usize::from(seq_off);
    seg.get(pos..pos.saturating_add(4)) == Some(&[0x90, 0x90, 0x90, 0x90])
}

fn scan_sdk_banked_tracks(
    rom: &[u8],
    disc: &SdkDiscovery,
    dir: &BankDirectory,
) -> Vec<(DiscoveredTrack, Vec<BankedTrackSlot>)> {
    let stride = disc.link.slot_stride;
    let bank_count = rom.len() / 0x10000;
    if stride == 0 || bank_count == 0 {
        return Vec::new();
    }

    let mut tracks = Vec::new();
    let mut bgm_num = 0usize;
    let mut sfx_num = 0usize;
    let mut prev_threshold = 0u16;

    match dir.mode {
        BankTableMode::PointerTable => {
            for entry in &dir.entries {
                if tracks.len() >= MAX_SCANNED_TRACK_ENTRIES {
                    break;
                }
                let bank_file = (usize::from(entry.bank) % bank_count) * 0x10000;
                let Some(bdata) = rom.get(bank_file..bank_file + 0x10000) else {
                    prev_threshold = entry.threshold;
                    continue;
                };
                let max_in_bank = if entry.threshold == 0xffff {
                    MAX_SCANNED_TRACK_ENTRIES
                } else {
                    usize::from(entry.threshold.saturating_sub(prev_threshold))
                };
                for local_idx in 0..max_in_bank {
                    if tracks.len() >= MAX_SCANNED_TRACK_ENTRIES {
                        break;
                    }
                    let ptr_pos = usize::from(entry.table_offset).saturating_add(local_idx * 2);
                    if ptr_pos + 2 > bdata.len() {
                        break;
                    }
                    let song_ptr = u16::from_le_bytes([bdata[ptr_pos], bdata[ptr_pos + 1]]);
                    let song_pos = usize::from(song_ptr);
                    if song_ptr == 0 || song_pos.saturating_add(6) > bdata.len() {
                        break;
                    }
                    let first_slot = u16::from_le_bytes([bdata[song_pos], bdata[song_pos + 1]]);
                    let first_flags =
                        u16::from_le_bytes([bdata[song_pos + 2], bdata[song_pos + 3]]);
                    let first_seq = u16::from_le_bytes([bdata[song_pos + 4], bdata[song_pos + 5]]);
                    if !first_slot.is_multiple_of(stride)
                        || first_slot / stride >= 8
                        || first_flags > 0xff
                        || first_seq <= song_ptr
                        || !(first_seq - song_ptr).is_multiple_of(6)
                    {
                        break;
                    }
                    let ntracks = usize::from((first_seq - song_ptr) / 6);
                    if ntracks == 0 || ntracks > 8 {
                        break;
                    }
                    let mut slots = Vec::with_capacity(ntracks);
                    let mut channels = Vec::with_capacity(ntracks);
                    let mut valid = true;
                    for t in 0..ntracks {
                        let tp = song_pos + t * 6;
                        if tp + 6 > bdata.len() {
                            valid = false;
                            break;
                        }
                        let so = u16::from_le_bytes([bdata[tp], bdata[tp + 1]]);
                        let fl = u16::from_le_bytes([bdata[tp + 2], bdata[tp + 3]]);
                        let sq = u16::from_le_bytes([bdata[tp + 4], bdata[tp + 5]]);
                        if !so.is_multiple_of(stride)
                            || so / stride >= 8
                            || fl > 0xff
                            || sq == 0
                            || usize::from(sq).saturating_add(6) > bdata.len()
                        {
                            valid = false;
                            break;
                        }
                        slots.push((so, fl as u8, sq, entry.bank));
                        channels.push((fl as u8) & 3);
                    }
                    if !valid {
                        break;
                    }
                    if slots
                        .iter()
                        .all(|&(_, _, sq, _)| is_sdk_immediate_stop_stub(bdata, sq))
                    {
                        continue;
                    }
                    channels.sort_unstable();
                    channels.dedup();
                    let is_sfx = (first_slot / stride >= 4) && ntracks == 1;
                    let (kind, name, estimated_seconds) = if is_sfx {
                        sfx_num += 1;
                        ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
                    } else {
                        bgm_num += 1;
                        ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
                    };
                    tracks.push((
                        DiscoveredTrack {
                            index: tracks.len(),
                            name,
                            offset: bank_file.saturating_add(usize::from(first_seq)),
                            first_track: prev_threshold.saturating_add(local_idx as u16),
                            track_count: ntracks as u16,
                            channels,
                            estimated_seconds,
                            kind,
                        },
                        slots,
                    ));
                }
                prev_threshold = entry.threshold;
            }
        }
        BankTableMode::TrackTable => {
            #[derive(Clone, Copy)]
            struct BankedRawEntry {
                track_index: u16,
                slot_off: u16,
                slot: u16,
                flags: u8,
                channel: u8,
                sequence_offset: u16,
                bank: u8,
                bank_file: usize,
            }
            let max_raw_entries = MAX_SCANNED_TRACK_ENTRIES * 4;
            let mut raw = Vec::new();
            for entry in &dir.entries {
                if raw.len() >= max_raw_entries {
                    break;
                }
                let bank_file = (usize::from(entry.bank) % bank_count) * 0x10000;
                let Some(bdata) = rom.get(bank_file..bank_file + 0x10000) else {
                    prev_threshold = entry.threshold;
                    continue;
                };
                let max_in_bank = if entry.threshold == 0xffff {
                    max_raw_entries
                } else {
                    usize::from(entry.threshold.saturating_sub(prev_threshold))
                };
                for local_idx in 0..max_in_bank {
                    if raw.len() >= max_raw_entries {
                        break;
                    }
                    let pos = usize::from(entry.table_offset).saturating_add(local_idx * 6);
                    if pos + 6 > bdata.len() {
                        break;
                    }
                    let slot_off = u16::from_le_bytes([bdata[pos], bdata[pos + 1]]);
                    let flags = u16::from_le_bytes([bdata[pos + 2], bdata[pos + 3]]);
                    let seq_off = u16::from_le_bytes([bdata[pos + 4], bdata[pos + 5]]);
                    if !slot_off.is_multiple_of(stride) || slot_off / stride >= 8 {
                        break;
                    }
                    if flags > 0xff
                        || seq_off == 0
                        || usize::from(seq_off).saturating_add(6) > bdata.len()
                    {
                        break;
                    }
                    raw.push(BankedRawEntry {
                        track_index: prev_threshold.saturating_add(local_idx as u16),
                        slot_off,
                        slot: slot_off / stride,
                        flags: flags as u8,
                        channel: (flags as u8) & 3,
                        sequence_offset: seq_off,
                        bank: entry.bank,
                        bank_file,
                    });
                }
                prev_threshold = entry.threshold;
            }

            let mut i = 0usize;
            while i < raw.len() && tracks.len() < MAX_SCANNED_TRACK_ENTRIES {
                let first = raw[i];
                let is_sfx_bank = first.slot >= 4;
                let mut end = i + 1;
                while end < raw.len() && (end - i) < 4 {
                    let prev = raw[end - 1];
                    let cur = raw[end];
                    if cur.bank != first.bank
                        || (cur.slot >= 4) != is_sfx_bank
                        || cur.slot <= prev.slot
                    {
                        break;
                    }
                    end += 1;
                }
                let group = &raw[i..end];
                let all_stubs = group.iter().all(|e| {
                    rom.get(e.bank_file..e.bank_file + 0x10000)
                        .is_none_or(|bdata| is_sdk_immediate_stop_stub(bdata, e.sequence_offset))
                });
                if all_stubs {
                    i = end;
                    continue;
                }
                let mut channels: Vec<u8> = group.iter().map(|e| e.channel).collect();
                channels.sort_unstable();
                channels.dedup();
                let slots: Vec<BankedTrackSlot> = group
                    .iter()
                    .map(|e| (e.slot_off, e.flags, e.sequence_offset, e.bank))
                    .collect();
                let is_sfx = is_sfx_bank && group.len() == 1;
                let (kind, name, estimated_seconds) = if is_sfx {
                    sfx_num += 1;
                    ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
                } else {
                    bgm_num += 1;
                    ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
                };
                tracks.push((
                    DiscoveredTrack {
                        index: tracks.len(),
                        name,
                        offset: first
                            .bank_file
                            .saturating_add(usize::from(first.sequence_offset)),
                        first_track: first.track_index,
                        track_count: group.len() as u16,
                        channels,
                        estimated_seconds,
                        kind,
                    },
                    slots,
                ));
                i = end;
            }
        }
    }
    tracks
}

fn scan_sdk_tracks_in_segment(
    rom: &[u8],
    disc: &SdkDiscovery,
    seq_seg_off: usize,
    tracks: &mut Vec<DiscoveredTrack>,
    bgm_num: &mut usize,
    sfx_num: &mut usize,
) {
    if seq_seg_off >= rom.len() {
        return;
    }
    let seg_end = seq_seg_off.saturating_add(0x10000).min(rom.len());
    let seq_seg = &rom[seq_seg_off..seg_end];
    let stride = disc.link.slot_stride;
    if stride == 0 {
        return;
    }

    let mut raw = Vec::new();
    let table_start = usize::from(disc.link.track_table);
    let mut pos = table_start;
    let mut min_seq_after_table = usize::MAX;
    let remaining_budget = MAX_SCANNED_TRACK_ENTRIES.saturating_sub(tracks.len());
    for idx in 0..remaining_budget {
        if pos.saturating_add(6) > seq_seg.len() || pos.saturating_add(6) > min_seq_after_table {
            break;
        }
        let slot_off = u16::from_le_bytes([seq_seg[pos], seq_seg[pos + 1]]);
        let flags = u16::from_le_bytes([seq_seg[pos + 2], seq_seg[pos + 3]]);
        let seq_off = u16::from_le_bytes([seq_seg[pos + 4], seq_seg[pos + 5]]);
        if !slot_off.is_multiple_of(stride) || slot_off / stride >= 8 {
            break;
        }
        if flags > 0xff || seq_off == 0 || usize::from(seq_off).saturating_add(6) > seq_seg.len() {
            break;
        }
        let seq_pos = usize::from(seq_off);
        // Stop if a candidate tail entry points into the track table itself or into an x86 NOP sled.
        if (seq_pos >= table_start && seq_pos < pos + 6)
            || looks_like_x86_nop_sled(seq_seg, seq_off)
        {
            break;
        }
        if seq_pos > table_start && seq_pos < min_seq_after_table {
            min_seq_after_table = seq_pos;
        }
        raw.push(RawTrackEntry {
            track_index: idx as u16,
            slot: slot_off / stride,
            channel: (flags as u8) & 3,
            sequence_offset: seq_off,
        });
        pos += 6;
    }

    // Group consecutive track entries into playable songs/SFX.
    // A new group begins when slot index wraps/repeats, crosses the BGM (0..3) /
    // SFX (4..7) boundary, or reaches 4 tracks.
    let mut i = 0usize;
    while i < raw.len() && tracks.len() < MAX_SCANNED_TRACK_ENTRIES {
        let first = raw[i];
        let is_sfx_bank = first.slot >= 4;
        let mut end = i + 1;
        while end < raw.len() && (end - i) < 4 {
            let prev = raw[end - 1];
            let cur = raw[end];
            if (cur.slot >= 4) != is_sfx_bank || cur.slot <= prev.slot {
                break;
            }
            end += 1;
        }
        let group = &raw[i..end];
        if group
            .iter()
            .all(|e| is_sdk_immediate_stop_stub(seq_seg, e.sequence_offset))
        {
            i = end;
            continue;
        }
        let mut channels: Vec<u8> = group.iter().map(|e| e.channel).collect();
        channels.sort_unstable();
        channels.dedup();

        let is_sfx = is_sfx_bank && group.len() == 1;
        let (kind, name, estimated_seconds) = if is_sfx {
            *sfx_num += 1;
            ("sfx".to_owned(), format!("SFX {:02}", *sfx_num), 3.0f32)
        } else {
            *bgm_num += 1;
            ("bgm".to_owned(), format!("BGM {:02}", *bgm_num), 30.0f32)
        };

        tracks.push(DiscoveredTrack {
            index: tracks.len(),
            name,
            offset: seq_seg_off.saturating_add(usize::from(first.sequence_offset)),
            first_track: first.track_index,
            track_count: group.len() as u16,
            channels,
            estimated_seconds,
            kind,
        });
        i = end;
    }
}

fn scan_sdk_song_directory(
    rom: &[u8],
    disc: &SdkDiscovery,
    dir_off: u16,
) -> Vec<(DiscoveredTrack, Vec<BankedTrackSlot>)> {
    let stride = disc.link.slot_stride;
    if stride == 0 {
        return Vec::new();
    }
    let seq_seg_off = disc.sequence_segment_offset(rom.len());
    if seq_seg_off >= rom.len() {
        return Vec::new();
    }
    let seg_end = seq_seg_off.saturating_add(0x10000).min(rom.len());
    let seq_seg = &rom[seq_seg_off..seg_end];

    let mut tracks = Vec::new();
    let mut seen_ptrs = Vec::new();
    let mut bgm_num = 0usize;
    let mut sfx_num = 0usize;

    for idx in 0..MAX_SCANNED_TRACK_ENTRIES {
        let pos = usize::from(dir_off).saturating_add(idx.saturating_mul(4));
        if pos.saturating_add(4) > seq_seg.len() {
            break;
        }
        let cnt = u16::from_le_bytes([seq_seg[pos], seq_seg[pos + 1]]);
        let ptr = u16::from_le_bytes([seq_seg[pos + 2], seq_seg[pos + 3]]);
        if cnt == 0xffff || cnt > 8 {
            break;
        }
        if cnt == 0 || seen_ptrs.contains(&(cnt, ptr)) {
            continue;
        }
        let mut slots = Vec::with_capacity(usize::from(cnt));
        let mut channels = Vec::with_capacity(usize::from(cnt));
        let mut valid = true;
        for t in 0..usize::from(cnt) {
            let tp = usize::from(ptr).saturating_add(t * 6);
            if tp.saturating_add(6) > seq_seg.len() {
                valid = false;
                break;
            }
            let so = u16::from_le_bytes([seq_seg[tp], seq_seg[tp + 1]]);
            let fl = u16::from_le_bytes([seq_seg[tp + 2], seq_seg[tp + 3]]);
            let sq = u16::from_le_bytes([seq_seg[tp + 4], seq_seg[tp + 5]]);
            if !so.is_multiple_of(stride) || so / stride >= 8 || fl > 0xff {
                valid = false;
                break;
            }
            if sq == 0 {
                continue;
            }
            if usize::from(sq).saturating_add(6) > seq_seg.len() {
                valid = false;
                break;
            }
            slots.push((so, fl as u8, sq, 0));
            channels.push((fl as u8) & 3);
        }
        if !valid || slots.is_empty() {
            continue;
        }
        if slots
            .iter()
            .all(|&(_, _, sq, _)| is_sdk_immediate_stop_stub(seq_seg, sq))
        {
            continue;
        }
        seen_ptrs.push((cnt, ptr));
        channels.sort_unstable();
        channels.dedup();
        let first_slot = slots[0].0;
        let first_seq = slots[0].2;
        let is_sfx = (first_slot / stride >= 4) && slots.len() == 1;
        let (kind, name, estimated_seconds) = if is_sfx {
            sfx_num += 1;
            ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 3.0f32)
        } else {
            bgm_num += 1;
            ("bgm".to_owned(), format!("BGM {bgm_num:02}"), 30.0f32)
        };
        tracks.push((
            DiscoveredTrack {
                index: tracks.len(),
                name,
                offset: seq_seg_off.saturating_add(usize::from(first_seq)),
                first_track: idx as u16,
                track_count: slots.len() as u16,
                channels,
                estimated_seconds,
                kind,
            },
            slots,
        ));
    }
    tracks
}

fn scan_sdk_tracks(rom: &[u8], disc: &SdkDiscovery) -> Vec<DiscoveredTrack> {
    let mut tracks = Vec::new();
    let mut bgm_num = 0usize;
    let mut sfx_num = 0usize;
    let mut seen_offsets = Vec::new();
    for seg in disc.all_sequence_segments() {
        if tracks.len() >= MAX_SCANNED_TRACK_ENTRIES {
            break;
        }
        let seq_seg_off = disc.segment_offset_for(rom.len(), seg);
        if seen_offsets.contains(&seq_seg_off) {
            continue;
        }
        seen_offsets.push(seq_seg_off);
        scan_sdk_tracks_in_segment(
            rom,
            disc,
            seq_seg_off,
            &mut tracks,
            &mut bgm_num,
            &mut sfx_num,
        );
    }
    tracks
}

#[allow(clippy::large_enum_variant)]
enum DetectedDriver {
    Soundil(SoundIlDiscovery),
    MusicChunk(MusicChunkDiscovery),
    Sdk(SdkDiscovery),
    FarPsg(FarPsgDiscovery),
    TablePsg(TablePsgDiscovery),
    CmdPsg(CmdPsgDiscovery),
    CompactPsg(CompactPsgDiscovery),
    DmaPsg(DmaPsgDiscovery),
    CompactV2Psg(CompactV2Discovery),
    FarTablePsg(FarTablePsgDiscovery),
    VoicePsg(VoicePsgDiscovery),
    BankedSeqPsg(BankedSeqPsgDiscovery),
    ArcPsg(ArcPsgDiscovery),
    EarlyPsg(EarlyPsgDiscovery),
    SunPsg(SunPsgDiscovery),
    PcmDmaPsg(PcmDmaPsgDiscovery),
    ActionDmaPsg(ActionDmaPsgDiscovery),
    DpcmStream(DpcmStreamDiscovery),
    Slot8EnvPsg(Slot8EnvDiscovery),
    QuadRecordPsg(QuadRecordDiscovery),
    Dual4Psg(Dual4Discovery),
    Banked5BytePsg(Banked5ByteDiscovery),
    FarSlot8Psg(FarSlot8Discovery),
    StreamPcm(StreamPcmDiscovery),
    FlagPsg(FlagPsgDiscovery),
    AdsrPsg(AdsrPsgDiscovery),
    WaveStreamPcm(WaveStreamDiscovery),
    NoteDmaPsg(NoteDmaDiscovery),
    Slot8Psg(Slot8PsgDiscovery),
    PairPsg(PairPsgDiscovery),
    MidiPsg(MidiPsgDiscovery),
    StreamPsg(StreamPsgDiscovery),
    PcmTable(PcmTableDiscovery),
}

/// Single shared driver-detection ladder: magic-header formats first, then SDK,
/// then x86-opcode PSG and PCM drivers.
fn detect_driver(rom: &[u8]) -> Result<DetectedDriver> {
    if rom.is_empty() {
        return Err(Error::Malformed("ROM image is empty".into()));
    }
    if let Ok(disc) = discover_soundil(rom) {
        return Ok(DetectedDriver::Soundil(disc));
    }
    if let Ok(disc) = discover_music_chunk_psg(rom) {
        return Ok(DetectedDriver::MusicChunk(disc));
    }
    if let Ok(disc) = discover_sdk_link(rom) {
        return Ok(DetectedDriver::Sdk(disc));
    }
    if let Ok(disc) = discover_far_psg(rom) {
        return Ok(DetectedDriver::FarPsg(disc));
    }
    if let Ok(disc) = discover_table_psg(rom) {
        return Ok(DetectedDriver::TablePsg(disc));
    }
    if let Ok(disc) = discover_cmd_psg(rom) {
        return Ok(DetectedDriver::CmdPsg(disc));
    }
    if let Ok(disc) = discover_compact_psg(rom) {
        return Ok(DetectedDriver::CompactPsg(disc));
    }
    if let Ok(disc) = discover_dma_psg(rom) {
        return Ok(DetectedDriver::DmaPsg(disc));
    }
    if let Ok(disc) = discover_compact_v2_psg(rom) {
        return Ok(DetectedDriver::CompactV2Psg(disc));
    }
    if let Ok(disc) = discover_far_table_psg(rom) {
        return Ok(DetectedDriver::FarTablePsg(disc));
    }
    if let Ok(disc) = discover_voice_psg(rom) {
        return Ok(DetectedDriver::VoicePsg(disc));
    }
    if let Ok(disc) = discover_banked_seq_psg(rom) {
        return Ok(DetectedDriver::BankedSeqPsg(disc));
    }
    if let Ok(disc) = discover_arc_psg(rom) {
        return Ok(DetectedDriver::ArcPsg(disc));
    }
    if let Ok(disc) = discover_early_psg(rom) {
        return Ok(DetectedDriver::EarlyPsg(disc));
    }
    if let Ok(disc) = discover_sun_psg(rom) {
        return Ok(DetectedDriver::SunPsg(disc));
    }
    if let Ok(disc) = discover_pcm_dma_psg(rom) {
        return Ok(DetectedDriver::PcmDmaPsg(disc));
    }
    if let Ok(disc) = discover_action_dma_psg(rom) {
        return Ok(DetectedDriver::ActionDmaPsg(disc));
    }
    if let Ok(disc) = discover_dpcm_stream(rom) {
        return Ok(DetectedDriver::DpcmStream(disc));
    }
    if let Ok(disc) = discover_slot8_env_psg(rom) {
        return Ok(DetectedDriver::Slot8EnvPsg(disc));
    }
    if let Ok(disc) = discover_quad_record_psg(rom) {
        return Ok(DetectedDriver::QuadRecordPsg(disc));
    }
    if let Ok(disc) = discover_dual4_psg(rom) {
        return Ok(DetectedDriver::Dual4Psg(disc));
    }
    if let Ok(disc) = discover_banked_5byte_psg(rom) {
        return Ok(DetectedDriver::Banked5BytePsg(disc));
    }
    if let Ok(disc) = discover_far_slot8_psg(rom) {
        return Ok(DetectedDriver::FarSlot8Psg(disc));
    }
    if let Ok(disc) = discover_stream_pcm(rom) {
        return Ok(DetectedDriver::StreamPcm(disc));
    }
    if let Ok(disc) = discover_flag_psg(rom) {
        return Ok(DetectedDriver::FlagPsg(disc));
    }
    if let Ok(disc) = discover_adsr_psg(rom) {
        return Ok(DetectedDriver::AdsrPsg(disc));
    }
    if let Ok(disc) = discover_wave_stream_pcm(rom) {
        return Ok(DetectedDriver::WaveStreamPcm(disc));
    }
    if let Ok(disc) = discover_note_dma_psg(rom) {
        return Ok(DetectedDriver::NoteDmaPsg(disc));
    }
    if let Some(disc) = discover_slot8_psg(rom) {
        return Ok(DetectedDriver::Slot8Psg(disc));
    }
    if let Some(disc) = discover_pair_psg(rom) {
        return Ok(DetectedDriver::PairPsg(disc));
    }
    if let Some(disc) = discover_midi_psg(rom) {
        return Ok(DetectedDriver::MidiPsg(disc));
    }
    if let Some(disc) = discover_stream_psg(rom) {
        return Ok(DetectedDriver::StreamPsg(disc));
    }
    if let Some(disc) = discover_pcm_table(rom) {
        return Ok(DetectedDriver::PcmTable(disc));
    }
    Err(Error::Malformed(
        "no supported WonderSwan sound driver found".into(),
    ))
}

/// Auto-detect a supported WonderSwan sound driver in `rom` and enumerate its
/// playable tracks.
pub fn discover_rom_sound(rom: &[u8]) -> Result<SoundDiscovery> {
    let driver = detect_driver(rom)?;
    Ok(discovery_for_driver(rom, &driver))
}

fn discovery_for_driver(rom: &[u8], driver: &DetectedDriver) -> SoundDiscovery {
    match driver {
        DetectedDriver::Soundil(disc) => SoundDiscovery {
            driver: "ws.sound.soundil".to_owned(),
            driver_label: "SoundIL FRMD/FRSI PSG (4-ch)".to_owned(),
            segment_file_offset: disc.frsi_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::MusicChunk(disc) => SoundDiscovery {
            driver: "ws.sound.music-chunk".to_owned(),
            driver_label: "Chunk-header 4-channel PSG (MUSIC chunks)".to_owned(),
            segment_file_offset: disc.pitch_table_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::Sdk(disc) => {
            let tracks = if let Some(dir) = &disc.bank_directory {
                scan_sdk_banked_tracks(rom, disc, dir)
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect()
            } else if let Some(dir_off) = disc.song_directory {
                scan_sdk_song_directory(rom, disc, dir_off)
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect()
            } else {
                scan_sdk_tracks(rom, disc)
            };
            SoundDiscovery {
                driver: "ws.sound.sdk".to_owned(),
                driver_label: driver_label(disc).to_owned(),
                segment_file_offset: disc.segment_file_offset,
                data_segment: disc.data_segment,
                tracks,
            }
        }
        DetectedDriver::FarPsg(disc) => SoundDiscovery {
            driver: "ws.sound.far-psg".to_owned(),
            driver_label: "Far-pointer envelope PSG (3-ch BGM + 1-ch SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::TablePsg(disc) => SoundDiscovery {
            driver: "ws.sound.table-psg".to_owned(),
            driver_label: "Fixed-record ADSR table PSG (4-ch BGM/SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::CmdPsg(disc) => SoundDiscovery {
            driver: "ws.sound.cmd-psg".to_owned(),
            driver_label: "Command-table 4-channel PSG (6-slot VBlank)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::CompactPsg(disc) => SoundDiscovery {
            driver: "ws.sound.compact-psg".to_owned(),
            driver_label: "Compact 4-channel PSG (3-ch wave + 1-ch noise)".to_owned(),
            segment_file_offset: disc.driver_seg_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::DmaPsg(disc) => SoundDiscovery {
            driver: "ws.sound.dma-psg".to_owned(),
            driver_label: "VLQ PSG+DMA (4-ch PSG + Ch2 DMA PCM)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::CompactV2Psg(disc) => SoundDiscovery {
            driver: "ws.sound.compact-v2-psg".to_owned(),
            driver_label: "Compact Jump-Table PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.stream_base,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::FarTablePsg(disc) => SoundDiscovery {
            driver: "ws.sound.far-table-psg".to_owned(),
            driver_label: "Far-Table Compact PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.cs_base,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::VoicePsg(disc) => SoundDiscovery {
            driver: "ws.sound.voice-psg".to_owned(),
            driver_label: "Multi-Segment Envelope PSG+Voice (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.drv_file_offset,
            data_segment: disc.drv_seg,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::BankedSeqPsg(disc) => SoundDiscovery {
            driver: "ws.sound.banked-seq-psg".to_owned(),
            driver_label: "Banked ROM0 PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.drv_base,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::ArcPsg(disc) => SoundDiscovery {
            driver: "ws.sound.arc-psg".to_owned(),
            driver_label: "VLQ Delta-Time PSG+PCM (4-ch BGM)".to_owned(),
            segment_file_offset: disc.drv_base,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::EarlyPsg(disc) => SoundDiscovery {
            driver: "ws.sound.early-psg".to_owned(),
            driver_label: "Interleaved Channel-Mask PSG+Voice (4-ch)".to_owned(),
            segment_file_offset: disc.data_file_offset,
            data_segment: disc.data_seg,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::SunPsg(disc) => SoundDiscovery {
            driver: "ws.sound.tri-psg".to_owned(),
            driver_label: "ADSR Byte-Stream PSG (4-ch BGM/SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::PcmDmaPsg(disc) => SoundDiscovery {
            driver: "ws.sound.pcm-dma-psg".to_owned(),
            driver_label: "Banked Far-Pointer VLQ PSG+DMA (4-ch PSG + Ch2 DMA PCM)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::ActionDmaPsg(disc) => SoundDiscovery {
            driver: "ws.sound.action-dma-psg".to_owned(),
            driver_label: "4-Byte-Record PSG+DMA (3-ch wave + Ch4 noise)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::DpcmStream(disc) => SoundDiscovery {
            driver: "ws.sound.dpcm-stream".to_owned(),
            driver_label: "Banked 6-bit DPCM / RLE PCM Voice Streamer".to_owned(),
            segment_file_offset: disc.code_seg_offset,
            data_segment: disc.asset_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::Slot8EnvPsg(disc) => SoundDiscovery {
            driver: "ws.sound.slot8-env-psg".to_owned(),
            driver_label: "8-Slot Envelope/Vibrato/Sweep PSG".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::QuadRecordPsg(disc) => SoundDiscovery {
            driver: "ws.sound.quad-record-psg".to_owned(),
            driver_label: "4-Channel Fixed-Record PSG + Ch2 Voice".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::Dual4Psg(disc) => SoundDiscovery {
            driver: "ws.sound.dual4-psg".to_owned(),
            driver_label: "Dual 4-Channel Relative-Pointer PSG (4-BGM + 4-SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::Banked5BytePsg(disc) => SoundDiscovery {
            driver: "ws.sound.banked-5byte-psg".to_owned(),
            driver_label: "5-Byte-Table Multi-Envelope PSG (8-BGM + 8-SFX)".to_owned(),
            segment_file_offset: disc.driver_seg_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::FarSlot8Psg(disc) => SoundDiscovery {
            driver: "ws.sound.far-slot8-psg".to_owned(),
            driver_label: "Far-Pointer 8-Slot ADSR PSG (4-BGM + 4-SFX)".to_owned(),
            segment_file_offset: disc.driver_base,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::StreamPcm(disc) => SoundDiscovery {
            driver: "ws.sound.stream-pcm".to_owned(),
            driver_label: "Banked 12 kHz Streaming PCM (Ch2 Voice)".to_owned(),
            segment_file_offset: disc.dir_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::FlagPsg(disc) => SoundDiscovery {
            driver: "ws.sound.flag-psg".to_owned(),
            driver_label: "Flag-Driven Bytecode PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::AdsrPsg(disc) => SoundDiscovery {
            driver: "ws.sound.adsr-psg".to_owned(),
            driver_label: "ADSR Bytecode PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.data_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::WaveStreamPcm(disc) => SoundDiscovery {
            driver: "ws.sound.wave-stream-pcm".to_owned(),
            driver_label: "4-Bit Wave-RAM Streaming PCM (4-ch 12 kHz)".to_owned(),
            segment_file_offset: disc.driver_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::NoteDmaPsg(disc) => SoundDiscovery {
            driver: "ws.sound.note-dma-psg".to_owned(),
            driver_label: "HBlank Note-Pair PSG + Sound DMA PCM".to_owned(),
            segment_file_offset: disc.pitch_file_offset,
            data_segment: disc.pitch_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::Slot8Psg(disc) => SoundDiscovery {
            driver: "ws.sound.slot8-psg".to_owned(),
            driver_label: "8-slot envelope PSG (4-ch BGM + 4-ch SFX)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::PairPsg(disc) => SoundDiscovery {
            driver: "ws.sound.pair-psg".to_owned(),
            driver_label: "2-byte-pair 4-channel envelope PSG".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::MidiPsg(disc) => SoundDiscovery {
            driver: "ws.sound.midi-psg".to_owned(),
            driver_label: "SMF MIDI 4-channel PSG".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::StreamPsg(disc) => SoundDiscovery {
            driver: "ws.sound.stream-psg".to_owned(),
            driver_label: "Wavetable-stream 4-channel PSG + Ch2 PCM".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: disc.data_segment,
            tracks: disc.to_discovered_tracks(),
        },
        DetectedDriver::PcmTable(disc) => SoundDiscovery {
            driver: "ws.sound.pcm-table".to_owned(),
            driver_label: "Banked Ch2 PCM sample table (12 kHz)".to_owned(),
            segment_file_offset: disc.segment_file_offset,
            data_segment: 0,
            tracks: disc.to_discovered_tracks(),
        },
    }
}

/// Reusable sound-driver discovery session for batch rendering multiple tracks
/// from the same ROM without re-scanning all 33 drivers per track.
pub struct RomSoundSession {
    driver: DetectedDriver,
    discovery: SoundDiscovery,
}

impl RomSoundSession {
    /// Detect the ROM's sound driver once and enumerate its playable tracks.
    pub fn open(rom: &[u8]) -> Result<Self> {
        let driver = detect_driver(rom)?;
        let discovery = discovery_for_driver(rom, &driver);
        Ok(Self { driver, discovery })
    }

    /// Borrow the discovered driver metadata and track list.
    pub fn discovery(&self) -> &SoundDiscovery {
        &self.discovery
    }

    /// Synthesize a single track using default listening options (DC blocking
    /// enabled, all 4 channels active, automatic 2.0s fade-out on long tracks
    /// `>= 10s` that reach `max_seconds`).
    pub fn render_track_wav(
        &self,
        rom: &[u8],
        track_index: usize,
        max_seconds: f32,
    ) -> Result<Vec<u8>> {
        let clamped = clamp_render_seconds(max_seconds);
        let ctx = RenderContext {
            options: RenderOptions::preview(),
            auto_fade: true,
            max_seconds: clamped,
        };
        render_detected_driver_track(&self.driver, rom, track_index, clamped, ctx)
    }

    /// Synthesize a single track with explicit fade-out duration (seconds) and
    /// 4-bit PSG channel enable mask (`0x0F` = all 4 channels).
    pub fn render_track_wav_with_options(
        &self,
        rom: &[u8],
        track_index: usize,
        max_seconds: f32,
        fade_out_seconds: f32,
        channel_mask: u8,
    ) -> Result<Vec<u8>> {
        let clamped = clamp_render_seconds(max_seconds);
        let fade = if fade_out_seconds.is_finite() && fade_out_seconds > 0.0 {
            fade_out_seconds.min(clamped)
        } else {
            0.0
        };
        let ctx = RenderContext {
            options: RenderOptions {
                dc_block: true,
                fade_out_seconds: fade,
                channel_mask: channel_mask & 0x0F,
            },
            auto_fade: false,
            max_seconds: clamped,
        };
        render_detected_driver_track(&self.driver, rom, track_index, clamped, ctx)
    }
}

/// Clamp `max_seconds` to a safe, bounded duration for WASM/native rendering.
pub fn clamp_render_seconds(max_seconds: f32) -> f32 {
    if !max_seconds.is_finite() || max_seconds <= 0.0 {
        DEFAULT_MAX_SECONDS
    } else {
        max_seconds.clamp(MIN_RENDER_SECONDS, MAX_RENDER_SECONDS)
    }
}

/// Synthesize a single discovered track from `rom` into a 16-bit stereo 24 kHz
/// PCM WAV buffer, clamped safely to `1.0..=180.0` seconds (default `30.0`).
///
/// Applies the DC-blocking high-pass filter and an automatic `2.0s` smooth
/// fade-out when a long preview (`>= 10s`) reaches `max_seconds`.
pub fn render_rom_track_wav(rom: &[u8], track_index: usize, max_seconds: f32) -> Result<Vec<u8>> {
    let driver = detect_driver(rom)?;
    let clamped = clamp_render_seconds(max_seconds);
    let ctx = RenderContext {
        options: RenderOptions::preview(),
        auto_fade: true,
        max_seconds: clamped,
    };
    render_detected_driver_track(&driver, rom, track_index, clamped, ctx)
}

/// Synthesize a single discovered track from `rom` with explicit fade-out
/// duration (in seconds, `0.0` = no fade) and 4-bit PSG channel enable mask
/// (`bit 0..=3` = Ch1..=Ch4, `0x0F` = all 4 channels enabled).
pub fn render_rom_track_wav_with_options(
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
    fade_out_seconds: f32,
    channel_mask: u8,
) -> Result<Vec<u8>> {
    let driver = detect_driver(rom)?;
    let clamped = clamp_render_seconds(max_seconds);
    let fade = if fade_out_seconds.is_finite() && fade_out_seconds > 0.0 {
        fade_out_seconds.min(clamped)
    } else {
        0.0
    };
    let ctx = RenderContext {
        options: RenderOptions {
            dc_block: true,
            fade_out_seconds: fade,
            channel_mask: channel_mask & 0x0F,
        },
        auto_fade: false,
        max_seconds: clamped,
    };
    render_detected_driver_track(&driver, rom, track_index, clamped, ctx)
}

fn render_detected_driver_track(
    driver: &DetectedDriver,
    rom: &[u8],
    track_index: usize,
    max_seconds: f32,
    ctx: RenderContext,
) -> Result<Vec<u8>> {
    with_render_context(ctx, || {
        let disc = match driver {
            DetectedDriver::Soundil(sil_disc) => {
                return render_soundil_track_wav(rom, sil_disc, track_index, max_seconds);
            }
            DetectedDriver::MusicChunk(chunk_disc) => {
                return render_music_chunk_track_wav(rom, chunk_disc, track_index, max_seconds);
            }
            DetectedDriver::Sdk(disc) => disc,
            DetectedDriver::FarPsg(far_disc) => {
                return render_far_psg_track_wav(rom, far_disc, track_index, max_seconds);
            }
            DetectedDriver::TablePsg(table_disc) => {
                return render_table_psg_track_wav(rom, table_disc, track_index, max_seconds);
            }
            DetectedDriver::CmdPsg(cmd_disc) => {
                return render_cmd_psg_track_wav(rom, cmd_disc, track_index, max_seconds);
            }
            DetectedDriver::CompactPsg(compact_disc) => {
                return render_compact_psg_track_wav(rom, compact_disc, track_index, max_seconds);
            }
            DetectedDriver::DmaPsg(dma_disc) => {
                return render_dma_psg_track_wav(rom, dma_disc, track_index, max_seconds);
            }
            DetectedDriver::CompactV2Psg(cv2_disc) => {
                return render_compact_v2_psg_track_wav(rom, cv2_disc, track_index, max_seconds);
            }
            DetectedDriver::FarTablePsg(ft_disc) => {
                return render_far_table_psg_track_wav(rom, ft_disc, track_index, max_seconds);
            }
            DetectedDriver::VoicePsg(v_disc) => {
                return render_voice_psg_track_wav(rom, v_disc, track_index, max_seconds);
            }
            DetectedDriver::BankedSeqPsg(bs_disc) => {
                return render_banked_seq_psg_track_wav(rom, bs_disc, track_index, max_seconds);
            }
            DetectedDriver::ArcPsg(arc_disc) => {
                return render_arc_psg_track_wav(rom, arc_disc, track_index, max_seconds);
            }
            DetectedDriver::EarlyPsg(early_disc) => {
                return render_early_psg_track_wav(rom, early_disc, track_index, max_seconds);
            }
            DetectedDriver::SunPsg(sun_disc) => {
                return render_sun_psg_track_wav(rom, sun_disc, track_index, max_seconds);
            }
            DetectedDriver::PcmDmaPsg(pcm_disc) => {
                return render_pcm_dma_psg_track_wav(rom, pcm_disc, track_index, max_seconds);
            }
            DetectedDriver::ActionDmaPsg(act_disc) => {
                return render_action_dma_psg_track_wav(rom, act_disc, track_index, max_seconds);
            }
            DetectedDriver::DpcmStream(d_disc) => {
                return render_dpcm_stream_track_wav(rom, d_disc, track_index, max_seconds);
            }
            DetectedDriver::Slot8EnvPsg(se_disc) => {
                return render_slot8_env_track_wav(rom, se_disc, track_index, max_seconds);
            }
            DetectedDriver::QuadRecordPsg(qr_disc) => {
                return render_quad_record_track_wav(rom, qr_disc, track_index, max_seconds);
            }
            DetectedDriver::Dual4Psg(d4_disc) => {
                return render_dual4_track_wav(rom, d4_disc, track_index, max_seconds);
            }
            DetectedDriver::Banked5BytePsg(b5_disc) => {
                return render_banked_5byte_track_wav(rom, b5_disc, track_index, max_seconds);
            }
            DetectedDriver::FarSlot8Psg(fs8_disc) => {
                return render_far_slot8_track_wav(rom, fs8_disc, track_index, max_seconds);
            }
            DetectedDriver::StreamPcm(sp_disc) => {
                return render_stream_pcm_track_wav(rom, sp_disc, track_index, max_seconds);
            }
            DetectedDriver::FlagPsg(fp_disc) => {
                return render_flag_psg_track_wav(rom, fp_disc, track_index, max_seconds);
            }
            DetectedDriver::AdsrPsg(ap_disc) => {
                return render_adsr_psg_track_wav(rom, ap_disc, track_index, max_seconds);
            }
            DetectedDriver::WaveStreamPcm(ws_disc) => {
                return render_wave_stream_track_wav(rom, ws_disc, track_index, max_seconds);
            }
            DetectedDriver::NoteDmaPsg(nd_disc) => {
                return render_note_dma_track_wav(rom, nd_disc, track_index, max_seconds);
            }
            DetectedDriver::Slot8Psg(s8_disc) => {
                return render_slot8_psg_track_wav(rom, s8_disc, track_index, max_seconds);
            }
            DetectedDriver::PairPsg(pair_disc) => {
                return render_pair_psg_track_wav(rom, pair_disc, track_index, max_seconds);
            }
            DetectedDriver::MidiPsg(midi_disc) => {
                return render_midi_psg_track_wav(rom, midi_disc, track_index, max_seconds);
            }
            DetectedDriver::StreamPsg(stream_disc) => {
                return render_stream_psg_track_wav(rom, stream_disc, track_index, max_seconds);
            }
            DetectedDriver::PcmTable(pcm_disc) => {
                return render_pcm_table_track_wav(rom, pcm_disc, track_index, max_seconds);
            }
        };
        render_sdk_preview_track(rom, disc, track_index, max_seconds)
    })
}

fn render_sdk_preview_track(
    rom: &[u8],
    disc: &SdkDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let max_ticks = vblank_max_ticks(max_seconds) as u32;

    let code_off = disc.segment_file_offset;
    if code_off >= rom.len() {
        return Err(Error::Malformed(
            "discovered SDK sound segment exceeds ROM length".into(),
        ));
    }
    let code_seg = &rom[code_off..code_off.saturating_add(0x10000).min(rom.len())];

    let mut model = if let Some(dir) = &disc.bank_directory {
        let banked_tracks = scan_sdk_banked_tracks(rom, disc, dir);
        let (_, slots) = banked_tracks.get(track_index).ok_or(Error::InvalidField {
            what: "sound track index",
            value: track_index as u64,
        })?;
        let mut m = SdkDriver::with_banked_rom(disc.link, code_seg, rom, true)?
            .with_max_cells_per_tick(PREVIEW_MAX_CELLS_PER_TICK)
            .with_ignore_missing_voice(true);
        m.reset(0)?;
        m.start_entries(slots)?;
        m
    } else if let Some(dir_off) = disc.song_directory {
        let dir_tracks = scan_sdk_song_directory(rom, disc, dir_off);
        let (_, slots) = dir_tracks.get(track_index).ok_or(Error::InvalidField {
            what: "sound track index",
            value: track_index as u64,
        })?;
        let seq_off = disc.sequence_segment_offset(rom.len());
        if seq_off >= rom.len() {
            return Err(Error::Malformed(
                "discovered SDK sound segment exceeds ROM length".into(),
            ));
        }
        let seq_seg = &rom[seq_off..seq_off.saturating_add(0x10000).min(rom.len())];
        let mut m = SdkDriver::with_sequence_segment(disc.link, code_seg, seq_seg, true)?
            .with_max_cells_per_tick(PREVIEW_MAX_CELLS_PER_TICK)
            .with_ignore_missing_voice(true);
        m.reset(0)?;
        m.start_entries(slots)?;
        m
    } else {
        let tracks = scan_sdk_tracks(rom, disc);
        let track = tracks.get(track_index).ok_or(Error::InvalidField {
            what: "sound track index",
            value: track_index as u64,
        })?;
        let seq_off = disc
            .all_sequence_segments()
            .into_iter()
            .map(|seg| disc.segment_offset_for(rom.len(), seg))
            .find(|&off| track.offset >= off && track.offset < off.saturating_add(0x10000))
            .unwrap_or_else(|| disc.sequence_segment_offset(rom.len()));
        if seq_off >= rom.len() {
            return Err(Error::Malformed(
                "discovered SDK sound segment exceeds ROM length".into(),
            ));
        }
        let seq_seg = &rom[seq_off..seq_off.saturating_add(0x10000).min(rom.len())];
        let mut m = SdkDriver::with_sequence_segment(disc.link, code_seg, seq_seg, true)?
            .with_max_cells_per_tick(PREVIEW_MAX_CELLS_PER_TICK)
            .with_ignore_missing_voice(true);
        m.reset(0)?;
        m.start(track.first_track, track.track_count)?;
        m
    };

    let tick_cycles = DEFAULT_CYCLES_PER_TICK as u32;
    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0u32;
    for t in 0..max_ticks {
        if model.writes.len() >= PREVIEW_MAX_EVENTS {
            break;
        }
        if t > 0 {
            model.advance_hardware(tick_cycles);
        }
        if let Err(err) = model.tick() {
            // If we already captured meaningful audio before hitting an
            // unmodelled edge (e.g. missing voice_table on a late SFX), stop
            // cleanly rather than failing the whole preview.
            if t >= 30 && !model.writes.is_empty() {
                break;
            }
            return Err(err);
        }
        simulated_ticks = t + 1;

        let any_active = (0..8u16).any(|slot| {
            let base = disc
                .link
                .slots
                .wrapping_add(slot.wrapping_mul(disc.link.slot_stride));
            let lo = model.ram[usize::from(base.wrapping_add(field::POSITION))];
            let hi = model.ram[usize::from(base.wrapping_add(field::POSITION).wrapping_add(1))];
            u16::from_le_bytes([lo, hi]) != 0xffff
        });
        let voice_active = model.ram[usize::from(disc.link.globals.voice_active)] != 0;
        if !any_active && !voice_active {
            idle_ticks += 1;
            if idle_ticks >= SILENCE_TAIL_TICKS {
                break;
            }
        } else {
            idle_ticks = 0;
        }
    }

    let total_cycles = u64::from(simulated_ticks)
        .checked_mul(DEFAULT_CYCLES_PER_TICK)
        .ok_or_else(|| Error::Malformed("sound render cycle count overflow".into()))?;

    let mut image = [0u8; 64];
    let mut events = Vec::with_capacity(model.writes.len().min(PREVIEW_MAX_EVENTS));
    for w in &model.writes {
        if events.len() >= PREVIEW_MAX_EVENTS {
            break;
        }
        let cycle = u64::from(w.tick).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        let action = match w.target {
            Target::Port(port) => Action::Write {
                port,
                value: w.value as u8,
            },
            Target::WaveWord(addr) => {
                let Some(offset) = addr
                    .checked_sub(disc.link.wave_ram)
                    .map(usize::from)
                    .filter(|&at| at + 1 < image.len())
                else {
                    continue;
                };
                image[offset] = w.value as u8;
                image[offset + 1] = (w.value >> 8) as u8;
                Action::Waves(WaveBank::decode(&image)?)
            }
        };
        events.push(CycleEvent { cycle, action });
    }

    if !model.voice_triggers.is_empty() {
        append_voice_pcm_events(
            rom,
            code_seg,
            disc.link.voice_table,
            &model.voice_triggers,
            DEFAULT_CYCLES_PER_TICK,
            total_cycles,
            &mut events,
        );
        events.sort_by_key(|e| e.cycle);
    }

    // Release driver RAM and write logs before allocating PCM / WAV buffers.
    drop(model);
    render_events_to_wav(events, total_cycles)
}

fn append_voice_pcm_events(
    rom: &[u8],
    segment: &[u8],
    voice_table: Option<u16>,
    triggers: &[VoiceTrigger],
    cycles_per_tick: u64,
    total_cycles: u64,
    events: &mut Vec<CycleEvent>,
) {
    let Ok(geometry) = RomGeometry::new(rom.len()) else {
        return;
    };
    for (idx, trig) in triggers.iter().enumerate() {
        let next_start = triggers
            .get(idx + 1)
            .map(|t| u64::from(t.tick).saturating_mul(cycles_per_tick))
            .unwrap_or(total_cycles)
            .min(total_cycles);
        let step = u64::from(trig.hblank_reload).max(1) * CYCLES_PER_SCANLINE;
        let mut cycle = u64::from(trig.tick).saturating_mul(cycles_per_tick);
        let mut ptr = trig.pointer;
        let mut bank = trig.bank;
        let mut len = trig.length;
        let mut next = trig.next;
        let mut chains = 0usize;
        while cycle < next_start && events.len() < PREVIEW_MAX_EVENTS {
            if len == 0 {
                if next == 0xffff || chains >= MAX_VOICE_CHAIN {
                    if events.len() + 2 <= PREVIEW_MAX_EVENTS {
                        events.push(CycleEvent {
                            cycle,
                            action: Action::Write {
                                port: 0x94,
                                value: 0,
                            },
                        });
                        events.push(CycleEvent {
                            cycle,
                            action: Action::Write {
                                port: 0x89,
                                value: 0,
                            },
                        });
                    }
                    break;
                }
                let Some(table) = voice_table else { break };
                let entry = usize::from(table.wrapping_add(next.wrapping_mul(8)));
                if entry + 8 > segment.len() {
                    break;
                }
                ptr = u16::from_le_bytes([segment[entry], segment[entry + 1]]);
                bank = segment[entry + 2];
                len = u16::from_le_bytes([segment[entry + 4], segment[entry + 5]]);
                next = u16::from_le_bytes([segment[entry + 6], segment[entry + 7]]);
                chains += 1;
                continue;
            }
            let banks = BankState {
                c2: u16::from(bank),
                ..BankState::RESET
            };
            let phys = 0x20000u32 + u32::from(ptr);
            if let Some(off) = geometry.address_to_file_offset(phys, banks) {
                if let Some(&sample) = rom.get(off) {
                    events.push(CycleEvent {
                        cycle,
                        action: Action::Write {
                            port: 0x89,
                            value: sample,
                        },
                    });
                }
            }
            ptr = ptr.wrapping_add(1);
            len -= 1;
            cycle = cycle.saturating_add(step);
        }
    }
}
