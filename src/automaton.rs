use crate::catalog::{CaseStyle, Catalog};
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
    pub case_style: CaseStyle,
    tail: [u8; TAIL_CAP],
    tail_len: u8,
}

impl FireAction {
    pub fn from_tail(entry_idx: usize, backspaces: usize, case_style: CaseStyle, tail_chars: &[char]) -> Option<Self> {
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
        Some(Self {
            entry_idx,
            backspaces,
            case_style,
            tail,
            tail_len: len as u8,
        })
    }

    #[inline]
    pub fn tail_str(&self) -> &str {
        std::str::from_utf8(&self.tail[..self.tail_len as usize]).unwrap_or("")
    }
}

pub type CommitFire = FireAction;

#[derive(Clone, Copy)]
pub struct TriggerSpec<'a> {
    pub trig: &'a str,
    pub entry_idx: usize,
    pub left_word: bool,
    pub right_word: bool,
    pub propagate_case: bool,
}

#[derive(Clone, Copy)]
struct CompiledRule {
    char_off: u32,
    char_len: u16,
    entry_idx: u32,
    last_fc: char,
    left_word: bool,
    right_word: bool,
    propagate_case: bool,
}

#[derive(Clone, Copy)]
enum StreamPhase {
    Tracking,
    Staged(FireAction),
}

/// Exact match to Espanso's 22 default `word_separators` (`resolve.rs:227-254`).
#[inline]
pub fn is_word_sep(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | ';' | ':' | '.' | '?' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '<' | '>' | '\'' | '"'
        )
}

#[inline]
fn fold_key_char(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

#[inline]
fn bloom_bit(fc: char) -> u64 {
    1u64 << ((fc as u32).wrapping_mul(0x9E37_79B1) >> 26)
}

/// Flat-Arena Zero-Trie Rolling Suffix Matcher (`Impl == Spec`, `0` heap allocations per keystroke)
/// + Total Key-Quiescence Stager.
#[derive(Clone)]
pub struct RollingMatcher {
    rules: Vec<CompiledRule>,
    rule_chars: Vec<char>,
    max_scan_len: usize,
    any_char_bloom: u64,
    had_shadow: bool,

    buf: [char; RING_CAP],
    len: usize,
    before_first_is_sep: bool,
    overflowed: bool,
    last_key_ms: Option<u32>,
    phase: StreamPhase,
}

impl RollingMatcher {
    pub fn compile_catalog(cat: &Catalog) -> Self {
        let mut specs = Vec::with_capacity(cat.trigs.len());
        for (idx, e) in cat.entries.iter().enumerate() {
            for &sp in cat.entry_trigs(e) {
                specs.push(TriggerSpec {
                    trig: cat.str(sp),
                    entry_idx: idx,
                    left_word: e.left_word(),
                    right_word: e.right_word(),
                    propagate_case: e.propagate_case(),
                });
            }
        }
        Self::compile_specs(&specs)
    }

    #[cfg(test)]
    pub fn compile_slice(triggers: &[(&str, usize)]) -> Self {
        let specs: Vec<TriggerSpec<'_>> = triggers
            .iter()
            .map(|&(trig, entry_idx)| TriggerSpec {
                trig,
                entry_idx,
                left_word: false,
                right_word: false,
                propagate_case: false,
            })
            .collect();
        Self::compile_specs(&specs)
    }

    pub fn compile_specs(specs: &[TriggerSpec<'_>]) -> Self {
        let mut rules = Vec::with_capacity(specs.len());
        let mut rule_chars = Vec::new();
        let mut max_scan_len = 0usize;
        let mut any_char_bloom = 0u64;

        for sp in specs {
            if sp.trig.is_empty() {
                continue;
            }
            let off = rule_chars.len() as u32;
            let mut clen = 0usize;
            let mut last_fc = '\0';
            for ch in sp.trig.chars() {
                if clen >= RING_CAP - 2 {
                    break;
                }
                let fc = fold_key_char(ch);
                any_char_bloom |= bloom_bit(fc);
                last_fc = fc;
                rule_chars.push(ch);
                clen += 1;
            }
            if clen == 0 {
                continue;
            }
            max_scan_len = max_scan_len.max(clen + usize::from(sp.right_word));
            rules.push(CompiledRule {
                char_off: off,
                char_len: clen as u16,
                entry_idx: sp.entry_idx as u32,
                last_fc,
                left_word: sp.left_word,
                right_word: sp.right_word,
                propagate_case: sp.propagate_case,
            });
        }

        Self {
            rules,
            rule_chars,
            max_scan_len,
            any_char_bloom,
            had_shadow: false,
            buf: ['\0'; RING_CAP],
            len: 0,
            before_first_is_sep: true,
            overflowed: false,
            last_key_ms: None,
            phase: StreamPhase::Tracking,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.len = 0;
        self.before_first_is_sep = true;
        self.overflowed = false;
        self.had_shadow = false;
        self.last_key_ms = None;
        self.phase = StreamPhase::Tracking;
    }

    #[inline]
    pub fn backspace(&mut self) {
        if self.len > 0 {
            self.len -= 1;
            if self.len == 0 && self.overflowed {
                self.before_first_is_sep = false;
            }
            // Conservative: re-enable deferred check on next delimiter after an edit.
            self.had_shadow = true;
        } else {
            self.before_first_is_sep = !self.overflowed;
        }
    }

    #[inline]
    fn left_ok(&self, start: usize) -> bool {
        if start == 0 {
            self.before_first_is_sep
        } else {
            is_word_sep(self.buf[start - 1])
        }
    }

    #[inline]
    fn slice_eq_rule(&self, r: &CompiledRule, slice: &[char], plen: usize) -> bool {
        let r_slice = &self.rule_chars[r.char_off as usize..r.char_off as usize + plen];
        if slice == r_slice {
            true
        } else if r.propagate_case {
            slice.iter().zip(r_slice).all(|(&a, &b)| fold_key_char(a) == fold_key_char(b))
        } else {
            false
        }
    }

    #[inline]
    fn min_extensible_start_at(&self, end: usize) -> Option<usize> {
        let mut min_st: Option<usize> = None;
        for r in &self.rules {
            let rlen = r.char_len as usize;
            let max_p = if r.right_word { rlen } else { rlen.saturating_sub(1) };
            for plen in (1..=max_p.min(end)).rev() {
                let st = end - plen;
                if min_st.is_some_and(|m| st >= m) {
                    continue;
                }
                if (!r.left_word || self.left_ok(st)) && self.slice_eq_rule(r, &self.buf[st..end], plen) {
                    min_st = Some(st);
                    break;
                }
            }
        }
        min_st
    }

    #[inline]
    fn best_non_rw_at(&self, end: usize) -> Option<(usize, usize, CaseStyle)> {
        let last_fc = fold_key_char(self.buf[end - 1]);
        let mut best: Option<(usize, usize, CaseStyle)> = None;
        for r in &self.rules {
            if r.right_word || r.last_fc != last_fc {
                continue;
            }
            let rlen = r.char_len as usize;
            if end < rlen {
                continue;
            }
            let st = end - rlen;
            if best.is_some_and(|(bs, _, _)| st >= bs) {
                continue;
            }
            let slice = &self.buf[st..end];
            if (!r.left_word || self.left_ok(st)) && self.slice_eq_rule(r, slice, rlen) {
                let cs = if r.propagate_case { CaseStyle::detect(slice) } else { CaseStyle::AsIs };
                best = Some((st, r.entry_idx as usize, cs));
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
                self.before_first_is_sep = true;
                self.overflowed = false;
                self.had_shadow = false;
            }
            self.last_key_ms = Some(now);
        }

        if self.max_scan_len == 0 {
            return None;
        }

        if self.len == RING_CAP {
            let dropped = self.buf[0];
            self.buf.copy_within(1..RING_CAP, 0);
            self.len = RING_CAP - 1;
            self.before_first_is_sep = is_word_sep(dropped);
            self.overflowed = true;
        }
        self.buf[self.len] = ch;
        self.len += 1;

        let fc = fold_key_char(ch);
        let sep_now = is_word_sep(ch);
        if (self.any_char_bloom & bloom_bit(fc)) == 0 && !sep_now && !self.had_shadow {
            return None;
        }

        let n = self.len;
        let prev_fc = if n >= 2 { fold_key_char(self.buf[n - 2]) } else { '\0' };
        let mut best: Option<(usize, usize, CaseStyle, bool)> = None;

        for r in &self.rules {
            let rlen = r.char_len as usize;
            if r.right_word {
                if sep_now && n > rlen && r.last_fc == prev_fc {
                    let st = n - 1 - rlen;
                    if best.is_none_or(|(bs, _, _, _)| st < bs)
                        && (!r.left_word || self.left_ok(st))
                        && self.slice_eq_rule(r, &self.buf[st..n - 1], rlen)
                    {
                        let cs = if r.propagate_case {
                            CaseStyle::detect(&self.buf[st..n - 1])
                        } else {
                            CaseStyle::AsIs
                        };
                        best = Some((st, r.entry_idx as usize, cs, true));
                    }
                }
            } else if n >= rlen && r.last_fc == fc {
                let st = n - rlen;
                if best.is_none_or(|(bs, _, _, brw)| st < bs || (st == bs && brw))
                    && (!r.left_word || self.left_ok(st))
                    && self.slice_eq_rule(r, &self.buf[st..n], rlen)
                {
                    let cs = if r.propagate_case {
                        CaseStyle::detect(&self.buf[st..n])
                    } else {
                        CaseStyle::AsIs
                    };
                    best = Some((st, r.entry_idx as usize, cs, false));
                }
            }
        }

        let min_ext = if best.is_some() || self.had_shadow || sep_now {
            self.min_extensible_start_at(n)
        } else {
            None
        };

        if let Some((b_start, b_entry, b_case, b_rw)) = best {
            if !min_ext.is_some_and(|ms| ms <= b_start) {
                let tail_slice: &[char] = if b_rw { &self.buf[n - 1..n] } else { &[] };
                let act = FireAction::from_tail(b_entry, n - b_start, b_case, tail_slice);
                self.reset();
                return act;
            }
            self.had_shadow = true;
        }

        if self.had_shadow || sep_now {
            let floor = n.saturating_sub(self.max_scan_len + 1).max(1);
            let mut keep_shadow = best.is_some();
            for end_pos in (floor..n).rev() {
                if !is_word_sep(self.buf[end_pos]) {
                    continue;
                }
                if let Some((cst, cidx, ccs)) = self.best_non_rw_at(end_pos) {
                    let shadowed_all = (end_pos..n)
                        .all(|k| self.min_extensible_start_at(k).is_some_and(|ms| ms <= cst));
                    if shadowed_all {
                        if !min_ext.is_some_and(|ms| ms <= cst) {
                            let act = FireAction::from_tail(cidx, n - cst, ccs, &self.buf[end_pos..n]);
                            self.reset();
                            return act;
                        }
                        keep_shadow = true;
                    }
                    break;
                }
            }
            self.had_shadow = keep_shadow || min_ext.is_some();
        }

        None
    }

    /// Pure zero-I/O physical `evdev` transition `(State, Event) -> Option<CommitFire>` under Total Key-Quiescence.
    pub fn process_evdev_event(
        &mut self,
        val: i32,
        kp_opt: Option<KeyPress>,
        any_key_held: bool,
        any_chord_mod: bool,
        now_ms: u32,
    ) -> Option<CommitFire> {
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

        if val == 2 {
            if matches!(self.phase, StreamPhase::Staged(_)) || kp_opt.is_some_and(|kp| kp.sym == XKB_KEY_BACKSPACE) {
                self.reset();
            }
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

// --- 64-Bit Character/Bigram Pre-Filter + Full-Length Zero-Truncation Slice Ranker (`0` Heap Allocations) ---

#[derive(Clone, Copy, Debug)]
pub struct RankedHit {
    pub idx: usize,
    pub score: i32,
    pub trig_hi: u64,
    pub sum_hi: u64,
}

#[inline]
fn char_bit(b: u8) -> u64 {
    let lc = b.to_ascii_lowercase();
    match lc {
        b'a'..=b'z' => 1u64 << (lc - b'a'),
        b'0'..=b'9' => 1u64 << (26 + (lc - b'0')),
        b':' | b';' | b'/' | b'-' | b'_' => 1u64 << 36,
        _ => 1u64 << 37,
    }
}

#[inline]
fn bigram_bit(a: u8, b: u8) -> u64 {
    let h = ((a.to_ascii_lowercase() as u32).wrapping_mul(31) ^ (b.to_ascii_lowercase() as u32)) % 26;
    1u64 << (38 + h)
}

#[inline]
fn char_only_mask(sig: u64) -> u64 {
    sig & ((1u64 << 38) - 1)
}

pub fn signature_u64(parts: &[&str]) -> u64 {
    let mut m = 0u64;
    for s in parts {
        let mut prev: Option<u8> = None;
        for &b in s.as_bytes() {
            if b.is_ascii_whitespace() {
                prev = None;
                continue;
            }
            m |= char_bit(b);
            if let Some(p) = prev {
                m |= bigram_bit(p, b);
            }
            prev = Some(b);
        }
    }
    m
}

pub fn substring_full(hay: &str, needle_lc: &[char]) -> Option<(i32, u64)> {
    let nl = needle_lc.len();
    if nl == 0 {
        return None;
    }
    let mut best: Option<(usize, bool)> = None;
    let mut prev_alnum = false;
    let mut ci = 0usize;
    let mut it = hay.chars();

    while let Some(ch) = it.next() {
        let is_wb = ci == 0 || !prev_alnum;
        prev_alnum = ch.is_alphanumeric();
        if fold_key_char(ch) == needle_lc[0] {
            let mut look = it.clone();
            if needle_lc[1..].iter().all(|&nc| look.next().is_some_and(|hc| fold_key_char(hc) == nc)) {
                if ci == 0 {
                    best = Some((0, true));
                    break;
                }
                if best.is_none() || (is_wb && !best.unwrap().1) {
                    best = Some((ci, is_wb));
                    if is_wb {
                        break;
                    }
                }
            }
        }
        ci += 1;
    }

    let (start, is_wb) = best?;
    let bonus = if start == 0 { 400 } else if is_wb { 260 } else { 140 };
    let mut hi = 0u64;
    for pos in start..(start + nl).min(64) {
        hi |= 1u64 << pos;
    }
    Some((bonus - (start.min(80) as i32), hi))
}

pub fn subseq_full(hay: &str, needle_lc: &[char]) -> Option<(i32, u64)> {
    if needle_lc.is_empty() {
        return None;
    }
    let mut ni = 0usize;
    let mut hi = 0u64;
    let mut score = 80i32;
    let mut prev_match: Option<usize> = None;
    let mut prev_alnum = false;

    for (ci, ch) in hay.chars().enumerate() {
        let is_wb = ci == 0 || !prev_alnum;
        prev_alnum = ch.is_alphanumeric();
        if ni < needle_lc.len() && fold_key_char(ch) == needle_lc[ni] {
            if !is_wb {
                let mut alt_prev = prev_alnum;
                let mut defer = false;
                for (off, lch) in hay.chars().skip(ci + 1).take(14).enumerate() {
                    let l_wb = !alt_prev;
                    alt_prev = lch.is_alphanumeric();
                    if l_wb && fold_key_char(lch) == needle_lc[ni] {
                        if hay.chars().skip(ci + 2 + off).count() + 1 >= needle_lc.len() - ni {
                            defer = true;
                        }
                        break;
                    }
                }
                if defer {
                    continue;
                }
            }
            if ci < 64 {
                hi |= 1u64 << ci;
            }
            if is_wb {
                score += 35;
            }
            if let Some(pm) = prev_match {
                score += if ci == pm + 1 { 25 } else { -(((ci - pm - 1) as i32).min(24) * 3) };
            } else {
                score -= (ci as i32).min(20);
            }
            prev_match = Some(ci);
            ni += 1;
            if ni == needle_lc.len() {
                return Some((score, hi));
            }
        }
    }
    None
}

#[inline]
fn contains_ascii_ci(hay: &[u8], needle_lc: &[u8]) -> bool {
    if needle_lc.is_empty() || needle_lc.len() > hay.len() {
        return false;
    }
    let (n0, nl) = (needle_lc[0], needle_lc.len());
    (0..=(hay.len() - nl)).any(|i| hay[i].to_ascii_lowercase() == n0 && hay[i..i + nl].eq_ignore_ascii_case(needle_lc))
}

pub fn rank_entries(cat: &Catalog, query: &str, out: &mut Vec<RankedHit>) {
    out.clear();

    #[derive(Clone, Copy)]
    struct Tok {
        lc_bytes: [u8; 48],
        blen: usize,
        cps: [char; 48],
        clen: usize,
        full_sig: u64,
        is_tag: bool,
    }
    let mut toks = [Tok { lc_bytes: [0; 48], blen: 0, cps: ['\0'; 48], clen: 0, full_sig: 0, is_tag: false }; 8];
    let mut n_toks = 0usize;
    let mut req_char_mask = 0u64;

    for raw_t in query.split_whitespace().take(8) {
        let (is_tag, t) = if let Some(rest) = raw_t.strip_prefix('#') {
            (true, rest)
        } else {
            (false, raw_t)
        };
        let full = if t.is_empty() { 0 } else { signature_u64(&[t]) };
        req_char_mask |= char_only_mask(full);
        let mut lcb = [0u8; 48];
        let blen = t.len().min(48);
        for (i, &b) in t.as_bytes()[..blen].iter().enumerate() {
            lcb[i] = b.to_ascii_lowercase();
        }
        let mut cps = ['\0'; 48];
        let mut clen = 0usize;
        for ch in t.chars().take(48) {
            cps[clen] = fold_key_char(ch);
            clen += 1;
        }
        toks[n_toks] = Tok { lc_bytes: lcb, blen, cps, clen, full_sig: full, is_tag };
        n_toks += 1;
    }

    if n_toks == 0 {
        out.extend((0..cat.entries.len()).map(|idx| RankedHit { idx, score: 0, trig_hi: 0, sum_hi: 0 }));
        return;
    }

    'entry: for (idx, e) in cat.entries.iter().enumerate() {
        if (e.sig & req_char_mask) != req_char_mask {
            continue;
        }
        let (mut total_score, mut trig_hi, mut sum_hi) = (0i32, 0u64, 0u64);
        let (disp_trig, summary) = (cat.str(e.disp_trig), cat.str(e.summary));

        for tok in &toks[..n_toks] {
            let (nbytes, ncps) = (&tok.lc_bytes[..tok.blen], &tok.cps[..tok.clen]);
            if tok.is_tag {
                if e.tag_count == 0 {
                    continue 'entry;
                }
                if tok.clen == 0 {
                    total_score += 50;
                    continue;
                }
                let best_tag = cat.entry_tags(e).iter().filter_map(|&sp| {
                    let tag = cat.str(sp);
                    if tag.len() == tok.blen && tag.as_bytes().eq_ignore_ascii_case(nbytes) {
                        Some(500)
                    } else if let Some((sc, _)) = substring_full(tag, ncps) {
                        Some(sc + 150)
                    } else {
                        None
                    }
                }).max();
                if let Some(sc) = best_tag {
                    total_score += sc;
                    continue;
                }
                continue 'entry;
            }
            if let Some((sc, m)) = substring_full(disp_trig, ncps) {
                total_score += sc + 600;
                trig_hi |= m;
                continue;
            }
            if e.trig_count > 1
                && let Some(sc) = cat.entry_trigs(e).iter().filter_map(|&sp| substring_full(cat.str(sp), ncps).map(|(s, _)| s)).max()
            {
                total_score += sc + 560;
                continue;
            }
            if e.tag_count > 0
                && let Some(sc) = cat.entry_tags(e).iter().filter_map(|&sp| substring_full(cat.str(sp), ncps).map(|(s, _)| s)).max()
            {
                total_score += sc + 260;
                continue;
            }
            if (e.sig & tok.full_sig) == tok.full_sig {
                if let Some((sc, m)) = substring_full(summary, ncps) {
                    total_score += sc + 200;
                    sum_hi |= m;
                    continue;
                }
                if !e.is_secret() && contains_ascii_ci(cat.bytes(e.body), nbytes) {
                    total_score += 120;
                    continue;
                }
            }
            if tok.clen >= 2 {
                if let Some((sc, m)) = subseq_full(disp_trig, ncps)
                    && sc >= 40
                {
                    total_score += sc + 150;
                    trig_hi |= m;
                    continue;
                }
                if let Some((sc, m)) = subseq_full(summary, ncps)
                    && sc >= 50
                {
                    total_score += sc;
                    sum_hi |= m;
                    continue;
                }
            }
            continue 'entry;
        }
        out.push(RankedHit { idx, score: total_score, trig_hi, sum_hi });
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.idx.cmp(&b.idx)));
}
