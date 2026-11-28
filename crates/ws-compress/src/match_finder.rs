//! Bounded hash-chain match finder for deterministic LZ encoders.

const HASH_BITS: usize = 12;
const HASH_SIZE: usize = 1 << HASH_BITS;
const NO_POS: u32 = u32::MAX;
const MAX_CHAIN: usize = 64;

#[inline]
fn hash2(a: u8, b: u8) -> usize {
    let v = (u32::from(a) << 8) | u32::from(b);
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn hash3(a: u8, b: u8, c: u8) -> usize {
    let v = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn hash4(a: u8, b: u8, c: u8, d: u8) -> usize {
    let v = (u32::from(a) << 24) | (u32::from(b) << 16) | (u32::from(c) << 8) | u32::from(d);
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

/// Fixed-memory hash-chain index supporting 2-byte, 3-byte, and 2-word (4-byte) keys.
pub(crate) struct HashChain {
    head: [u32; HASH_SIZE],
    prev: Vec<u32>,
    window_mask: usize,
}

impl HashChain {
    pub(crate) fn new(max_dist: usize) -> Self {
        let window_size = max_dist.saturating_add(1).next_power_of_two().max(256);
        Self {
            head: [NO_POS; HASH_SIZE],
            prev: vec![NO_POS; window_size],
            window_mask: window_size - 1,
        }
    }

    #[inline]
    fn push(&mut self, h: usize, pos: usize) {
        let slot = pos & self.window_mask;
        self.prev[slot] = self.head[h];
        self.head[h] = pos as u32;
    }

    #[inline]
    pub(crate) fn insert2(&mut self, src: &[u8], pos: usize) {
        if pos + 2 <= src.len() {
            let h = hash2(src[pos], src[pos + 1]);
            self.push(h, pos);
        }
    }

    #[inline]
    pub(crate) fn insert3(&mut self, src: &[u8], pos: usize) {
        if pos + 3 <= src.len() {
            let h = hash3(src[pos], src[pos + 1], src[pos + 2]);
            self.push(h, pos);
        }
    }

    #[inline]
    pub(crate) fn insert_range2(&mut self, src: &[u8], start: usize, len: usize) {
        let end = (start + len).min(src.len().saturating_sub(1));
        for p in start..end {
            self.insert2(src, p);
        }
    }

    #[inline]
    pub(crate) fn insert_range3(&mut self, src: &[u8], start: usize, len: usize) {
        let end = (start + len).min(src.len().saturating_sub(2));
        for p in start..end {
            self.insert3(src, p);
        }
    }

    #[inline]
    pub(crate) fn insert_word2(&mut self, src: &[u8], wpos: usize) {
        let byte_pos = wpos * 2;
        if byte_pos + 4 <= src.len() {
            let h = hash4(
                src[byte_pos],
                src[byte_pos + 1],
                src[byte_pos + 2],
                src[byte_pos + 3],
            );
            self.push(h, wpos);
        }
    }

    #[inline]
    pub(crate) fn insert_word_range2(&mut self, src: &[u8], start_w: usize, len_w: usize) {
        let limit_w = (src.len() / 2).saturating_sub(1);
        let end_w = (start_w + len_w).min(limit_w);
        for w in start_w..end_w {
            self.insert_word2(src, w);
        }
    }

    /// Walk up to `MAX_CHAIN` candidates matching the 3-byte hash at `pos`.
    /// Stops early if `visit(cand_pos)` returns `false`.
    #[inline]
    pub(crate) fn for_each_candidate3(
        &self,
        src: &[u8],
        pos: usize,
        max_dist: usize,
        mut visit: impl FnMut(usize) -> bool,
    ) {
        if pos + 3 > src.len() || max_dist == 0 {
            return;
        }
        let h = hash3(src[pos], src[pos + 1], src[pos + 2]);
        let mut cur = self.head[h];
        let mut steps = 0usize;
        while cur != NO_POS && steps < MAX_CHAIN {
            let cand = cur as usize;
            if pos <= cand || pos - cand > max_dist {
                break;
            }
            if !visit(cand) {
                break;
            }
            let next = self.prev[cand & self.window_mask];
            if next >= cur {
                break;
            }
            cur = next;
            steps += 1;
        }
    }

    /// Find the longest match at `pos` within `1..=max_dist` satisfying `allow_dist(dist)`.
    /// Returns `Some((dist, len))`.
    pub(crate) fn find_best_filtered(
        &self,
        src: &[u8],
        pos: usize,
        min_match: usize,
        max_match: usize,
        max_dist: usize,
        allow_dist: impl Fn(usize) -> bool,
    ) -> Option<(usize, usize)> {
        let max_len = (src.len() - pos).min(max_match);
        if max_len < min_match || max_dist == 0 || pos == 0 {
            return None;
        }
        let h = if min_match <= 2 {
            hash2(src[pos], src[pos + 1])
        } else {
            hash3(src[pos], src[pos + 1], src[pos + 2])
        };

        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let mut cur = self.head[h];
        let mut steps = 0usize;

        while cur != NO_POS && steps < MAX_CHAIN {
            let cand = cur as usize;
            if pos <= cand || pos - cand > max_dist {
                break;
            }
            let dist = pos - cand;
            if allow_dist(dist)
                && src[cand] == src[pos]
                && src[cand + 1] == src[pos + 1]
                && (min_match <= 2 || src[cand + 2] == src[pos + 2])
            {
                let mut l = if min_match <= 2 { 2 } else { 3 };
                while l < max_len && src[cand + l] == src[pos + l] {
                    l += 1;
                }
                if l >= min_match && l > best_len {
                    best_len = l;
                    best_dist = dist;
                    if best_len == max_len {
                        break;
                    }
                }
            }
            let next = self.prev[cand & self.window_mask];
            if next >= cur {
                break;
            }
            cur = next;
            steps += 1;
        }

        (best_len >= min_match).then_some((best_dist, best_len))
    }

    /// Find the longest match at `pos` within `1..=max_dist`.
    /// Returns `Some((dist, len))`.
    #[inline]
    pub(crate) fn find_best(
        &self,
        src: &[u8],
        pos: usize,
        min_match: usize,
        max_match: usize,
        max_dist: usize,
    ) -> Option<(usize, usize)> {
        self.find_best_filtered(src, pos, min_match, max_match, max_dist, |_| true)
    }

    /// Find the longest word-aligned match (>= 2 words) at word index `wpos`.
    /// Returns `Some((dist_words, len_words))`.
    pub(crate) fn find_best_word(
        &self,
        src: &[u8],
        wpos: usize,
        max_len_words: usize,
        max_dist_words: usize,
    ) -> Option<(usize, usize)> {
        let total_words = src.len() / 2;
        let max_len = (total_words - wpos).min(max_len_words);
        if max_len < 2 || max_dist_words == 0 || wpos == 0 {
            return None;
        }
        let byte_pos = wpos * 2;
        let h = hash4(
            src[byte_pos],
            src[byte_pos + 1],
            src[byte_pos + 2],
            src[byte_pos + 3],
        );

        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let mut cur = self.head[h];
        let mut steps = 0usize;

        while cur != NO_POS && steps < MAX_CHAIN {
            let cand_w = cur as usize;
            if wpos <= cand_w || wpos - cand_w > max_dist_words {
                break;
            }
            let cand_b = cand_w * 2;
            if src[cand_b] == src[byte_pos]
                && src[cand_b + 1] == src[byte_pos + 1]
                && src[cand_b + 2] == src[byte_pos + 2]
                && src[cand_b + 3] == src[byte_pos + 3]
            {
                let mut lw = 2usize;
                while lw < max_len
                    && src[cand_b + lw * 2] == src[byte_pos + lw * 2]
                    && src[cand_b + lw * 2 + 1] == src[byte_pos + lw * 2 + 1]
                {
                    lw += 1;
                }
                if lw > best_len {
                    best_len = lw;
                    best_dist = wpos - cand_w;
                    if best_len == max_len {
                        break;
                    }
                }
            }
            let next = self.prev[cand_w & self.window_mask];
            if next >= cur {
                break;
            }
            cur = next;
            steps += 1;
        }

        (best_len >= 2).then_some((best_dist, best_len))
    }
}
