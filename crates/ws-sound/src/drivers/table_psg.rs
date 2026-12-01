//! Fixed-record 4-channel ADSR table PSG sound driver discovery and bounded
//! preview synthesis.
//!
//! Architecture:
//! - 4-channel PSG (WonderSwan channels 1-4, with LFSR noise on channel 4)
//!   driven once per VBlank (`75.47 Hz`, `40,704` CPU cycles/tick).
//! - Driver code segment holds a 256-byte master-volume lookup table, a
//!   4-byte-per-bank segment dispatch table, and a 16-byte-per-entry 4-bit
//!   waveform table.
//! - Each song bank begins with an array of 13-byte descriptors pointing to
//!   four channel streams, a 16-byte-per-entry 4-stage ADSR envelope table,
//!   a 4-byte initial waveform index array, and a BGM/SFX flag.
//! - Each channel stream consists of fixed 4-byte records (`[dur, vol/op, arg_u16]`)
//!   with raw 11-bit WonderSwan period values stored directly in note records.

use crate::hardware::{CPU_HZ, OUTPUT_HZ};
use crate::preview::{
    clamp_render_seconds, DiscoveredTrack, DEFAULT_CYCLES_PER_TICK, MAX_RENDER_SECONDS,
    PREVIEW_MAX_EVENTS,
};
use crate::render::{render_cycles, Action, CounterReload, CycleEvent, MAX_FRAMES};
use crate::WaveBank;
use formatkit_core::{Error, Result};
use ws_rom::{BankState, RomGeometry};

/// Core tick dispatcher bytecode: `cmp byte ptr es:[bp+si+1], 0x80`.
const TICK_CMP_SIG: [u8; 5] = [0x26, 0x80, 0x7a, 0x01, 0x80];
/// Secondary confirmation within 32 bytes: `mov ax, es:[bp+si]; cmp ax, 0xffff`.
const TICK_END_SIG: [u8; 6] = [0x26, 0x8b, 0x02, 0x3d, 0xff, 0xff];
/// Voice-entry check in song loader: `cmp ax, 0x8003`.
const VOICE_CHECK_SIG: [u8; 3] = [0x3d, 0x03, 0x80];
/// Segment-table load in song loader: `mov ax, cs:[bx + seg_table_off]`.
const SEG_TABLE_LOAD_SIG: [u8; 3] = [0x2e, 0x8b, 0x87];

/// Maximum bank dispatch entries scanned before the waveform table.
const MAX_BANK_ENTRIES: usize = 32;
/// Maximum 4-byte sequence records validated per channel during discovery.
const MAX_VALIDATE_RECORDS: usize = 4096;
/// Maximum control commands executed per channel per tick.
const MAX_COMMANDS_PER_TICK: usize = 256;
/// Brief silence tail (in VBlank ticks) after all channels finish.
const SILENCE_TAIL_TICKS: u32 = 15;
/// Song descriptor width in bytes (`4 * u16 ch + u16 env + u16 waves + u8 is_sfx`).
const SONG_DESC_LEN: usize = 13;

/// One discovered BGM or SFX song in a table-driven PSG bank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePsgTrack {
    pub is_sfx: bool,
    pub bank_segment: u16,
    pub bank_file_offset: usize,
    pub descriptor_offset: u16,
    pub channel_offsets: [Option<u16>; 4],
    pub env_table_offset: u16,
    pub initial_waves: [u8; 4],
    pub has_loop: bool,
}

/// Complete discovery result for a fixed-record ADSR table PSG sound driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePsgDiscovery {
    pub driver_segment: u16,
    pub driver_file_offset: usize,
    pub wave_table_offset: u16,
    pub vol_row_max: [u8; 16],
    pub data_segment: u16,
    pub segment_file_offset: usize,
    pub tracks: Vec<TablePsgTrack>,
}

impl TablePsgDiscovery {
    /// Convert discovered tracks into the shared `preview::DiscoveredTrack` metadata.
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut out = Vec::with_capacity(self.tracks.len());
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        for (idx, t) in self.tracks.iter().enumerate() {
            let channels: Vec<u8> = t
                .channel_offsets
                .iter()
                .enumerate()
                .filter_map(|(c, opt)| opt.map(|_| c as u8))
                .collect();
            let (kind, name, estimated_seconds) = if t.is_sfx {
                sfx_num += 1;
                ("sfx".to_owned(), format!("SFX {sfx_num:02}"), 2.0f32)
            } else {
                bgm_num += 1;
                let est = if t.has_loop { 30.0f32 } else { 10.0f32 };
                ("bgm".to_owned(), format!("BGM {bgm_num:02}"), est)
            };
            let track_count = channels.len().max(1) as u16;
            out.push(DiscoveredTrack {
                index: idx,
                name,
                offset: t
                    .bank_file_offset
                    .saturating_add(usize::from(t.descriptor_offset)),
                first_track: idx as u16,
                track_count,
                channels,
                estimated_seconds,
                kind,
            });
        }
        out
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let b0 = *buf.get(off)?;
    let b1 = *buf.get(off.checked_add(1)?)?;
    Some(u16::from_le_bytes([b0, b1]))
}

/// Validate a single 4-byte-record channel stream and report `(valid, has_loop)`.
fn validate_channel_stream(seg: &[u8], ch_off: u16) -> (bool, bool) {
    let base = usize::from(ch_off);
    if base.saturating_add(8) > seg.len() {
        return (false, false);
    }
    // Initial record word 0xFFFF marks an inactive channel.
    if read_u16_le(seg, base + 4) == Some(0xffff) {
        return (false, false);
    }
    let mut pos = 4usize;
    let mut has_note = false;
    for _ in 0..MAX_VALIDATE_RECORDS {
        let rec = base.saturating_add(pos);
        if rec.saturating_add(4) > seg.len() {
            return (false, false);
        }
        let b0 = seg[rec];
        let b1 = seg[rec + 1];
        let w2 = u16::from_le_bytes([seg[rec + 2], seg[rec + 3]]);
        if b1 == 0x80 && !(b0 == 0xff && b1 == 0xff) {
            // Known control opcodes are 0x00..=0x0b.
            if b0 > 0x0b {
                return (false, false);
            }
        } else if b0 == 0xff {
            let has_loop = w2 != 0xffff;
            return (has_note, has_loop);
        } else if b1 != 0x00 && b1 != 0xff {
            has_note = true;
        }
        pos = pos.saturating_add(4);
    }
    (has_note, false)
}

/// Auto-detect the fixed-record ADSR table PSG sound driver in `rom` and
/// enumerate all structurally validated BGM and SFX tracks.
pub fn discover_table_psg(rom: &[u8]) -> Result<TablePsgDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed(
            "ROM too small for table PSG driver".into(),
        ));
    }
    let geometry = RomGeometry::new(rom.len())?;

    let mut search_from = 0usize;
    while search_from.saturating_add(TICK_CMP_SIG.len() + 32) <= rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], &TICK_CMP_SIG) else {
            break;
        };
        let tick_file_off = search_from + rel;
        search_from = tick_file_off + 1;

        let confirm_end = tick_file_off.saturating_add(32).min(rom.len());
        if find_subslice(&rom[tick_file_off..confirm_end], &TICK_END_SIG).is_none() {
            continue;
        }

        // Driver code must reside in the fixed ROM window (0x40000..0xFFFFF).
        let from_end = rom.len() - tick_file_off;
        if from_end > 0xc0000 {
            continue;
        }
        let linear = 0x100000usize - from_end;
        let driver_segment = ((linear >> 4) & 0xf000) as u16;
        let Some(driver_file_offset) =
            geometry.address_to_file_offset(u32::from(driver_segment) << 4, BankState::RESET)
        else {
            continue;
        };
        if driver_file_offset >= rom.len() {
            continue;
        }
        let drv_end = driver_file_offset.saturating_add(0x10000).min(rom.len());
        let drv_seg = &rom[driver_file_offset..drv_end];

        // 1. Locate wave table pointer (`mov si, imm16; add si, ax` = `BE lo hi 03 F0`).
        let wave_search_start = tick_file_off
            .saturating_sub(0x800)
            .max(driver_file_offset);
        let mut wave_table_offset = None;
        for k in wave_search_start..tick_file_off.saturating_sub(4) {
            if rom[k] == 0xbe && rom[k + 3] == 0x03 && rom[k + 4] == 0xf0 {
                wave_table_offset = Some(u16::from_le_bytes([rom[k + 1], rom[k + 2]]));
                break;
            }
        }
        let Some(wave_table_offset) = wave_table_offset else {
            continue;
        };

        // 2. Locate bank segment dispatch table via `cmp ax, 0x8003` -> `mov ax, cs:[bx+imm16]`.
        let voice_search_start = tick_file_off
            .saturating_sub(0x1000)
            .max(driver_file_offset);
        let Some(vrel) = rfind_subslice(&rom[voice_search_start..tick_file_off], &VOICE_CHECK_SIG)
        else {
            continue;
        };
        let vpos = voice_search_start + vrel;
        let seg_search_start = vpos.saturating_sub(0x40).max(driver_file_offset);
        let Some(srel) = find_subslice(&rom[seg_search_start..vpos], &SEG_TABLE_LOAD_SIG) else {
            continue;
        };
        let spos = seg_search_start + srel;
        let Some(seg_table_offset) = read_u16_le(rom, spos + 3) else {
            continue;
        };
        if seg_table_offset >= wave_table_offset {
            continue;
        }

        // 3. Verify 256-byte master-volume lookup table at `seg_table_offset - 0x100`.
        let Some(vol_table_offset) = seg_table_offset.checked_sub(0x100) else {
            continue;
        };
        let vt_row15_start = usize::from(vol_table_offset).saturating_add(0xf0);
        if vt_row15_start.saturating_add(16) > drv_seg.len() {
            continue;
        }
        let mut vol_row_max = [0u8; 16];
        vol_row_max.copy_from_slice(&drv_seg[vt_row15_start..vt_row15_start + 16]);
        if vol_row_max[0] != 0 || vol_row_max[15] != 15 {
            continue;
        }

        // 4. Discover initial ROM0 bank (`mov al, imm8; out 0xc2, al`) for 0x2000-mapped banks.
        let mut rom0_bank: u8 = 0;
        let scan_end = drv_seg.len().min(0x200);
        for k in 0..scan_end.saturating_sub(3) {
            if drv_seg[k] == 0xb0 && drv_seg[k + 2] == 0xe6 && drv_seg[k + 3] == 0xc2 {
                rom0_bank = drv_seg[k + 1];
                break;
            }
        }
        let banks_state = BankState {
            c2: u16::from(rom0_bank),
            ..BankState::RESET
        };

        // 5. Parse 4-byte bank dispatch entries up to `wave_table_offset`.
        let mut bank_entries = Vec::new();
        let mut pos = usize::from(seg_table_offset);
        let tbl_end = usize::from(wave_table_offset).min(drv_seg.len());
        while pos.saturating_add(4) <= tbl_end && bank_entries.len() < MAX_BANK_ENTRIES {
            let bseg = u16::from_le_bytes([drv_seg[pos], drv_seg[pos + 1]]);
            let first_id = drv_seg[pos + 2];
            bank_entries.push((bseg, first_id));
            pos += 4;
        }
        if bank_entries.len() < 2 {
            continue;
        }

        let mut tracks = Vec::new();
        for pair in bank_entries.windows(2) {
            let (bseg, start_id) = pair[0];
            let (_, next_id) = pair[1];
            if start_id == 0xff || next_id <= start_id {
                break;
            }
            let max_entries = usize::from(next_id - start_id);
            let Some(bank_file_off) =
                geometry.address_to_file_offset(u32::from(bseg) << 4, banks_state)
            else {
                continue;
            };
            if bank_file_off >= rom.len() {
                continue;
            }
            let bank_end = bank_file_off.saturating_add(0x10000).min(rom.len());
            let bank = &rom[bank_file_off..bank_end];

            let mut min_ptr = bank.len();
            for ei in 0..max_entries {
                let eoff = ei.saturating_mul(SONG_DESC_LEN);
                if eoff.saturating_add(SONG_DESC_LEN) > min_ptr
                    || eoff.saturating_add(SONG_DESC_LEN) > bank.len()
                {
                    break;
                }
                let ch0 = u16::from_le_bytes([bank[eoff], bank[eoff + 1]]);
                let ch1 = u16::from_le_bytes([bank[eoff + 2], bank[eoff + 3]]);
                let ch2 = u16::from_le_bytes([bank[eoff + 4], bank[eoff + 5]]);
                let ch3 = u16::from_le_bytes([bank[eoff + 6], bank[eoff + 7]]);
                let env_off = u16::from_le_bytes([bank[eoff + 8], bank[eoff + 9]]);
                let wave_ptr = u16::from_le_bytes([bank[eoff + 10], bank[eoff + 11]]);
                let is_sfx_byte = bank[eoff + 12];

                if ch0 == 0 || usize::from(ch0) >= bank.len() {
                    break;
                }
                // Skip channel-2 voice PCM entries (marked with 0x8003 at *ch0).
                if read_u16_le(bank, usize::from(ch0)) == Some(0x8003) {
                    min_ptr = min_ptr.min(usize::from(ch0));
                    continue;
                }
                if is_sfx_byte > 1 {
                    break;
                }
                let ptrs = [ch0, ch1, ch2, ch3, env_off, wave_ptr];
                if ptrs
                    .iter()
                    .any(|&p| usize::from(p) < eoff + SONG_DESC_LEN || usize::from(p) >= bank.len())
                {
                    break;
                }
                for &p in &ptrs {
                    min_ptr = min_ptr.min(usize::from(p));
                }
                if usize::from(wave_ptr).saturating_add(4) > bank.len() {
                    break;
                }
                let initial_waves = [
                    bank[usize::from(wave_ptr)],
                    bank[usize::from(wave_ptr) + 1],
                    bank[usize::from(wave_ptr) + 2],
                    bank[usize::from(wave_ptr) + 3],
                ];

                let raw_chs = [ch0, ch1, ch2, ch3];
                let mut channel_offsets = [None; 4];
                let mut any_valid = false;
                let mut has_loop = false;
                for (c, &off) in raw_chs.iter().enumerate() {
                    let (valid, ch_loop) = validate_channel_stream(bank, off);
                    if valid {
                        channel_offsets[c] = Some(off);
                        any_valid = true;
                        has_loop |= ch_loop;
                    }
                }
                if any_valid {
                    tracks.push(TablePsgTrack {
                        is_sfx: is_sfx_byte != 0,
                        bank_segment: bseg,
                        bank_file_offset: bank_file_off,
                        descriptor_offset: eoff as u16,
                        channel_offsets,
                        env_table_offset: env_off,
                        initial_waves,
                        has_loop,
                    });
                }
            }
        }

        if !tracks.is_empty() {
            let first = &tracks[0];
            return Ok(TablePsgDiscovery {
                driver_segment,
                driver_file_offset,
                wave_table_offset,
                vol_row_max,
                data_segment: first.bank_segment,
                segment_file_offset: first.bank_file_offset,
                tracks,
            });
        }
    }

    Err(Error::Malformed(
        "no table PSG sound driver found".into(),
    ))
}

#[derive(Debug, Clone, Default)]
struct ChannelState {
    active: bool,
    base_off: u16,
    pos: u16,
    dur_rem: u16,
    env_ptr: Option<u16>,
    cur_vol: u8,
    target_vol: u8,
    /// 0 = Attack, 1 = Decay, 2 = Sustain, 3 = Release, 4 = Off.
    env_stage: u8,
    step_cnt: u8,
    tick_cnt: u8,
    tie: bool,
}

struct DriverSim<'a> {
    drv_seg: &'a [u8],
    bank_seg: &'a [u8],
    wave_table_offset: u16,
    env_table_offset: u16,
    vol_row_max: [u8; 16],
    channels: [ChannelState; 4],
    wave_ram: [u8; 64],
    snd_ctrl: u8,
    ch_vol_hw: [u8; 4],
    ch_pitch_hw: [u16; 4],
    loop_enabled: bool,
    events: Vec<CycleEvent>,
}

impl<'a> DriverSim<'a> {
    fn new(
        drv_seg: &'a [u8],
        bank_seg: &'a [u8],
        wave_table_offset: u16,
        env_table_offset: u16,
        vol_row_max: [u8; 16],
        loop_enabled: bool,
    ) -> Self {
        Self {
            drv_seg,
            bank_seg,
            wave_table_offset,
            env_table_offset,
            vol_row_max,
            channels: core::array::from_fn(|_| ChannelState::default()),
            wave_ram: [0u8; 64],
            snd_ctrl: 0x0f,
            ch_vol_hw: [0u8; 4],
            ch_pitch_hw: [0xffffu16; 4],
            loop_enabled,
            events: Vec::with_capacity(4096),
        }
    }

    fn push_port(&mut self, cycle: u64, port: u8, value: u8) {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Write { port, value },
            });
        }
    }

    fn push_waves(&mut self, cycle: u64) -> Result<()> {
        if self.events.len() < PREVIEW_MAX_EVENTS {
            self.events.push(CycleEvent {
                cycle,
                action: Action::Waves(WaveBank::decode(&self.wave_ram)?),
            });
        }
        Ok(())
    }

    fn load_wave(&mut self, ch: usize, wave_idx: u8) {
        let src = usize::from(self.wave_table_offset)
            .saturating_add(usize::from(wave_idx).saturating_mul(16));
        if src.saturating_add(16) <= self.drv_seg.len() {
            let dst = ch * 16;
            self.wave_ram[dst..dst + 16].copy_from_slice(&self.drv_seg[src..src + 16]);
        }
    }

    fn write_pitch(&mut self, cycle: u64, ch: usize, pitch: u16) {
        let pitch = pitch & 0x07ff;
        if self.ch_pitch_hw[ch] != pitch {
            self.ch_pitch_hw[ch] = pitch;
            let base_port = 0x80u8 + (ch as u8) * 2;
            self.push_port(cycle, base_port, (pitch & 0xff) as u8);
            self.push_port(cycle, base_port + 1, ((pitch >> 8) & 0x07) as u8);
        }
    }

    fn write_volume(&mut self, cycle: u64, ch: usize, raw_vol: u8) -> u8 {
        let hi = usize::from((raw_vol >> 4) & 0x0f);
        let lo = usize::from(raw_vol & 0x0f);
        let out_l = self.vol_row_max[hi] & 0x0f;
        let out_r = self.vol_row_max[lo] & 0x0f;
        let packed = (out_l << 4) | out_r;
        if self.ch_vol_hw[ch] != packed {
            self.ch_vol_hw[ch] = packed;
            self.push_port(cycle, 0x88 + ch as u8, packed);
        }
        packed
    }

    fn trigger_note(&mut self, cycle: u64, ch: usize, vol_byte: u8, pitch: u16) {
        if vol_byte == 0x00 || vol_byte == 0xff {
            if self.channels[ch].env_stage != 3 {
                self.channels[ch].env_stage = 3;
                self.channels[ch].step_cnt = 0;
                self.channels[ch].tick_cnt = 0;
            }
        } else if self.channels[ch].tie {
            self.write_pitch(cycle, ch, pitch);
        } else {
            self.channels[ch].target_vol = vol_byte;
            self.channels[ch].cur_vol = 0;
            self.channels[ch].env_stage = 0;
            self.channels[ch].step_cnt = 0;
            self.channels[ch].tick_cnt = 0;
            self.write_pitch(cycle, ch, pitch);
        }
    }

    fn tick_envelope(&mut self, cycle: u64, ch: usize) {
        let Some(env_base) = self.channels[ch].env_ptr else {
            return;
        };
        let stage = self.channels[ch].env_stage;
        if stage >= 4 {
            if self.channels[ch].dur_rem == 0xffff {
                self.channels[ch].active = false;
            }
            return;
        }
        let stage_off = usize::from(env_base).saturating_add(usize::from(stage) * 4);
        if stage_off.saturating_add(3) >= self.bank_seg.len() {
            return;
        }
        let rate = self.bank_seg[stage_off];
        let step = self.bank_seg[stage_off + 1];
        let count_or_en = self.bank_seg[stage_off + 2];

        let state = &mut self.channels[ch];
        let mut emit_vol: Option<u8> = None;

        match stage {
            // Stage 0: Attack
            0 => {
                if state.step_cnt == count_or_en {
                    state.env_stage = 1;
                    state.step_cnt = 0;
                    state.tick_cnt = 0;
                    emit_vol = Some(state.target_vol);
                } else if state.tick_cnt == 0 {
                    let next = state.cur_vol.wrapping_add(step & state.target_vol);
                    state.step_cnt = state.step_cnt.wrapping_add(1);
                    state.tick_cnt = state.tick_cnt.wrapping_add(1);
                    emit_vol = Some(next);
                } else {
                    state.tick_cnt = if state.tick_cnt == rate {
                        0
                    } else {
                        state.tick_cnt.wrapping_add(1)
                    };
                }
            }
            // Stage 1: Decay
            1 => {
                if state.step_cnt == count_or_en {
                    state.env_stage = 2;
                    state.step_cnt = 0;
                    state.tick_cnt = 0;
                } else if state.tick_cnt == rate {
                    let mut next = state.cur_vol.wrapping_sub(step);
                    if (next & 0x88) != 0 {
                        next = 0;
                    }
                    state.step_cnt = state.step_cnt.wrapping_add(1);
                    state.tick_cnt = 0;
                    emit_vol = Some(next);
                } else {
                    state.tick_cnt = state.tick_cnt.wrapping_add(1);
                }
            }
            // Stage 2: Sustain
            2 => {
                if count_or_en == 0 {
                    state.env_stage = 4;
                } else if state.tick_cnt == rate {
                    if state.cur_vol != 0 {
                        let mut next = state.cur_vol.wrapping_sub(step);
                        if (next & 0x88) != 0 {
                            next = 0;
                        }
                        state.step_cnt = state.step_cnt.wrapping_add(1);
                        state.tick_cnt = 0;
                        emit_vol = Some(next);
                    }
                } else {
                    state.tick_cnt = state.tick_cnt.wrapping_add(1);
                }
            }
            // Stage 3: Release
            3 => {
                if count_or_en == 0 {
                    state.env_stage = 4;
                } else if state.tick_cnt == rate {
                    let mut next = state.cur_vol;
                    if next != 0 {
                        next = next.wrapping_sub(step);
                        if (next & 0x88) != 0 {
                            next = 0;
                        }
                    }
                    state.step_cnt = state.step_cnt.wrapping_add(1);
                    state.tick_cnt = 0;
                    emit_vol = Some(next);
                } else {
                    state.tick_cnt = state.tick_cnt.wrapping_add(1);
                }
            }
            _ => {}
        }

        if let Some(new_vol) = emit_vol {
            self.channels[ch].cur_vol = new_vol;
            let hw = self.write_volume(cycle, ch, new_vol);
            if hw == 0 {
                self.channels[ch].env_stage = 4;
            }
        }
    }

    fn tick_channel(&mut self, cycle: u64, ch: usize) -> Result<()> {
        if !self.channels[ch].active {
            return Ok(());
        }
        let dur = self.channels[ch].dur_rem;
        if dur == 0xffff {
            self.tick_envelope(cycle, ch);
            return Ok(());
        }
        if dur > 0 {
            self.channels[ch].dur_rem = dur - 1;
            self.tick_envelope(cycle, ch);
            return Ok(());
        }

        let base = self.channels[ch].base_off;
        for _ in 0..MAX_COMMANDS_PER_TICK {
            self.channels[ch].pos = self.channels[ch].pos.wrapping_add(4);
            let rec = usize::from(base.wrapping_add(self.channels[ch].pos));
            if rec.saturating_add(4) > self.bank_seg.len() {
                self.channels[ch].dur_rem = 0xffff;
                self.channels[ch].active = false;
                self.write_volume(cycle, ch, 0);
                return Ok(());
            }
            let b0 = self.bank_seg[rec];
            let b1 = self.bank_seg[rec + 1];
            let w2 = u16::from_le_bytes([self.bank_seg[rec + 2], self.bank_seg[rec + 3]]);

            if b1 == 0x80 && !(b0 == 0xff && b1 == 0xff) {
                match b0 {
                    0x02 => {
                        let env_off = self
                            .env_table_offset
                            .wrapping_add(w2.wrapping_mul(16));
                        self.channels[ch].env_ptr = Some(env_off);
                    }
                    0x05 => {
                        self.snd_ctrl |= 0x80;
                        self.push_port(cycle, 0x90, self.snd_ctrl);
                    }
                    0x06 => {
                        self.snd_ctrl &= 0x7f;
                        self.push_port(cycle, 0x90, self.snd_ctrl);
                    }
                    0x07 => {
                        let noise = 0xf8 | ((w2 as u8) & 0x07);
                        self.push_port(cycle, 0x8e, noise);
                    }
                    0x08 => {
                        self.channels[ch].tie = true;
                    }
                    0x09 => {
                        self.channels[ch].tie = false;
                    }
                    0x0a => {
                        self.load_wave(ch, w2 as u8);
                        self.push_waves(cycle)?;
                    }
                    _ => {}
                }
                continue;
            }

            self.trigger_note(cycle, ch, b1, w2);
            if b0 == 0xff {
                if w2 == 0xffff || !self.loop_enabled {
                    self.channels[ch].dur_rem = 0xffff;
                    break;
                }
                self.channels[ch].pos = w2;
                self.channels[ch].dur_rem = 0;
                continue;
            }
            self.channels[ch].dur_rem = if b0 == 0 { 0 } else { u16::from(b0 - 1) };
            break;
        }

        self.tick_envelope(cycle, ch);
        Ok(())
    }
}

/// Synthesize a single discovered table PSG track into a 16-bit stereo 24 kHz
/// PCM WAV buffer.
pub fn render_table_psg_track_wav(
    rom: &[u8],
    disc: &TablePsgDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let track = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    if disc.driver_file_offset >= rom.len() || track.bank_file_offset >= rom.len() {
        return Err(Error::Malformed(
            "table PSG segment exceeds ROM length".into(),
        ));
    }
    let drv_seg = &rom[disc.driver_file_offset
        ..disc.driver_file_offset.saturating_add(0x10000).min(rom.len())];
    let bank_seg = &rom[track.bank_file_offset
        ..track.bank_file_offset.saturating_add(0x10000).min(rom.len())];

    let seconds = clamp_render_seconds(max_seconds);
    let max_ticks = (((f64::from(seconds) * f64::from(CPU_HZ)) / DEFAULT_CYCLES_PER_TICK as f64)
        .round() as u32)
        .clamp(1, 20_000);

    let loop_enabled = !track.is_sfx && track.has_loop;
    let mut sim = DriverSim::new(
        drv_seg,
        bank_seg,
        disc.wave_table_offset,
        track.env_table_offset,
        disc.vol_row_max,
        loop_enabled,
    );

    // Initialize hardware output registers and initial 4-channel waveforms.
    for ch in 0..4 {
        sim.load_wave(ch, track.initial_waves[ch]);
    }
    sim.push_waves(0)?;
    sim.push_port(0, 0x91, 0x0f);
    for ch in 0..4u8 {
        sim.push_port(0, 0x88 + ch, 0x00);
    }
    sim.push_port(0, 0x90, 0x0f);

    for (c, &opt_off) in track.channel_offsets.iter().enumerate() {
        if let Some(off) = opt_off {
            sim.channels[c].active = true;
            sim.channels[c].base_off = off;
        }
    }

    let mut idle_ticks = 0u32;
    let mut simulated_ticks = 0u32;
    for t in 0..max_ticks {
        let cycle = u64::from(t).saturating_mul(DEFAULT_CYCLES_PER_TICK);
        for ch in 0..4 {
            sim.tick_channel(cycle, ch)?;
        }
        simulated_ticks = t + 1;
        let any_active = sim.channels.iter().any(|c| c.active);
        if !any_active {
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
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let frames = usize::try_from(total_cycles / 128)
        .map_err(|_| Error::Malformed("WAV frame count overflow".into()))?
        .clamp(1, max_allowed_frames);

    let events = sim.events;
    let pcm = render_cycles(&events, frames, CounterReload::NextPeriod)?;
    pcm.to_wav_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic 128 KiB ROM with a valid fixed-record ADSR table PSG
    /// driver in segment `0xF000` and a song bank in segment `0xE000` containing
    /// one 2-channel looping BGM and one channel-4 noise SFX.
    fn synthetic_table_psg_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        // Driver segment 0xF000 -> file offset 0x10000.
        let drv = 0x10000usize;

        // Place song-loader voice check + seg-table load at +0x0900.
        let loader = drv + 0x0900;
        let seg_tbl_off: u16 = 0x1600;
        let wave_tbl_off: u16 = 0x1608;
        rom[loader..loader + 3].copy_from_slice(&SEG_TABLE_LOAD_SIG);
        rom[loader + 3..loader + 5].copy_from_slice(&seg_tbl_off.to_le_bytes());
        rom[loader + 0x18..loader + 0x18 + 3].copy_from_slice(&VOICE_CHECK_SIG);

        // Place wave-copy stub at +0x0b00 (`mov si, wave_tbl_off; add si, ax`).
        let wcopy = drv + 0x0b00;
        rom[wcopy] = 0xbe;
        rom[wcopy + 1..wcopy + 3].copy_from_slice(&wave_tbl_off.to_le_bytes());
        rom[wcopy + 3] = 0x03;
        rom[wcopy + 4] = 0xf0;

        // Place tick signature at +0x1000.
        let tick = drv + 0x1000;
        rom[tick..tick + TICK_CMP_SIG.len()].copy_from_slice(&TICK_CMP_SIG);
        rom[tick + 10..tick + 10 + TICK_END_SIG.len()].copy_from_slice(&TICK_END_SIG);

        // Master-volume table at seg_tbl_off - 0x100 (+0x1500), row 15 at +0x15f0.
        let row15: [u8; 16] = [0, 2, 4, 6, 8, 10, 12, 14, 15, 15, 15, 15, 15, 15, 15, 15];
        rom[drv + 0x15f0..drv + 0x1600].copy_from_slice(&row15);

        // Bank dispatch table at +0x1600: bank 0 at 0xE000 (ids 0..), sentinel 0xFF.
        rom[drv + 0x1600..drv + 0x1604].copy_from_slice(&[0x00, 0xe0, 0x00, 0x00]);
        rom[drv + 0x1604..drv + 0x1608].copy_from_slice(&[0x00, 0xf0, 0xff, 0x00]);

        // Wave table at +0x1608: 2 square-like waveforms (16 bytes each).
        for i in 0..8 {
            rom[drv + 0x1608 + i] = 0xff;
            rom[drv + 0x1618 + i * 2] = 0xf0;
        }

        // Song bank at 0xE000 (file offset 0x00000):
        // 2 song descriptors (2 * 13 = 26 bytes at 0x0000..0x001a).
        // Shared ADSR envelope table at 0x0020 (16 bytes): instant attack, slow decay/sustain, fast release.
        let env: [u8; 16] = [0, 0, 0, 0, 8, 0x11, 1, 0, 12, 0x11, 8, 0, 1, 0x77, 4, 0];
        rom[0x0020..0x0030].copy_from_slice(&env);
        // Initial wave indices at 0x0030.
        rom[0x0030..0x0034].copy_from_slice(&[0, 1, 0, 0]);

        // Inactive channel stub at 0x0040: [0,0,0,0, 0xff,0xff,0xff,0xff].
        rom[0x0044..0x0048].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);

        // BGM ch0 stream at 0x0050 (looping 2-note melody).
        let bgm_ch0: &[[u8; 4]] = &[
            [0x00, 0x00, 0x00, 0x00], // 4-byte stream header
            [0x02, 0x80, 0x00, 0x00], // select env 0
            [0x0c, 0x77, 0x80, 0x05], // note dur=12, vol=0x77, pitch=0x0580
            [0x08, 0x80, 0x00, 0x00], // tie on
            [0x0c, 0x77, 0x00, 0x06], // tied note pitch=0x0600
            [0x09, 0x80, 0x00, 0x00], // tie off
            [0x04, 0x00, 0x00, 0x00], // rest (release)
            [0xff, 0xff, 0x04, 0x00], // loop back to pos=4 (first note after env)
        ];
        for (i, rec) in bgm_ch0.iter().enumerate() {
            rom[0x0050 + i * 4..0x0054 + i * 4].copy_from_slice(rec);
        }

        // BGM ch1 stream at 0x0080 (bass line).
        let bgm_ch1: &[[u8; 4]] = &[
            [0x00, 0x00, 0x00, 0x00],
            [0x02, 0x80, 0x00, 0x00],
            [0x18, 0x66, 0x20, 0x04],
            [0xff, 0xff, 0x04, 0x00],
        ];
        for (i, rec) in bgm_ch1.iter().enumerate() {
            rom[0x0080 + i * 4..0x0084 + i * 4].copy_from_slice(rec);
        }

        // SFX ch3 noise stream at 0x00a0.
        let sfx_ch3: &[[u8; 4]] = &[
            [0x00, 0x00, 0x00, 0x00],
            [0x02, 0x80, 0x00, 0x00],
            [0x07, 0x80, 0x02, 0x00], // noise tap 2
            [0x05, 0x80, 0x00, 0x00], // noise on
            [0x10, 0x77, 0x40, 0x06], // noise hit
            [0x06, 0x80, 0x00, 0x00], // noise off
            [0xff, 0xff, 0xff, 0xff], // end
        ];
        for (i, rec) in sfx_ch3.iter().enumerate() {
            rom[0x00a0 + i * 4..0x00a4 + i * 4].copy_from_slice(rec);
        }

        // Descriptor 0 (BGM): ch0=0x50, ch1=0x80, ch2=0x40(off), ch3=0x40(off), env=0x20, wave=0x30, is_sfx=0.
        let desc0: [u8; 13] = [
            0x50, 0x00, 0x80, 0x00, 0x40, 0x00, 0x40, 0x00, 0x20, 0x00, 0x30, 0x00, 0x00,
        ];
        rom[0x0000..0x000d].copy_from_slice(&desc0);

        // Descriptor 1 (SFX): ch0..2=0x40(off), ch3=0xa0, env=0x20, wave=0x30, is_sfx=1.
        let desc1: [u8; 13] = [
            0x40, 0x00, 0x40, 0x00, 0x40, 0x00, 0xa0, 0x00, 0x20, 0x00, 0x30, 0x00, 0x01,
        ];
        rom[0x000d..0x001a].copy_from_slice(&desc1);

        rom
    }

    #[test]
    fn discovers_and_renders_synthetic_table_psg_bgm_and_sfx() {
        let rom = synthetic_table_psg_rom();
        let disc = discover_table_psg(&rom).expect("synthetic table-psg ROM should discover");
        assert_eq!(disc.driver_segment, 0xf000);
        assert_eq!(disc.data_segment, 0xe000);
        assert_eq!(disc.tracks.len(), 2);
        assert!(!disc.tracks[0].is_sfx);
        assert!(disc.tracks[0].has_loop);
        assert!(disc.tracks[1].is_sfx);
        assert!(!disc.tracks[1].has_loop);

        for track_idx in 0..2 {
            let wav = render_table_psg_track_wav(&rom, &disc, track_idx, 2.0)
                .expect("track should render to WAV");
            assert!(wav.len() > 44);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            let samples: Vec<i16> = wav[44..]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            let peak = samples
                .iter()
                .map(|&s| s.unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(
                peak > 500,
                "track {track_idx} should produce audible signal, peak={peak}"
            );
        }
    }

    #[test]
    fn preview_api_discovers_and_renders_table_psg() {
        let rom = synthetic_table_psg_rom();
        let disc = crate::preview::discover_rom_sound(&rom)
            .expect("preview API should auto-detect table-psg");
        assert_eq!(disc.driver, "ws.sound.table-psg");
        assert_eq!(disc.tracks.len(), 2);
        assert_eq!(disc.tracks[0].kind, "bgm");
        assert_eq!(disc.tracks[1].kind, "sfx");

        let wav = crate::preview::render_rom_track_wav(&rom, 0, 1.5)
            .expect("preview API should render table-psg BGM");
        assert_eq!(&wav[0..4], b"RIFF");
        assert!(wav.len() > 44);
    }

    #[test]
    fn rejects_empty_and_zeroed_roms() {
        assert!(discover_table_psg(&[]).is_err());
        assert!(discover_table_psg(&vec![0u8; 0x20000]).is_err());
    }
}
