use std::ops::Range;

use crate::wayland::{
    KeyPress, XKB_KEY_BACKSPACE, XKB_KEY_DELETE, XKB_KEY_DOWN, XKB_KEY_END, XKB_KEY_HOME, XKB_KEY_KP_ENTER,
    XKB_KEY_LEFT, XKB_KEY_PAGE_DOWN, XKB_KEY_PAGE_UP, XKB_KEY_RETURN, XKB_KEY_RIGHT, XKB_KEY_UP,
};

pub trait Clipboard {
    fn read(&mut self) -> Option<Vec<u8>>;
    fn write(&mut self, bytes: Vec<u8>);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EditEffect {
    Unchanged,
    CursorMoved,
    TextChanged,
}

/// Lossless $O(N)$ soft-wrap of `text` into visual lines whose incremental width fits within `max_w` (at least 1 char/line).
pub fn wrap_lines(text: &str, max_w: f32, mut step_w: impl FnMut(char) -> f32) -> Vec<Range<usize>> {
    let max_w = max_w.max(1.0);
    let mut lines = Vec::new();
    let mut para_start = 0usize;
    let bytes = text.as_bytes();

    loop {
        let para_end = bytes[para_start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(text.len(), |rel| para_start + rel);

        let mut line_start = para_start;
        if line_start == para_end {
            lines.push(line_start..para_end);
        } else {
            while line_start < para_end {
                let mut fit_end = line_start;
                let mut last_break: Option<usize> = None;
                let mut overflowed = false;
                let mut w = 0.0f32;

                for (rel, ch) in text[line_start..para_end].char_indices() {
                    let next_pos = line_start + rel + ch.len_utf8();
                    w += step_w(ch);
                    if w > max_w && fit_end > line_start {
                        overflowed = true;
                        break;
                    }
                    fit_end = next_pos;
                    if ch.is_whitespace() {
                        last_break = Some(next_pos);
                    }
                    if w > max_w {
                        overflowed = next_pos < para_end;
                        break;
                    }
                }

                if !overflowed || fit_end == para_end {
                    lines.push(line_start..para_end);
                    break;
                }
                let cut = match last_break {
                    Some(brk) if brk > line_start && brk <= fit_end => brk,
                    _ => fit_end,
                };
                lines.push(line_start..cut);
                line_start = cut;
            }
        }

        if para_end == text.len() {
            break;
        }
        para_start = para_end + 1;
    }

    lines
}

/// Exact canonical `(vis_row, vis_col)` for any UTF-8 byte offset `cursor` in `0..=text.len()`.
pub fn cursor_to_rc(text: &str, lines: &[Range<usize>], cursor: usize) -> (usize, usize) {
    let cur = cursor.min(text.len());
    for (r, lr) in lines.iter().enumerate() {
        if cur < lr.end {
            let col = if cur <= lr.start { 0 } else { text[lr.start..cur].chars().count() };
            return (r, col);
        }
        if cur == lr.end {
            if let Some(next) = lines.get(r + 1)
                && next.start == cur
            {
                return (r + 1, 0);
            }
            return (r, text[lr.start..cur].chars().count());
        }
    }
    let last = lines.len().saturating_sub(1);
    let lr = &lines[last];
    (last, text[lr.start..lr.end].chars().count())
}

/// Exact inverse of `cursor_to_rc`: maps `(vis_row, vis_col)` to a valid UTF-8 byte offset (used by verification tests).
#[cfg(test)]
pub fn rc_to_cursor(text: &str, lines: &[Range<usize>], row: usize, col: usize) -> usize {
    if lines.is_empty() {
        return 0;
    }
    let r = row.min(lines.len() - 1);
    let lr = &lines[r];
    let slice = &text[lr.start..lr.end];
    let mut byte_off = lr.start;
    for (ci, ch) in slice.chars().enumerate() {
        if ci == col {
            return byte_off;
        }
        byte_off += ch.len_utf8();
    }
    if let Some(next) = lines.get(r + 1)
        && next.start == lr.end
        && col > 0
        && lr.end > lr.start
        && let Some((last_rel, _)) = slice.char_indices().next_back()
    {
        return lr.start + last_rel;
    }
    lr.end
}

/// Maps `(vis_row, target_x_px)` in proportional text to the closest valid UTF-8 byte offset on `row` in $O(L)$.
pub fn rx_to_cursor(
    text: &str,
    lines: &[Range<usize>],
    row: usize,
    target_x: f32,
    mut step_w: impl FnMut(char) -> f32,
) -> usize {
    if lines.is_empty() {
        return 0;
    }
    let r = row.min(lines.len() - 1);
    let lr = &lines[r];
    let slice = &text[lr.start..lr.end];
    let is_soft_wrap = lines.get(r + 1).is_some_and(|next| next.start == lr.end);
    if target_x.is_infinite() && target_x.is_sign_positive() {
        return if is_soft_wrap && lr.end > lr.start {
            slice.char_indices().next_back().map_or(lr.start, |(rel, _)| lr.start + rel)
        } else {
            lr.end
        };
    }

    let mut best_off = lr.start;
    let mut best_dist = target_x.abs();
    let mut x = 0.0f32;

    for (rel, ch) in slice.char_indices() {
        let off = lr.start + rel;
        let next_off = off + ch.len_utf8();
        let d = (x - target_x).abs();
        if d < best_dist {
            best_dist = d;
            best_off = off;
        }
        x += step_w(ch);
        if !is_soft_wrap || next_off < lr.end {
            let nd = (x - target_x).abs();
            if nd < best_dist {
                best_dist = nd;
                best_off = next_off;
            }
        }
    }
    best_off
}

fn measure_str(s: &str, step_w: &mut impl FnMut(char) -> f32) -> f32 {
    s.chars().map(step_w).sum()
}

#[derive(Default, Clone)]
pub struct TextArea {
    pub text: String,
    pub cursor: usize,
    pub sel_anchor: Option<usize>,
    pub scroll_row: usize,
    pub preferred_x: Option<f32>,
}

impl TextArea {
    pub fn set_text(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(s);
        self.cursor = self.text.len();
        self.sel_anchor = None;
        self.scroll_row = 0;
        self.preferred_x = None;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.sel_anchor = None;
        self.scroll_row = 0;
        self.preferred_x = None;
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        let anc = self.sel_anchor?;
        if anc == self.cursor {
            return None;
        }
        Some(if anc < self.cursor { (anc, self.cursor) } else { (self.cursor, anc) })
    }

    fn delete_selection(&mut self) -> bool {
        if let Some((a, b)) = self.selection() {
            self.text.replace_range(a..b, "");
            self.cursor = a;
            self.sel_anchor = None;
            self.preferred_x = None;
            return true;
        }
        self.sel_anchor = None;
        false
    }

    fn update_anchor(&mut self, shift: bool) {
        if shift {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cursor);
            }
        } else {
            self.sel_anchor = None;
        }
    }

    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let clean = if s.contains('\r') || s.contains('\t') {
            std::borrow::Cow::Owned(s.replace('\r', "").replace('\t', "    "))
        } else {
            std::borrow::Cow::Borrowed(s)
        };
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.preferred_x = None;
    }

    fn clamp_scroll(&mut self, row: usize, total_rows: usize, vis_rows: usize) {
        let vis_rows = vis_rows.max(1);
        if row < self.scroll_row {
            self.scroll_row = row;
        } else if row >= self.scroll_row + vis_rows {
            self.scroll_row = row + 1 - vis_rows;
        }
        let max_scroll = total_rows.saturating_sub(vis_rows);
        if self.scroll_row > max_scroll {
            self.scroll_row = max_scroll;
        }
    }

    pub fn ensure_cursor_visible(
        &mut self,
        max_w: f32,
        vis_rows: usize,
        step_w: impl FnMut(char) -> f32,
    ) {
        let lines = wrap_lines(&self.text, max_w, step_w);
        let (row, _) = cursor_to_rc(&self.text, &lines, self.cursor);
        self.clamp_scroll(row, lines.len(), vis_rows);
    }

    pub fn handle_key_single(&mut self, kp: &KeyPress, clip: &mut impl Clipboard, collapse_paste: bool) -> EditEffect {
        let sym = kp.sym;
        if matches!(sym, XKB_KEY_UP | XKB_KEY_DOWN | XKB_KEY_PAGE_UP | XKB_KEY_PAGE_DOWN | XKB_KEY_RETURN | XKB_KEY_KP_ENTER) {
            return EditEffect::Unchanged;
        }
        if kp.ctrl() && (sym == b'v' as u32 || sym == b'V' as u32) {
            if let Some(raw) = clip.read() {
                let s = String::from_utf8_lossy(&raw);
                if collapse_paste {
                    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
                    self.insert_str(&flat);
                } else {
                    self.insert_str(&s);
                }
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        self.handle_key(kp, f32::INFINITY, 1, clip, |_| 1.0)
    }

    pub fn handle_key(
        &mut self,
        kp: &KeyPress,
        max_w: f32,
        vis_rows: usize,
        clip: &mut impl Clipboard,
        mut step_w: impl FnMut(char) -> f32,
    ) -> EditEffect {
        let sym = kp.sym;
        let shift = kp.shift();

        if kp.ctrl() && (sym == b'a' as u32 || sym == b'A' as u32) {
            self.sel_anchor = Some(0);
            self.cursor = self.text.len();
            self.preferred_x = None;
            self.ensure_cursor_visible(max_w, vis_rows, step_w);
            return EditEffect::CursorMoved;
        }
        if kp.ctrl() && (sym == b'c' as u32 || sym == b'C' as u32) {
            let slice = if let Some((a, b)) = self.selection() {
                &self.text[a..b]
            } else {
                &self.text[..]
            };
            if !slice.is_empty() {
                clip.write(slice.as_bytes().to_vec());
            }
            return EditEffect::Unchanged;
        }
        if kp.ctrl() && (sym == b'x' as u32 || sym == b'X' as u32) {
            if let Some((a, b)) = self.selection() {
                clip.write(self.text.as_bytes()[a..b].to_vec());
                self.delete_selection();
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        if kp.ctrl() && (sym == b'v' as u32 || sym == b'V' as u32) {
            if let Some(raw) = clip.read() {
                let s = String::from_utf8_lossy(&raw);
                self.insert_str(&s);
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        if kp.ctrl() && sym == b'w' as u32 {
            if self.delete_selection() {
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            if self.cursor == 0 {
                return EditEffect::Unchanged;
            }
            let trimmed = self.text[..self.cursor].trim_end();
            let cut = trimmed
                .rfind(|c: char| c.is_whitespace() || c == ':' || c == '/')
                .map_or(0, |i| if trimmed.as_bytes()[i].is_ascii_whitespace() { i + 1 } else { i });
            self.text.replace_range(cut..self.cursor, "");
            self.cursor = cut;
            self.preferred_x = None;
            self.ensure_cursor_visible(max_w, vis_rows, step_w);
            return EditEffect::TextChanged;
        }
        if kp.ctrl() && sym == b'u' as u32 {
            if self.delete_selection() {
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            let line_start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
            if line_start < self.cursor {
                self.text.replace_range(line_start..self.cursor, "");
                self.cursor = line_start;
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }

        if sym == XKB_KEY_LEFT {
            if !shift && let Some((a, _)) = self.selection() {
                self.cursor = a;
                self.sel_anchor = None;
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::CursorMoved;
            }
            self.update_anchor(shift);
            if self.cursor > 0
                && let Some((prev_i, _)) = self.text[..self.cursor].char_indices().next_back()
            {
                self.cursor = prev_i;
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::CursorMoved;
            }
            return EditEffect::Unchanged;
        }
        if sym == XKB_KEY_RIGHT {
            if !shift && let Some((_, b)) = self.selection() {
                self.cursor = b;
                self.sel_anchor = None;
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::CursorMoved;
            }
            self.update_anchor(shift);
            if self.cursor < self.text.len()
                && let Some(ch) = self.text[self.cursor..].chars().next()
            {
                self.cursor += ch.len_utf8();
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::CursorMoved;
            }
            return EditEffect::Unchanged;
        }
        if sym == XKB_KEY_UP || sym == XKB_KEY_DOWN || sym == XKB_KEY_PAGE_UP || sym == XKB_KEY_PAGE_DOWN {
            self.update_anchor(shift);
            let lines = wrap_lines(&self.text, max_w, &mut step_w);
            let (cur_r, _) = cursor_to_rc(&self.text, &lines, self.cursor);
            let cur_x = measure_str(&self.text[lines[cur_r].start..self.cursor], &mut step_w);
            let target_x = *self.preferred_x.get_or_insert(cur_x);
            let step = if sym == XKB_KEY_PAGE_UP || sym == XKB_KEY_PAGE_DOWN {
                vis_rows.max(1)
            } else {
                1
            };
            let next_r = if sym == XKB_KEY_UP || sym == XKB_KEY_PAGE_UP {
                cur_r.saturating_sub(step)
            } else {
                (cur_r + step).min(lines.len().saturating_sub(1))
            };
            let next_cur = rx_to_cursor(&self.text, &lines, next_r, target_x, &mut step_w);
            if next_cur != self.cursor || next_r != cur_r {
                self.cursor = next_cur;
                self.clamp_scroll(next_r, lines.len(), vis_rows);
                return EditEffect::CursorMoved;
            }
            return EditEffect::Unchanged;
        }
        if sym == XKB_KEY_HOME {
            self.update_anchor(shift);
            let lines = wrap_lines(&self.text, max_w, &mut step_w);
            let (r, _) = cursor_to_rc(&self.text, &lines, self.cursor);
            self.cursor = lines[r].start;
            self.preferred_x = None;
            self.clamp_scroll(r, lines.len(), vis_rows);
            return EditEffect::CursorMoved;
        }
        if sym == XKB_KEY_END || (kp.ctrl() && sym == b'e' as u32) {
            self.update_anchor(shift);
            let lines = wrap_lines(&self.text, max_w, &mut step_w);
            let (r, _) = cursor_to_rc(&self.text, &lines, self.cursor);
            self.cursor = rx_to_cursor(&self.text, &lines, r, f32::INFINITY, &mut step_w);
            self.preferred_x = None;
            self.clamp_scroll(r, lines.len(), vis_rows);
            return EditEffect::CursorMoved;
        }
        if sym == XKB_KEY_BACKSPACE {
            if self.delete_selection() {
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            if self.cursor > 0
                && let Some((prev_i, _)) = self.text[..self.cursor].char_indices().next_back()
            {
                self.text.replace_range(prev_i..self.cursor, "");
                self.cursor = prev_i;
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        if sym == XKB_KEY_DELETE {
            if self.delete_selection() {
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            if self.cursor < self.text.len()
                && let Some(ch) = self.text[self.cursor..].chars().next()
            {
                self.text.replace_range(self.cursor..self.cursor + ch.len_utf8(), "");
                self.preferred_x = None;
                self.ensure_cursor_visible(max_w, vis_rows, step_w);
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        if !kp.ctrl() && !kp.alt() && !kp.logo() && (sym == XKB_KEY_RETURN || sym == XKB_KEY_KP_ENTER) {
            self.insert_str("\n");
            self.ensure_cursor_visible(max_w, vis_rows, step_w);
            return EditEffect::TextChanged;
        }
        let txt = kp.text();
        if !kp.ctrl() && !kp.alt() && !kp.logo() && !txt.is_empty() && txt.chars().all(|c| !c.is_control()) {
            self.insert_str(txt);
            self.ensure_cursor_visible(max_w, vis_rows, step_w);
            return EditEffect::TextChanged;
        }
        EditEffect::Unchanged
    }

    /// Maps box-relative `(rel_x, rel_y)` directly via `wrap_lines` + `rx_to_cursor` (single/double/triple click & drag).
    #[allow(clippy::too_many_arguments)]
    pub fn hit_xy(
        &mut self,
        rel_x: f32,
        rel_y: f32,
        max_w: f32,
        line_h: f32,
        vis_rows: usize,
        extend: bool,
        clicks: u8,
        mut step_w: impl FnMut(char) -> f32,
    ) -> bool {
        let prev = (self.cursor, self.sel_anchor, self.scroll_row);
        let lines = wrap_lines(&self.text, max_w, &mut step_w);
        let vis_r = (rel_y / line_h.max(1.0)).floor().clamp(-1.0, vis_rows as f32) as isize;
        let row = (self.scroll_row as isize + vis_r).clamp(0, lines.len().saturating_sub(1) as isize) as usize;
        let off = rx_to_cursor(&self.text, &lines, row, rel_x.max(0.0), &mut step_w);
        if clicks == 2 {
            let is_w = |c: char| c.is_alphanumeric() || c == '_';
            let a = self.text[..off].char_indices().rev().take_while(|&(_, c)| is_w(c)).last().map_or(off, |(i, _)| i);
            let b = self.text[off..].char_indices().take_while(|&(_, c)| is_w(c)).last().map_or(off, |(i, c)| off + i + c.len_utf8());
            self.sel_anchor = (a != b).then_some(a);
            self.cursor = b;
        } else if clicks >= 3 {
            let a = self.text[..off].rfind('\n').map_or(0, |i| i + 1);
            let b = self.text[off..].find('\n').map_or(self.text.len(), |i| off + i);
            self.sel_anchor = (a != b).then_some(a);
            self.cursor = b;
        } else {
            self.update_anchor(extend);
            self.cursor = off;
        }
        self.preferred_x = None;
        self.clamp_scroll(row, lines.len(), vis_rows);
        prev != (self.cursor, self.sel_anchor, self.scroll_row)
    }

    pub fn scroll_by(&mut self, delta: i32, max_w: f32, vis_rows: usize, step_w: impl FnMut(char) -> f32) -> bool {
        let lines = wrap_lines(&self.text, max_w, step_w);
        let max_scroll = lines.len().saturating_sub(vis_rows.max(1));
        let next = (self.scroll_row as isize + delta as isize).clamp(0, max_scroll as isize) as usize;
        let changed = next != self.scroll_row;
        self.scroll_row = next;
        changed
    }
}
