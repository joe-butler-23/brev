use crate::catalog::Catalog;
use crate::wayland::{
    KeyPress, XKB_KEY_BACKSPACE, XKB_KEY_DELETE, XKB_KEY_DOWN, XKB_KEY_END, XKB_KEY_ESCAPE, XKB_KEY_HOME,
    XKB_KEY_KP_ENTER, XKB_KEY_LEFT, XKB_KEY_PAGE_DOWN, XKB_KEY_PAGE_UP, XKB_KEY_RETURN, XKB_KEY_RIGHT,
    XKB_KEY_TAB, XKB_KEY_UP,
};

pub const RING_CAP: usize = 64;
pub const IDLE_RESET_MS: u32 = 4_000;
const TAIL_CAP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FireAction {
    pub entry_idx: usize,
    pub backspaces: usize,
    tail: [u8; TAIL_CAP],
    tail_len: u8,
}

impl FireAction {
    pub fn from_tail(entry_idx: usize, backspaces: usize, tail_chars: &[char]) -> Option<Self> {
        let mut tail = [0u8; TAIL_CAP];
        let mut len = 0usize;
        for &c in tail_chars {
            let mut b = [0u8; 4];
            let enc = c.encode_utf8(&mut b).as_bytes();
            if len + enc.len() > TAIL_CAP {
                return None;
            }
            tail[len..len + enc.len()].copy_from_slice(enc);
            len += enc.len();
        }
        Some(Self { entry_idx, backspaces, tail, tail_len: len as u8 })
    }

    #[inline]
    pub fn tail_str(&self) -> &str {
        std::str::from_utf8(&self.tail[..self.tail_len as usize]).unwrap_or("")
    }
}

#[derive(Clone, Copy)]
struct CompiledRule {
    char_off: u32,
    char_len: u16,
    entry_idx: u32,
    last_ch: char,
}

#[derive(Clone, Copy)]
enum StreamPhase {
    Tracking,
    Staged(FireAction),
}

#[inline]
fn fold_key_char(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

#[inline]
fn bloom_bit(ch: char) -> u64 {
    1u64 << ((ch as u32).wrapping_mul(0x9E37_79B1) >> 26)
}

/// Flat-Arena Rolling Suffix Matcher (`0` heap allocations/keystroke) + Total Key-Quiescence Stager.
#[derive(Clone)]
pub struct RollingMatcher {
    rules: Vec<CompiledRule>,
    rule_chars: Vec<char>,
    max_len: usize,
    any_char_bloom: u64,
    had_shadow: bool,

    buf: [char; RING_CAP],
    len: usize,
    last_key_ms: Option<u32>,
    phase: StreamPhase,
}

impl RollingMatcher {
    pub fn compile_catalog(cat: &Catalog) -> Self {
        let mut pairs = Vec::new();
        for (idx, e) in cat.entries.iter().enumerate() {
            for t in &e.triggers {
                pairs.push((t.as_str(), idx));
            }
        }
        Self::compile_slice(&pairs)
    }

    pub fn compile_slice(triggers: &[(&str, usize)]) -> Self {
        let mut rules = Vec::with_capacity(triggers.len());
        let mut rule_chars = Vec::new();
        let mut max_len = 0usize;
        let mut any_char_bloom = 0u64;

        for &(trig, entry_idx) in triggers {
            if trig.is_empty() {
                continue;
            }
            let off = rule_chars.len() as u32;
            let mut clen = 0usize;
            let mut last_ch = '\0';
            for ch in trig.chars() {
                if clen >= RING_CAP - 2 {
                    break;
                }
                any_char_bloom |= bloom_bit(ch);
                last_ch = ch;
                rule_chars.push(ch);
                clen += 1;
            }
            if clen == 0 {
                continue;
            }
            max_len = max_len.max(clen);
            rules.push(CompiledRule {
                char_off: off,
                char_len: clen as u16,
                entry_idx: entry_idx as u32,
                last_ch,
            });
        }

        Self {
            rules,
            rule_chars,
            max_len,
            any_char_bloom,
            had_shadow: false,
            buf: ['\0'; RING_CAP],
            len: 0,
            last_key_ms: None,
            phase: StreamPhase::Tracking,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.len = 0;
        self.had_shadow = false;
        self.last_key_ms = None;
        self.phase = StreamPhase::Tracking;
    }

    #[inline]
    pub fn backspace(&mut self) {
        if self.len > 0 {
            self.len -= 1;
            self.had_shadow = true;
        }
    }

    #[inline]
    fn min_extensible_start_at(&self, end: usize) -> Option<usize> {
        let mut min_st: Option<usize> = None;
        for r in &self.rules {
            let max_p = (r.char_len as usize).saturating_sub(1);
            for plen in (1..=max_p.min(end)).rev() {
                let st = end - plen;
                if min_st.is_some_and(|m| st >= m) {
                    continue;
                }
                if self.buf[st..end] == self.rule_chars[r.char_off as usize..r.char_off as usize + plen] {
                    min_st = Some(st);
                    break;
                }
            }
        }
        min_st
    }

    #[inline]
    fn best_match_at(&self, end: usize) -> Option<(usize, usize)> {
        let last_ch = self.buf[end - 1];
        let mut best: Option<(usize, usize)> = None;
        for r in &self.rules {
            let rlen = r.char_len as usize;
            if r.last_ch != last_ch || end < rlen {
                continue;
            }
            let st = end - rlen;
            if best.is_some_and(|(bs, _)| st >= bs) {
                continue;
            }
            if self.buf[st..end] == self.rule_chars[r.char_off as usize..r.char_off as usize + rlen] {
                best = Some((st, r.entry_idx as usize));
            }
        }
        best
    }

    #[cfg(test)]
    #[inline]
    pub fn feed_char(&mut self, ch: char) -> Option<FireAction> {
        self.feed_char_internal(ch, None)
    }

    pub fn feed_char_at(&mut self, ch: char, now_ms: u32) -> Option<FireAction> {
        self.feed_char_internal(ch, Some(now_ms))
    }

    fn feed_char_internal(&mut self, ch: char, now_ms: Option<u32>) -> Option<FireAction> {
        if let Some(now) = now_ms {
            if let Some(prev) = self.last_key_ms
                && now.wrapping_sub(prev) > IDLE_RESET_MS
            {
                self.len = 0;
                self.had_shadow = false;
            }
            self.last_key_ms = Some(now);
        }

        if self.max_len == 0 {
            return None;
        }

        if self.len == RING_CAP {
            self.buf.copy_within(1..RING_CAP, 0);
            self.len = RING_CAP - 1;
        }
        self.buf[self.len] = ch;
        self.len += 1;

        if (self.any_char_bloom & bloom_bit(ch)) == 0 && !self.had_shadow {
            return None;
        }

        let n = self.len;
        let best = self.best_match_at(n);
        let min_ext = if best.is_some() || self.had_shadow {
            self.min_extensible_start_at(n)
        } else {
            None
        };

        if let Some((b_start, b_entry)) = best {
            if !min_ext.is_some_and(|ms| ms <= b_start) {
                let act = FireAction::from_tail(b_entry, n - b_start, &[]);
                self.reset();
                return act;
            }
            self.had_shadow = true;
        }

        if self.had_shadow {
            let floor = n.saturating_sub(self.max_len + 1).max(1);
            let mut keep_shadow = best.is_some();
            // Do not break early on an inner still-shadowed suffix: an outer earlier trigger may now be unshadowed.
            for end_pos in (floor..n).rev() {
                if let Some((cst, cidx)) = self.best_match_at(end_pos) {
                    let shadowed_all = (end_pos..n)
                        .all(|k| self.min_extensible_start_at(k).is_some_and(|ms| ms <= cst));
                    if shadowed_all {
                        if !min_ext.is_some_and(|ms| ms <= cst) {
                            let act = FireAction::from_tail(cidx, n - cst, &self.buf[end_pos..n]);
                            self.reset();
                            return act;
                        }
                        keep_shadow = true;
                    }
                }
            }
            self.had_shadow = keep_shadow || min_ext.is_some();
        }

        None
    }

    /// Pure zero-I/O physical `evdev` transition `(State, Event) -> Option<FireAction>` under Total Key-Quiescence.
    pub fn process_evdev_event(
        &mut self,
        val: i32,
        kp_opt: Option<KeyPress>,
        any_key_held: bool,
        any_chord_mod: bool,
        now_ms: u32,
    ) -> Option<FireAction> {
        if any_chord_mod {
            self.reset();
            return None;
        }
        if val == 0 {
            if let StreamPhase::Staged(fire) = self.phase
                && !any_key_held
            {
                if self.last_key_ms.is_some_and(|prev| now_ms.wrapping_sub(prev) > IDLE_RESET_MS) {
                    self.reset();
                    return None;
                }
                self.phase = StreamPhase::Tracking;
                return Some(fire);
            }
            return None;
        }

        // Any kernel key-repeat (`val == 2`) alters the client buffer out-of-band; reset cleanly to prevent desync.
        if val == 2 {
            self.reset();
            return None;
        }

        let kp = kp_opt?;
        if kp.ctrl() || kp.alt() || kp.logo() || kp.is_non_shift_mod_sym() {
            self.reset();
            return None;
        }

        if let StreamPhase::Staged(ref mut fire) = self.phase {
            let append_one = |f: &mut FireAction, ch: char| -> bool {
                let mut b = [0u8; 4];
                let enc = ch.encode_utf8(&mut b).as_bytes();
                let cur = f.tail_len as usize;
                if cur + enc.len() > TAIL_CAP {
                    return false;
                }
                f.tail[cur..cur + enc.len()].copy_from_slice(enc);
                f.tail_len = (cur + enc.len()) as u8;
                f.backspaces += 1;
                true
            };
            match kp.sym {
                XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                    if !append_one(fire, '\n') {
                        self.reset();
                    }
                }
                XKB_KEY_TAB => {
                    if !append_one(fire, '\t') {
                        self.reset();
                    }
                }
                XKB_KEY_BACKSPACE
                | XKB_KEY_DELETE
                | XKB_KEY_ESCAPE
                | XKB_KEY_LEFT
                | XKB_KEY_RIGHT
                | XKB_KEY_UP
                | XKB_KEY_DOWN
                | XKB_KEY_HOME
                | XKB_KEY_END
                | XKB_KEY_PAGE_UP
                | XKB_KEY_PAGE_DOWN => self.reset(),
                _ => {
                    let mut pushed = false;
                    for ch in kp.text().chars() {
                        if ch.is_control() || !append_one(fire, ch) {
                            self.reset();
                            return None;
                        }
                        pushed = true;
                    }
                    if !pushed && !kp.is_shift_sym() {
                        self.reset();
                    }
                }
            }
            return None;
        }

        match kp.sym {
            XKB_KEY_BACKSPACE => self.backspace(),
            XKB_KEY_LEFT
            | XKB_KEY_RIGHT
            | XKB_KEY_UP
            | XKB_KEY_DOWN
            | XKB_KEY_HOME
            | XKB_KEY_END
            | XKB_KEY_PAGE_UP
            | XKB_KEY_PAGE_DOWN
            | XKB_KEY_ESCAPE
            | XKB_KEY_DELETE => self.reset(),
            XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                if let Some(fire) = self.feed_char_at('\n', now_ms) {
                    self.phase = StreamPhase::Staged(fire);
                } else {
                    self.reset();
                }
            }
            XKB_KEY_TAB => {
                if let Some(fire) = self.feed_char_at('\t', now_ms) {
                    self.phase = StreamPhase::Staged(fire);
                } else {
                    self.reset();
                }
            }
            _ => {
                for ch in kp.text().chars() {
                    if !ch.is_control()
                        && let Some(fire) = self.feed_char_at(ch, now_ms)
                    {
                        self.phase = StreamPhase::Staged(fire);
                        break;
                    }
                }
            }
        }
        None
    }
}

// --- Direct Full-Length Zero-Truncation Catalog Ranker ---

#[derive(Clone, Copy, Debug)]
pub struct RankedHit {
    pub idx: usize,
    pub score: i32,
    pub trig_hi: u64,
    pub sum_hi: u64,
}

#[inline]
fn is_sep(c: char) -> bool {
    matches!(c, ' ' | '_' | '-' | ':' | ';' | '/' | '.' | ',')
}

pub fn substring_full(hay: &str, needle_lc: &[char]) -> Option<(i32, u64)> {
    let nlen = needle_lc.len();
    if nlen == 0 {
        return Some((0, 0));
    }
    let mut prev_sep = true;
    for (ci, (bi, ch)) in hay.char_indices().enumerate() {
        if fold_key_char(ch) == needle_lc[0] {
            let mut look = hay[bi + ch.len_utf8()..].chars();
            if needle_lc[1..].iter().all(|&nc| look.next().is_some_and(|hc| fold_key_char(hc) == nc)) {
                let mut mask = 0u64;
                for k in ci..(ci + nlen).min(64) {
                    mask |= 1u64 << k;
                }
                let mut sc = 120 - (ci.min(80) as i32);
                if ci == 0 {
                    sc += 45;
                } else if prev_sep {
                    sc += 25;
                }
                if hay[bi + ch.len_utf8()..].chars().count() + 1 == nlen && ci == 0 {
                    sc += 80;
                }
                return Some((sc, mask));
            }
        }
        prev_sep = is_sep(ch);
    }
    None
}

pub fn subseq_full(hay: &str, needle_lc: &[char]) -> Option<(i32, u64)> {
    if needle_lc.is_empty() {
        return Some((0, 0));
    }
    let mut ni = 0usize;
    let mut score = 0i32;
    let mut prev_m: Option<usize> = None;
    let mut prev_sep = true;
    let mut mask = 0u64;

    for (ci, (bi, ch)) in hay.char_indices().enumerate() {
        if ni < needle_lc.len() && fold_key_char(ch) == needle_lc[ni] {
            let mut chosen_ci = ci;
            if !prev_sep && prev_m.is_none_or(|p| ci > p + 1) {
                let mut l_sep = is_sep(ch);
                for (off, lch) in hay[bi + ch.len_utf8()..].chars().enumerate() {
                    if l_sep && fold_key_char(lch) == needle_lc[ni] {
                        chosen_ci = ci + 1 + off;
                        break;
                    }
                    l_sep = is_sep(lch);
                }
            }
            if chosen_ci == ci {
                let mut pt = 10i32;
                if ci == 0 {
                    pt += 24;
                } else if prev_sep {
                    pt += 18;
                }
                if prev_m.is_some_and(|p| p + 1 == ci) {
                    pt += 16;
                } else if let Some(p) = prev_m {
                    pt -= ((ci - p - 1).min(8)) as i32;
                }
                score += pt;
                if ci < 64 {
                    mask |= 1u64 << ci;
                }
                prev_m = Some(ci);
                ni += 1;
                if ni == needle_lc.len() {
                    return Some((score, mask));
                }
            }
        }
        prev_sep = is_sep(ch);
    }
    None
}

pub fn rank_entries(cat: &Catalog, query: &str, out: &mut Vec<RankedHit>) {
    out.clear();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        for idx in 0..cat.entries.len() {
            out.push(RankedHit { idx, score: 0, trig_hi: 0, sum_hi: 0 });
        }
        return;
    }

    let mut toks: Vec<(bool, Vec<char>)> = Vec::new();
    for raw in trimmed.split_whitespace() {
        let (is_tag, word) = match raw.strip_prefix('#') {
            Some(rest) if !rest.is_empty() => (true, rest),
            Some(_) => continue,
            None => (false, raw),
        };
        let lc: Vec<char> = word.chars().map(fold_key_char).collect();
        if !lc.is_empty() {
            toks.push((is_tag, lc));
        }
    }
    if toks.is_empty() {
        for idx in 0..cat.entries.len() {
            out.push(RankedHit { idx, score: 0, trig_hi: 0, sum_hi: 0 });
        }
        return;
    }

    'entries: for (idx, ent) in cat.entries.iter().enumerate() {
        let mut total = 0i32;
        let (mut trig_hi, mut sum_hi) = (0u64, 0u64);

        for (is_tag, lc) in &toks {
            if *is_tag {
                let mut best_tag = None;
                for t in &ent.tags {
                    if let Some((sc, _)) = substring_full(t, lc) {
                        best_tag = Some(best_tag.map_or(sc, |b: i32| b.max(sc)));
                    }
                }
                let Some(sc) = best_tag else { continue 'entries };
                total += sc * 3 + 120;
                continue;
            }

            let mut best = None::<(i32, u64, u64)>;
            if let Some((sc, m)) = substring_full(&ent.disp_trig, lc) {
                best = Some((sc * 4 + 220, m, 0));
            } else if let Some((sc, m)) = subseq_full(&ent.disp_trig, lc) {
                best = Some((sc * 3 + 60, m, 0));
            }
            for t in &ent.tags {
                if let Some((sc, _)) = substring_full(t, lc) {
                    let v = sc * 3 + 140;
                    if best.is_none_or(|b| v > b.0) {
                        best = Some((v, 0, 0));
                    }
                }
            }
            if let Some((sc, m)) = substring_full(&ent.summary, lc) {
                let v = sc * 2 + 80;
                if best.is_none_or(|b| v > b.0) {
                    best = Some((v, 0, m));
                }
            } else if let Some((sc, m)) = subseq_full(&ent.summary, lc) {
                let v = sc + 20;
                if best.is_none_or(|b| v > b.0) {
                    best = Some((v, 0, m));
                }
            }
            if !ent.body.is_empty()
                && let Some((sc, _)) = substring_full(&ent.body, lc)
            {
                let v = sc + 40;
                if best.is_none_or(|b| v > b.0) {
                    best = Some((v, 0, 0));
                }
            }
            let Some((sc, th, sh)) = best else { continue 'entries };
            total += sc;
            trig_hi |= th;
            sum_hi |= sh;
        }
        out.push(RankedHit { idx, score: total, trig_hi, sum_hi });
    }

    out.sort_unstable_by(|a, b| b.score.cmp(&a.score).then_with(|| a.idx.cmp(&b.idx)));
}
