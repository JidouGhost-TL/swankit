//! Banked 12 kHz signed-PCM streaming sound driver discovery and bounded WAV synthesizer.
//!
//! Architecture:
//! - ROM offset `0x000000` (ROM1 bank 0) stores a 24-bit pointer `(off: u16, bank: u8)` to a
//!   master PCM directory table.
//! - The directory begins with a `u16` entry count, followed by 6-byte records
//!   `(off: u16, bank: u8, pad: [u8; 3])` pointing to the sample payload of each PCM stream.
//! - Each payload is preceded by a 20-byte header (`addr - 0x14`: `u32` loop offset,
//!   `addr - 0x04`: `u32` sample count).
//! - During playback, an HBlank timer ISR (`HTMR_FREQ = 1`, 12 kHz) streams signed 8-bit
//!   samples through a 256-byte lookup table in the driver segment to hardware Channel 2
//!   voice DAC (`SND_CH2_VOL`, port `0x89`).

#![forbid(unsafe_code)]

use crate::drivers::common::{find_subslice, read_u16_le};
use crate::hardware::OUTPUT_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack, MAX_RENDER_SECONDS};
use crate::render::MAX_FRAMES;
use formatkit_core::{Error, Pcm, Result};

/// Hardware HBlank PCM sample rate (3.072 MHz / 256 = 12 kHz).
const STREAM_SAMPLE_HZ: u32 = 12_000;
/// Threshold (in samples) distinguishing full BGM streams (>= ~3.3 s) from short SFX/keysounds.
const BGM_MIN_SAMPLES: u32 = 40_000;
/// Minimum non-trivial sample count for an SFX entry.
const SFX_MIN_SAMPLES: u32 = 1_000;
/// Maximum total tracks exposed in discovery (all BGMs first, then SFX).
const MAX_DISCOVERED_TRACKS: usize = 128;

/// Signature in the PCM stream loader (`c0a9`):
/// `mov ax, 0x3000; mov ds, ax; mov al, 0; out 0xc3, al; mov bx, ss:[0x0c40];`
/// `mov ax, cs:[bx + id_table]; cmp ax, 0xffff`
const LOADER_SIG_PREFIX: &[u8] = &[
    0xb8, 0x00, 0x30, 0x8e, 0xd8, 0xb0, 0x00, 0xe6, 0xc3, 0x36, 0x8b, 0x1e, 0x40, 0x0c, 0x2e,
    0x8b, 0x87,
];
const LOADER_SIG_SUFFIX: &[u8] = &[0x3d, 0xff, 0xff];

/// One discovered PCM stream entry.
#[derive(Debug, Clone)]
pub struct StreamPcmEntry {
    pub dir_index: u16,
    pub is_sfx: bool,
    pub data_offset: usize,
    pub length: u32,
    pub loop_offset: u32,
    pub use_alt_lut: bool,
}

/// Complete discovery result for the banked 12 kHz streaming PCM driver.
#[derive(Debug, Clone)]
pub struct StreamPcmDiscovery {
    pub driver_seg_offset: usize,
    pub dir_file_offset: usize,
    pub lut_default: [u8; 256],
    pub lut_alt: [u8; 256],
    pub tracks: Vec<StreamPcmEntry>,
}

impl StreamPcmDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        let mut bgm_num = 0usize;
        let mut sfx_num = 0usize;
        self.tracks
            .iter()
            .enumerate()
            .map(|(idx, tr)| {
                let dur = (tr.length as f32 / STREAM_SAMPLE_HZ as f32).clamp(0.5, 180.0);
                let (kind, name) = if tr.is_sfx {
                    sfx_num += 1;
                    ("sfx".to_owned(), format!("SFX {sfx_num:02}"))
                } else {
                    bgm_num += 1;
                    ("bgm".to_owned(), format!("BGM {bgm_num:02}"))
                };
                DiscoveredTrack {
                    index: idx,
                    name,
                    offset: tr.data_offset,
                    first_track: tr.dir_index,
                    track_count: 1,
                    channels: vec![1],
                    estimated_seconds: dur,
                    kind,
                }
            })
            .collect()
    }
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let bytes = buf.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// True when the first 512 decoded samples are completely silent.
fn is_silent_payload(rom: &[u8], offset: usize, len: u32, lut: &[u8; 256]) -> bool {
    let check = (len as usize).min(512);
    let Some(slice) = rom.get(offset..offset.saturating_add(check)) else {
        return true;
    };
    slice.iter().all(|&b| lut[usize::from(b)] == 0)
}

/// Discover the banked 12 kHz streaming PCM driver in `rom`.
pub fn discover_stream_pcm(rom: &[u8]) -> Result<StreamPcmDiscovery> {
    if rom.len() < 0x10000 {
        return Err(Error::Malformed("ROM too small for streaming PCM".into()));
    }
    let mut search_from = 0usize;
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], LOADER_SIG_PREFIX) else {
            break;
        };
        let match_pos = search_from + rel;
        search_from = match_pos + 1;

        let after_id_tbl = match_pos + LOADER_SIG_PREFIX.len() + 2;
        if rom.get(after_id_tbl..after_id_tbl + LOADER_SIG_SUFFIX.len()) != Some(LOADER_SIG_SUFFIX)
        {
            continue;
        }

        let seg_off = match_pos & !0xffffusize;
        let seg_end = seg_off.saturating_add(0x10000).min(rom.len());
        let drv_seg = &rom[seg_off..seg_end];

        // Extract lut_default & lut_alt from `mov word ptr ss:[0x0c58], <lut>` (`36 c7 06 58 0c <lo> <hi>`)
        let local = match_pos - seg_off;
        let win = &drv_seg[local..local.saturating_add(64).min(drv_seg.len())];
        let mut luts = Vec::new();
        for w in win.windows(7) {
            if w[0] == 0x36
                && w[1] == 0xc7
                && w[2] == 0x06
                && w[3] == 0x58
                && w[4] == 0x0c
            {
                luts.push(u16::from_le_bytes([w[5], w[6]]));
            }
        }
        let lut_def_off = luts.first().copied().unwrap_or(0xc538);
        let lut_alt_off = luts.get(1).copied().unwrap_or(0xc438);

        let mut lut_default = [0u8; 256];
        let mut lut_alt = [0u8; 256];
        if let Some(s) = drv_seg.get(usize::from(lut_def_off)..usize::from(lut_def_off) + 256) {
            lut_default.copy_from_slice(s);
        } else {
            for (i, b) in lut_default.iter_mut().enumerate() {
                *b = i as u8;
            }
        }
        if let Some(s) = drv_seg.get(usize::from(lut_alt_off)..usize::from(lut_alt_off) + 256) {
            lut_alt.copy_from_slice(s);
        } else {
            lut_alt = lut_default;
        }

        // Read 24-bit master directory pointer from ROM1 bank 0 offset 0x0000
        let Some(dir_off) = read_u16_le(rom, 0) else {
            continue;
        };
        let dir_bank = usize::from(rom[2]);
        let dir_file_offset = dir_bank.saturating_mul(0x10000).saturating_add(usize::from(dir_off));
        let Some(raw_count) = read_u16_le(rom, dir_file_offset) else {
            continue;
        };
        let count = usize::from(raw_count).min(1024);
        if count == 0 {
            continue;
        }

        let mut bgm_tracks = Vec::new();
        let mut sfx_tracks = Vec::new();
        for i in 0..count {
            let rec_off = dir_file_offset.saturating_add(2).saturating_add(i * 6);
            let Some(off) = read_u16_le(rom, rec_off) else {
                break;
            };
            let Some(&bank) = rom.get(rec_off + 2) else {
                break;
            };
            let data_offset = usize::from(bank)
                .saturating_mul(0x10000)
                .saturating_add(usize::from(off));
            if data_offset < 0x14 || data_offset >= rom.len() {
                continue;
            }
            let Some(loop_offset) = read_u32_le(rom, data_offset - 0x14) else {
                continue;
            };
            let Some(length) = read_u32_le(rom, data_offset - 0x04) else {
                continue;
            };
            if length < SFX_MIN_SAMPLES
                || data_offset.saturating_add(length as usize) > rom.len()
                || loop_offset >= length
            {
                continue;
            }
            let use_alt_lut = i == 0;
            let lut = if use_alt_lut { &lut_alt } else { &lut_default };
            if is_silent_payload(rom, data_offset, length, lut) {
                continue;
            }
            let is_sfx = length < BGM_MIN_SAMPLES;
            let entry = StreamPcmEntry {
                dir_index: i as u16,
                is_sfx,
                data_offset,
                length,
                loop_offset,
                use_alt_lut,
            };
            if is_sfx {
                sfx_tracks.push(entry);
            } else {
                bgm_tracks.push(entry);
            }
        }

        let mut tracks = bgm_tracks;
        tracks.truncate(MAX_DISCOVERED_TRACKS);
        let rem = MAX_DISCOVERED_TRACKS.saturating_sub(tracks.len());
        tracks.extend(sfx_tracks.into_iter().take(rem));
        if tracks.is_empty() {
            continue;
        }

        return Ok(StreamPcmDiscovery {
            driver_seg_offset: seg_off,
            dir_file_offset,
            lut_default,
            lut_alt,
            tracks,
        });
    }

    Err(Error::Malformed("streaming PCM driver not found".into()))
}

/// Synthesize one discovered 12 kHz PCM stream into a 16-bit stereo 24 kHz WAV buffer.
pub fn render_stream_pcm_track_wav(
    rom: &[u8],
    disc: &StreamPcmDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let tr = disc.tracks.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;
    let clamped = clamp_render_seconds(max_seconds);
    let max_out_frames = ((f64::from(clamped) * f64::from(OUTPUT_HZ)).round() as usize)
        .clamp(1, (OUTPUT_HZ as usize).saturating_mul(MAX_RENDER_SECONDS as usize).min(MAX_FRAMES));
    let max_in_samples = (max_out_frames / 2).max(1);

    let payload_end = tr
        .data_offset
        .saturating_add(tr.length as usize)
        .min(rom.len());
    let payload = rom
        .get(tr.data_offset..payload_end)
        .ok_or_else(|| Error::Malformed("PCM stream payload out of bounds".into()))?;
    if payload.is_empty() {
        return Err(Error::Malformed("PCM stream payload is empty".into()));
    }

    let lut = if tr.use_alt_lut {
        &disc.lut_alt
    } else {
        &disc.lut_default
    };

    let has_loop = tr.loop_offset > 0 && (tr.loop_offset as usize) < payload.len();
    let total_in = if has_loop {
        max_in_samples
    } else {
        payload.len().min(max_in_samples)
    };

    // Upsample 12 kHz -> 24 kHz stereo (2 output frames per input sample, 2 channels per frame).
    let mut samples = Vec::with_capacity(total_in.saturating_mul(4));
    let mut pos = 0usize;
    let loop_start = tr.loop_offset as usize;
    for _ in 0..total_in {
        let raw = payload[pos];
        let decoded = lut[usize::from(raw)] as i8;
        // Scale by 192 (max magnitude 128 * 192 = 24,576 < 32,767: loud with zero clipping).
        let s = i16::from(decoded).saturating_mul(192);
        samples.push(s);
        samples.push(s);
        samples.push(s);
        samples.push(s);

        pos += 1;
        if pos >= payload.len() {
            if has_loop {
                pos = loop_start;
            } else {
                break;
            }
        }
    }

    let pcm = Pcm::try_interleaved(OUTPUT_HZ, 2, samples)?;
    pcm.to_wav_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x20000];
        // ROM1 bank 0 offset 0x0000 -> dir at bank 0, off 0x0100
        rom[0..3].copy_from_slice(&[0x00, 0x01, 0x00]);
        // Directory at 0x0100: count = 1, entry 0 -> bank 0, off 0x0200
        rom[0x0100..0x0102].copy_from_slice(&1u16.to_le_bytes());
        rom[0x0102..0x0105].copy_from_slice(&[0x00, 0x02, 0x00]);
        // 20-byte header at 0x01ec..0x0200: loop_offset = 0, length = 2000
        rom[0x01ec..0x01f0].copy_from_slice(&0u32.to_le_bytes());
        rom[0x01fc..0x0200].copy_from_slice(&2000u32.to_le_bytes());
        // Signed 8-bit square wave payload at 0x0200..0x0200+2000
        for i in 0..2000usize {
            rom[0x0200 + i] = if (i / 12) % 2 == 0 { 64 } else { (-64i8) as u8 };
        }

        // Driver segment at 0x10000: LOADER_SIG + LUTs at 0xc538 and 0xc438
        let drv = 0x10000usize;
        let mut p = drv + 0xc0a9;
        rom[p..p + LOADER_SIG_PREFIX.len()].copy_from_slice(LOADER_SIG_PREFIX);
        p += LOADER_SIG_PREFIX.len();
        rom[p..p + 2].copy_from_slice(&0xc3b8u16.to_le_bytes());
        p += 2;
        rom[p..p + LOADER_SIG_SUFFIX.len()].copy_from_slice(LOADER_SIG_SUFFIX);
        p += LOADER_SIG_SUFFIX.len() + 2;
        rom[p..p + 7].copy_from_slice(&[0x36, 0xc7, 0x06, 0x58, 0x0c, 0x38, 0xc5]);
        rom[p + 8..p + 15].copy_from_slice(&[0x36, 0xc7, 0x06, 0x58, 0x0c, 0x38, 0xc4]);
        for i in 0..256usize {
            rom[drv + 0xc538 + i] = i as u8;
            rom[drv + 0xc438 + i] = i as u8;
        }
        rom
    }

    #[test]
    fn discover_and_render_synthetic_stream_pcm() {
        let rom = build_synthetic_rom();
        let disc = discover_stream_pcm(&rom).expect("should discover driver");
        assert_eq!(disc.tracks.len(), 1);
        let wav = render_stream_pcm_track_wav(&rom, &disc, 0, 1.0).expect("should render WAV");
        assert!(wav.len() > 44);
        let (chunks, _) = wav[44..].as_chunks::<2>();
        let peak = chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 5000 && peak < 32767, "peak={peak}");
    }
}
