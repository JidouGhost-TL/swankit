//! Banked 6-bit DPCM / 8-bit RLE PCM streaming voice driver (`ws.sound.dpcm-stream`).
//!
//! Streams playlists of ROM-banked audio chunks through WonderSwan Channel 2
//! Voice mode (`0x89`) via an HBlank timer interrupt. Supports both 8-bit RLE
//! unsigned PCM (`codec == 0`) and 6-bit packed signed-delta DPCM (`codec != 0`,
//! 4 samples packed into 3 bytes), multi-chunk continuations, and `0xFFFE` /
//! `0xFFFF` playlist loops.

use crate::drivers::common::{find_subslice, linear_seg_to_file_offset, read_u16_le};
use crate::hardware::OUTPUT_HZ;
use crate::preview::{clamp_render_seconds, DiscoveredTrack, MAX_RENDER_SECONDS};
use crate::render::MAX_FRAMES;
use formatkit_core::{Error, Result};

/// Maximum playlist pointer entries scanned during discovery.
const MAX_PLAYLISTS: usize = 64;
/// Maximum `u16` entries read from a single playlist.
const MAX_PLAYLIST_ITEMS: usize = 256;
/// Maximum chained continuation chunks followed per asset ID.
const MAX_CONTINUATIONS: usize = 16;

/// Static discovery metadata for a `ws.sound.dpcm-stream` driver image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpcmStreamDiscovery {
    pub code_seg_offset: usize,
    pub asset_table_offset: usize,
    pub asset_segment: u16,
    pub len_table_offset: u16,
    pub cont_table_offset: u16,
    pub playlist_table_offset: u16,
    pub max_asset_id: u16,
    pub playlists: Vec<DpcmPlaylist>,
}

/// One discovered BGM playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpcmPlaylist {
    pub playlist_index: u16,
    pub playlist_offset: u16,
    pub loop_index: Option<usize>,
    pub asset_ids: Vec<u16>,
}

impl DpcmStreamDiscovery {
    pub fn to_discovered_tracks(&self) -> Vec<DiscoveredTrack> {
        self.playlists
            .iter()
            .enumerate()
            .map(|(i, pl)| DiscoveredTrack {
                index: i,
                name: format!("BGM {:02}", i + 1),
                offset: self
                    .code_seg_offset
                    .saturating_add(usize::from(pl.playlist_offset)),
                first_track: pl.playlist_index,
                track_count: 1,
                channels: vec![1],
                estimated_seconds: 30.0,
                kind: "bgm".to_owned(),
            })
            .collect()
    }
}

/// Look up `(file_offset, byte_len, cont_flag)` for an asset ID.
fn lookup_asset(
    rom: &[u8],
    disc: &DpcmStreamDiscovery,
    asset_id: u16,
) -> Option<(usize, usize, u8)> {
    if asset_id >= disc.max_asset_id {
        return None;
    }
    let bank_count = rom.len() / 0x10000;
    if bank_count == 0 {
        return None;
    }
    let a_pos = disc
        .asset_table_offset
        .saturating_add(usize::from(asset_id).saturating_mul(3));
    let off = read_u16_le(rom, a_pos)?;
    let bank = *rom.get(a_pos.saturating_add(2))?;
    let seg_end = disc.code_seg_offset.saturating_add(0x10000).min(rom.len());
    let seg = rom.get(disc.code_seg_offset..seg_end)?;
    let length = read_u16_le(
        seg,
        usize::from(disc.len_table_offset).saturating_add(usize::from(asset_id) * 2),
    )?;
    if length < 2 {
        return None;
    }
    let cflag = seg
        .get(usize::from(disc.cont_table_offset).saturating_add(usize::from(asset_id)))
        .copied()
        .unwrap_or(1);
    let file_off = (usize::from(bank) % bank_count)
        .saturating_mul(0x10000)
        .saturating_add(usize::from(off));
    if file_off >= rom.len() {
        return None;
    }
    Some((file_off, usize::from(length), cflag))
}

/// Discover a `ws.sound.dpcm-stream` driver in `rom` by scanning all occurrences
/// of its 6-bit packed DPCM HBlank decoder.
pub fn discover_dpcm_stream(rom: &[u8]) -> Result<DpcmStreamDiscovery> {
    // 6-bit packed DPCM bit-accumulator signature:
    //   SHL CL,1; SHR AL,CL; OR ES:[hi_acc],AL
    const DPCM_ISR_SIG: &[u8] = &[0xd0, 0xe1, 0xd2, 0xe8, 0x26, 0x08, 0x06];
    // 3-byte asset lookup: MOV BX,0; ADD BX,AX; SHL AX,1; ADD BX,AX; MOV AX,[BX]
    const ASSET_LOOKUP_SIG: &[u8] = &[
        0xbb, 0x00, 0x00, 0x03, 0xd8, 0xd1, 0xe0, 0x03, 0xd8, 0x8b, 0x07,
    ];
    // Length table lookup tail: SHL AX,1; ADD BX,AX; MOV AX,CS:[BX]
    const LEN_TBL_TAIL: &[u8] = &[0xd1, 0xe0, 0x03, 0xd8, 0x2e, 0x8b, 0x07];
    // Continuation flag check: MOV AL,CS:[BX+SI]; CMP AL,1
    const CONT_SIG: &[u8] = &[0x2e, 0x8a, 0x00, 0x3c, 0x01];
    // Playlist pointer fetch: SHL SI,1; MOV AX,CS:[BX+SI]; MOV ES:[cur],AX
    const PLAYLIST_SIG: &[u8] = &[0xd1, 0xe6, 0x2e, 0x8b, 0x00, 0x26, 0xa3];

    let mut search_from = 0usize;
    let mut visited_segs = Vec::new();
    while search_from < rom.len() {
        let Some(rel) = find_subslice(&rom[search_from..], DPCM_ISR_SIG) else {
            break;
        };
        let hit = search_from + rel;
        search_from = hit + 1;

        let code_seg_offset = hit & !0xffff;
        if visited_segs.contains(&code_seg_offset) {
            continue;
        }
        visited_segs.push(code_seg_offset);

        let code_end = code_seg_offset.saturating_add(0x10000).min(rom.len());
        let seg = &rom[code_seg_offset..code_end];

        // Locate asset_lookup in seg
        let Some(al_pos) = find_subslice(seg, ASSET_LOOKUP_SIG) else {
            continue;
        };
        // Preceding `MOV AX,<asset_seg>; MOV DS,AX` (B8 lo hi 8E D8) within 12 bytes before al_pos
        let pre_start = al_pos.saturating_sub(12);
        let pre = &seg[pre_start..al_pos];
        let mut asset_segment = None;
        for i in 0..pre.len().saturating_sub(4) {
            if pre[i] == 0xb8 && pre[i + 3] == 0x8e && pre[i + 4] == 0xd8 {
                asset_segment = read_u16_le(pre, i + 1);
                break;
            }
        }
        let Some(asset_segment) = asset_segment else {
            continue;
        };
        let Some(asset_table_offset) = linear_seg_to_file_offset(rom.len(), asset_segment) else {
            continue;
        };

        // Locate len_table_offset right after al_pos
        let after_al = &seg[al_pos..seg.len().min(al_pos.saturating_add(0x40))];
        let Some(lt_rel) = find_subslice(after_al, LEN_TBL_TAIL) else {
            continue;
        };
        // `MOV BX,<len_tbl>` (BB lo hi) appears 7 bytes before LEN_TBL_TAIL (before `26 A1 lo hi`)
        let len_table_offset = if lt_rel >= 7 && after_al[lt_rel - 7] == 0xbb {
            read_u16_le(after_al, lt_rel - 6)
        } else {
            None
        };
        let Some(len_table_offset) = len_table_offset else {
            continue;
        };

        // Locate cont_table_offset: `MOV BX,<cont_tbl>; MOV SI,ES:[cur]` (8 bytes before CONT_SIG)
        let mut cont_table_offset = None;
        let mut c_from = 0usize;
        while c_from < seg.len() {
            let Some(crel) = find_subslice(&seg[c_from..], CONT_SIG) else {
                break;
            };
            let cpos = c_from + crel;
            c_from = cpos + 1;
            if cpos >= 8 && seg[cpos - 8] == 0xbb {
                cont_table_offset = read_u16_le(seg, cpos - 7);
                break;
            }
        }
        let Some(cont_table_offset) = cont_table_offset else {
            continue;
        };
        if len_table_offset <= cont_table_offset {
            continue;
        }
        let max_asset_id = len_table_offset - cont_table_offset;

        // Locate playlist pointer table: `MOV BX,<pl_tbl>` 8 bytes before PLAYLIST_SIG
        let mut playlist_table_offset = None;
        let mut p_from = 0usize;
        while p_from < seg.len() {
            let Some(prel) = find_subslice(&seg[p_from..], PLAYLIST_SIG) else {
                break;
            };
            let ppos = p_from + prel;
            p_from = ppos + 1;
            if ppos >= 8
                && seg[ppos - 8] == 0xbb
                && seg.get(ppos + 9..ppos + 11) == Some(&[0x26, 0xa3])
            {
                playlist_table_offset = read_u16_le(seg, ppos - 7);
                break;
            }
        }
        let Some(playlist_table_offset) = playlist_table_offset else {
            continue;
        };

        let mut disc = DpcmStreamDiscovery {
            code_seg_offset,
            asset_table_offset,
            asset_segment,
            len_table_offset,
            cont_table_offset,
            playlist_table_offset,
            max_asset_id,
            playlists: Vec::new(),
        };

        let mut seen_ptrs = Vec::new();
        let mut min_target = usize::MAX;
        let pl_base = usize::from(playlist_table_offset);

        for idx in 0..MAX_PLAYLISTS {
            let entry_pos = pl_base.saturating_add(idx * 2);
            if entry_pos.saturating_add(2) > seg.len() || entry_pos >= min_target {
                break;
            }
            let Some(ptr) = read_u16_le(seg, entry_pos) else {
                break;
            };
            let ptr_u = usize::from(ptr);
            if ptr_u < pl_base || ptr_u >= usize::from(cont_table_offset) {
                break;
            }
            if ptr_u < min_target {
                min_target = ptr_u;
            }
            if seen_ptrs.contains(&ptr) {
                continue;
            }

            let mut loop_index = None;
            let mut asset_ids = Vec::new();
            let mut terminated = false;
            for item in 0..MAX_PLAYLIST_ITEMS {
                let Some(val) = read_u16_le(seg, ptr_u.saturating_add(item * 2)) else {
                    break;
                };
                if val == 0xffff {
                    terminated = true;
                    break;
                }
                if val == 0xfffe {
                    loop_index = Some(asset_ids.len());
                    continue;
                }
                if val >= max_asset_id {
                    asset_ids.clear();
                    break;
                }
                asset_ids.push(val);
            }
            if !terminated || asset_ids.is_empty() {
                continue;
            }
            // Verify at least one asset resolves to valid audio data with a recognized header.
            let has_audio = asset_ids.iter().any(|&aid| {
                if let Some((fpos, len, _)) = lookup_asset(rom, &disc, aid) {
                    if let Some(&hdr) = rom.get(fpos) {
                        let codec = hdr >> 4;
                        let rate = hdr & 0x0f;
                        return len >= 4
                            && matches!(codec, 0 | 1 | 4 | 5 | 6)
                            && matches!(rate, 1..=4);
                    }
                }
                false
            });
            if !has_audio {
                continue;
            }
            seen_ptrs.push(ptr);
            disc.playlists.push(DpcmPlaylist {
                playlist_index: idx as u16,
                playlist_offset: ptr,
                loop_index,
                asset_ids,
            });
        }

        if !disc.playlists.is_empty() {
            return Ok(disc);
        }
    }

    Err(Error::Unsupported(
        "no dpcm-stream sound driver found".into(),
    ))
}

/// Decode one banked asset chunk (and any chained continuations) into
/// `(sample_step_numerator, unsigned_8bit_samples)`.
///
/// `sample_step_numerator` is relative to 24 kHz output (`denominator = 0xA0`):
/// - `rate_code == 1`: `0xA0` (24,000 Hz)
/// - `rate_code == 2`: `0x50` (12,000 Hz — 1 sample per HBlank)
/// - `rate_code == 3`: `0x35` (~7,950 Hz)
/// - `rate_code == 4`: `0x28` (6,000 Hz)
fn decode_asset_chunk(
    rom: &[u8],
    disc: &DpcmStreamDiscovery,
    start_aid: u16,
    max_samples: usize,
    out: &mut Vec<u8>,
) -> u32 {
    let Some((first_fpos, first_len, first_cflag)) = lookup_asset(rom, disc, start_aid) else {
        return 0x50;
    };
    let Some(&hdr) = rom.get(first_fpos) else {
        return 0x50;
    };
    let codec = hdr >> 4;
    let rate_code = hdr & 0x0f;
    let step_num = match rate_code {
        1 => 0xa0u32,
        2 => 0x50u32,
        3 => 0x35u32,
        4 => 0x28u32,
        _ => 0x50u32,
    };

    let mut cur_aid = start_aid;
    let mut cur_fpos = first_fpos;
    let mut cur_len = first_len;
    let mut cur_cflag = first_cflag;
    let mut acc: u8 = 0x80;
    let mut rem: u8 = 4;
    let mut hi_acc: u8 = 0;

    for chain in 0..MAX_CONTINUATIONS {
        if out.len() >= max_samples {
            break;
        }
        let data_end = cur_fpos.saturating_add(cur_len).min(rom.len());
        let Some(data) = rom.get(cur_fpos..data_end) else {
            break;
        };
        let mut pos = if chain == 0 {
            if codec == 0 {
                1usize
            } else {
                2usize
            }
        } else {
            0usize
        };

        if codec == 0 {
            // 8-bit unsigned RLE PCM
            while pos < data.len() && out.len() < max_samples {
                let b = data[pos];
                if b != 0 {
                    out.push(b);
                    pos += 1;
                } else {
                    if pos + 2 >= data.len() {
                        break;
                    }
                    let val = data[pos + 1];
                    let cnt = usize::from(data[pos + 2]).min(max_samples - out.len());
                    out.resize(out.len() + cnt, val);
                    pos += 3;
                }
            }
        } else {
            // 6-bit packed signed-delta DPCM (4 samples per 3 bytes)
            while pos < data.len() && out.len() < max_samples {
                rem = rem.wrapping_sub(1);
                if rem == 0 {
                    let mut d = hi_acc & 0x3f;
                    if d & 0x20 != 0 {
                        d |= 0xc0;
                    }
                    acc = acc.wrapping_add(d);
                    out.push(acc);
                    hi_acc = 0;
                    rem = 4;
                } else {
                    let b = data[pos];
                    pos += 1;
                    hi_acc |= (b & 0xc0) >> (rem * 2);
                    let mut d = b & 0x3f;
                    if d & 0x20 != 0 {
                        d |= 0xc0;
                    }
                    acc = acc.wrapping_add(d);
                    out.push(acc);
                }
            }
        }

        if cur_cflag <= 1 {
            break;
        }
        cur_aid = cur_aid.saturating_add(1);
        let Some((nf, nl, nc)) = lookup_asset(rom, disc, cur_aid) else {
            break;
        };
        cur_fpos = nf;
        cur_len = nl;
        cur_cflag = nc;
    }

    step_num
}

/// Synthesize one discovered `ws.sound.dpcm-stream` playlist to a 24 kHz stereo WAV.
pub fn render_dpcm_stream_track_wav(
    rom: &[u8],
    disc: &DpcmStreamDiscovery,
    track_index: usize,
    max_seconds: f32,
) -> Result<Vec<u8>> {
    let playlist = disc.playlists.get(track_index).ok_or(Error::InvalidField {
        what: "sound track index",
        value: track_index as u64,
    })?;

    let clamped = clamp_render_seconds(max_seconds);
    let max_allowed_frames = (OUTPUT_HZ as usize)
        .saturating_mul(MAX_RENDER_SECONDS as usize)
        .min(MAX_FRAMES);
    let target_frames =
        ((f64::from(clamped) * f64::from(OUTPUT_HZ)).round() as usize).clamp(1, max_allowed_frames);

    let mut stereo_pcm: Vec<i16> = Vec::with_capacity(target_frames.saturating_mul(2));
    let mut chunk_buf: Vec<u8> = Vec::with_capacity(65_536);

    let mut item_idx = 0usize;
    let mut phase: u32 = 0;
    let mut cur_sample: i16 = 0;
    let mut total_items_played = 0usize;

    while stereo_pcm.len() / 2 < target_frames && total_items_played < 512 {
        if item_idx >= playlist.asset_ids.len() {
            if let Some(loop_idx) = playlist.loop_index {
                if loop_idx < playlist.asset_ids.len() {
                    item_idx = loop_idx;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let aid = playlist.asset_ids[item_idx];
        item_idx += 1;
        total_items_played += 1;

        let frames_left = target_frames.saturating_sub(stereo_pcm.len() / 2);
        chunk_buf.clear();
        let step_num = decode_asset_chunk(
            rom,
            disc,
            aid,
            frames_left.saturating_add(16),
            &mut chunk_buf,
        );
        if chunk_buf.is_empty() {
            continue;
        }

        let mut src_idx = 0usize;
        while src_idx < chunk_buf.len() && stereo_pcm.len() / 2 < target_frames {
            phase = phase.saturating_add(step_num);
            while phase >= 0xa0 && src_idx < chunk_buf.len() {
                phase -= 0xa0;
                let s = i32::from(chunk_buf[src_idx]) - 128;
                cur_sample = (s * 192) as i16;
                src_idx += 1;
            }
            stereo_pcm.push(cur_sample);
            stereo_pcm.push(cur_sample);
        }
    }

    drop(chunk_buf);
    if stereo_pcm.is_empty() {
        stereo_pcm.push(0);
        stereo_pcm.push(0);
    }

    crate::drivers::common::finish_stereo_pcm_wav(stereo_pcm, 1 << 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_dpcm_rom() -> Vec<u8> {
        // 128 KiB ROM: bank 0 (0x00000..0x10000) holds audio chunks;
        // bank 1 (0x10000..0x20000, seg 0xF000) holds code + tables.
        let mut rom = vec![0u8; 0x20000];
        let seg = 0x10000usize;

        // Asset 0 in bank 0 at 0x0000: RLE PCM (hdr=0x02: codec=0, rate=12kHz)
        // Alternating high/low samples for an audible square-ish tone.
        rom[0] = 0x02;
        for i in 0..64usize {
            let base = 1 + i * 6;
            rom[base] = 0x00;
            rom[base + 1] = 0xb0;
            rom[base + 2] = 12;
            rom[base + 3] = 0x00;
            rom[base + 4] = 0x50;
            rom[base + 5] = 12;
        }
        let rle_len: u16 = 1 + 64 * 6;

        // Asset 1 in bank 0 at 0x0400: 6-bit packed DPCM (hdr=0x62, pad=0x00)
        // Encode +8, -8, +8, -8 delta pattern across 3-byte packets.
        rom[0x0400] = 0x62;
        rom[0x0401] = 0x00;
        let d3: u8 = 0x38;
        for i in 0..100usize {
            let p = 0x0402 + i * 3;
            // d0=+8 (0x08), d1=-8 (0x38), d2=+8 (0x08), d3=-8 (0x38)
            rom[p] = 0x08 | ((d3 & 0x03) << 6);
            rom[p + 1] = 0x38 | (((d3 >> 2) & 0x03) << 6);
            rom[p + 2] = 0x08 | (((d3 >> 4) & 0x03) << 6);
        }
        let dpcm_len: u16 = 2 + 100 * 3;

        // 3-byte asset table at 0xF800 (file offset 0x18000):
        let atbl = 0x18000usize;
        rom[atbl..atbl + 3].copy_from_slice(&[0x00, 0x00, 0x00]); // aid 0 -> bank 0, off 0x0000
        rom[atbl + 3..atbl + 6].copy_from_slice(&[0x00, 0x04, 0x00]); // aid 1 -> bank 0, off 0x0400

        // Code in seg (0x10000):
        // 1. DPCM ISR signature at 0x0100
        rom[seg + 0x0100..seg + 0x0107]
            .copy_from_slice(&[0xd0, 0xe1, 0xd2, 0xe8, 0x26, 0x08, 0x06]);

        // 2. Asset lookup at 0x0200:
        //    MOV AX,0xF800; MOV DS,AX; MOV AX,ES:[0x0D5E];
        //    MOV BX,0; ADD BX,AX; SHL AX,1; ADD BX,AX; MOV AX,[BX];
        //    MOV BX,0x2010; MOV AX,ES:[0x0D5E]; SHL AX,1; ADD BX,AX; MOV AX,CS:[BX]
        rom[seg + 0x0200..seg + 0x0222].copy_from_slice(&[
            0xb8, 0x00, 0xf8, 0x8e, 0xd8, 0x26, 0xa1, 0x5e, 0x0d, 0xbb, 0x00, 0x00, 0x03, 0xd8,
            0xd1, 0xe0, 0x03, 0xd8, 0x8b, 0x07, 0xbb, 0x10, 0x20, 0x26, 0xa1, 0x5e, 0x0d, 0xd1,
            0xe0, 0x03, 0xd8, 0x2e, 0x8b, 0x07,
        ]);

        // 3. Continuation flag check at 0x0300:
        //    MOV BX,0x2000; MOV SI,ES:[0x09BF]; MOV AL,CS:[BX+SI]; CMP AL,1
        rom[seg + 0x0300..seg + 0x030d].copy_from_slice(&[
            0xbb, 0x00, 0x20, 0x26, 0x8b, 0x36, 0xbf, 0x09, 0x2e, 0x8a, 0x00, 0x3c, 0x01,
        ]);

        // 4. Playlist pointer loader at 0x0400:
        //    MOV BX,0x1000; MOV SI,ES:[0x0D36]; SHL SI,1; MOV AX,CS:[BX+SI];
        //    MOV ES:[0x09DB],AX; MOV ES:[0x09DD],AX
        rom[seg + 0x0400..seg + 0x0415].copy_from_slice(&[
            0xbb, 0x00, 0x10, 0x26, 0x8b, 0x36, 0x36, 0x0d, 0xd1, 0xe6, 0x2e, 0x8b, 0x00, 0x26,
            0xa3, 0xdb, 0x09, 0x26, 0xa3, 0xdd, 0x09,
        ]);

        // Playlist pointer table at 0x1000: [0x1006, 0x100E, 0x1006 (dup)]
        rom[seg + 0x1000..seg + 0x1006].copy_from_slice(&[0x06, 0x10, 0x0e, 0x10, 0x06, 0x10]);
        // Playlist 0 at 0x1006: [0xFFFE, 0, 0xFFFF] (RLE)
        rom[seg + 0x1006..seg + 0x100e]
            .copy_from_slice(&[0xfe, 0xff, 0x00, 0x00, 0xff, 0xff, 0, 0]);
        // Playlist 1 at 0x100E: [0xFFFE, 1, 0xFFFF] (6-bit DPCM)
        rom[seg + 0x100e..seg + 0x1014].copy_from_slice(&[0xfe, 0xff, 0x01, 0x00, 0xff, 0xff]);

        // Continuation table at 0x2000 (16 entries = max_asset_id)
        rom[seg + 0x2000] = 1;
        rom[seg + 0x2001] = 1;
        // Length table at 0x2010
        rom[seg + 0x2010..seg + 0x2012].copy_from_slice(&rle_len.to_le_bytes());
        rom[seg + 0x2012..seg + 0x2014].copy_from_slice(&dpcm_len.to_le_bytes());

        rom
    }

    #[test]
    fn dpcm_stream_synthetic_discover_and_render() {
        let rom = build_synthetic_dpcm_rom();
        let disc = discover_dpcm_stream(&rom).expect("should discover synthetic dpcm-stream");
        assert_eq!(
            disc.playlists.len(),
            2,
            "duplicate playlist pointer must be deduplicated"
        );

        for track_idx in 0..2 {
            let wav = render_dpcm_stream_track_wav(&rom, &disc, track_idx, 1.0).expect("render");
            assert!(wav.len() > 44);
            let (chunks, _) = wav[44..].as_chunks::<2>();
            let max_abs = chunks
                .iter()
                .map(|&[lo, hi]| i16::from_le_bytes([lo, hi]).unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_abs > 500,
                "track {track_idx} expected audible PCM, got {max_abs}"
            );
            assert!(max_abs < 32760, "track {track_idx} clipped: {max_abs}");
        }
    }

    #[test]
    fn dpcm_stream_rejects_empty_and_garbage() {
        assert!(discover_dpcm_stream(&[]).is_err());
        assert!(discover_dpcm_stream(&[0u8; 4096]).is_err());
    }
}
