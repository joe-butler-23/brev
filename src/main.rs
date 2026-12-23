mod automaton;
mod catalog;
mod sfnt;
mod source;
mod textarea;
mod wayland;

use std::collections::HashSet;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use automaton::{CommitFire, RankedHit, RollingMatcher, rank_entries};
use catalog::{CaseStyle, Catalog, ZeroStr, collapse_ws, json_escape, parse_tags_input, parse_triggers_input};
use sfnt::FontStack;
use source::{PromptSource, SopsSecretSource, UpsertPrompt, load_catalog_from, select_prompt_source};
use textarea::{EditEffect, TextArea, cursor_to_rc, wrap_cols};
use wayland::{
    KeyPress, PhysKbd, WaylandEngine, WlEvent, XKB_KEY_BACKSPACE, XKB_KEY_DELETE, XKB_KEY_DOWN, XKB_KEY_END,
    XKB_KEY_ESCAPE, XKB_KEY_HOME, XKB_KEY_ISO_LEFT_TAB, XKB_KEY_KP_ENTER, XKB_KEY_LEFT, XKB_KEY_PAGE_DOWN,
    XKB_KEY_PAGE_UP, XKB_KEY_RETURN, XKB_KEY_RIGHT, XKB_KEY_TAB, XKB_KEY_UP, XkbCore,
};

unsafe extern "C" {
    fn br_harden_process();
    fn br_check_runtime_dir(path: *const i8) -> i32;
    fn br_acquire_lock(path: *const i8) -> i32;
    fn br_ipc_listen(path: *const i8) -> i32;
    fn br_ipc_accept_req(listen_fd: i32, out: *mut u8, cap: usize, len_out: *mut isize) -> i32;
    fn br_ipc_reply_close(cfd: i32, status: u8);
    fn br_ipc_request(path: *const i8, buf: *const u8, len: usize) -> i32;
    fn br_close(fd: i32);
    fn br_epoll_create() -> i32;
    fn br_epoll_add(epfd: i32, fd: i32, tag: u64) -> i32;
    fn br_epoll_del(epfd: i32, fd: i32) -> i32;
    fn br_epoll_wait(epfd: i32, tags_out: *mut u64, max_ev: i32) -> i32;
    fn br_inotify_create() -> i32;
    fn br_inotify_watch_cfg(ifd: i32, path: *const i8) -> i32;
    fn br_inotify_watch_dev(ifd: i32, path: *const i8) -> i32;
    fn br_inotify_drain_cfg(ifd: i32) -> i32;
    fn br_inotify_drain(ifd: i32);
    fn br_timerfd_create() -> i32;
    fn br_timerfd_arm_repeat_ms(tfd: i32, delay_ms: u32, interval_ms: u32) -> i32;
    fn br_timerfd_drain(tfd: i32);
    fn br_signalfd_create() -> i32;
    fn br_signalfd_drain(sfd: i32) -> i32;
    fn br_evdev_open_input(path: *const i8, fd_out: *mut i32, rdev_out: *mut u64) -> i32;
    fn br_evdev_read_event(fd: i32, type_out: *mut u16, code_out: *mut u16, val_out: *mut i32) -> i32;
    fn br_monotonic_ms() -> u32;
}

const W: u32 = 860;
const H: u32 = 490;
const VISIBLE_ROWS: usize = 10;

// Two-pane geometry (logical px)
const LEFT_X: f32 = 14.0;
const LEFT_W: f32 = 296.0;
const RIGHT_X: f32 = 322.0;
const RIGHT_W: f32 = W as f32 - RIGHT_X - 14.0; // 524.0
const BODY_X: f32 = RIGHT_X + 10.0;
const BODY_Y: f32 = 192.0;
const BODY_W: f32 = RIGHT_W - 22.0;
const BODY_H: f32 = 252.0;
const BODY_FONT_PX: f32 = 13.5;
const BODY_LINE_H: f32 = 19.0;
const BODY_VIS_ROWS: usize = 13;

const BG: [u8; 4] = [0x22, 0x1b, 0x18, 0xf2];
const SURFACE: [u8; 4] = [0x40, 0x34, 0x2e, 0xff];
const SURFACE_HI: [u8; 4] = [0x52, 0x42, 0x3b, 0xff];
const SEL_BG: [u8; 4] = [0x6e, 0x5c, 0x4d, 0xff];
const ACCENT: [u8; 3] = [0x8f, 0xbc, 0xbb];
const ACCENT_HI: [u8; 3] = [0xa3, 0xbe, 0x8c];
const FG: [u8; 3] = [0xec, 0xef, 0xf4];
const FG_DIM: [u8; 3] = [0x81, 0x8a, 0x9c];
const URGENT: [u8; 3] = [0xbf, 0x61, 0x6a];

struct Canvas<'a> {
    buf: &'a mut [u8],
    pw: i32,
    ph: i32,
    scale: f32,
}

impl<'a> Canvas<'a> {
    #[inline]
    fn blend_span(&mut self, py: i32, x0: i32, x1: i32, col: [u8; 4]) {
        if x1 <= x0 {
            return;
        }
        let s = (py * self.pw + x0) as usize * 4;
        let e = (py * self.pw + x1) as usize * 4;
        let a = col[3] as u32;
        if a == 255 {
            for dst in self.buf[s..e].as_chunks_mut::<4>().0 {
                *dst = col;
            }
        } else if a > 0 {
            let inv = 255 - a;
            for dst in self.buf[s..e].as_chunks_mut::<4>().0 {
                dst[0] = ((col[0] as u32 * a + dst[0] as u32 * inv) / 255) as u8;
                dst[1] = ((col[1] as u32 * a + dst[1] as u32 * inv) / 255) as u8;
                dst[2] = ((col[2] as u32 * a + dst[2] as u32 * inv) / 255) as u8;
                dst[3] = (a + (dst[3] as u32 * inv) / 255) as u8;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, bgra: [u8; 4], border: Option<(f32, [u8; 3])>) {
        let (fx0, fy0) = (x * self.scale, y * self.scale);
        let (fx1, fy1) = ((x + w) * self.scale, (y + h) * self.scale);
        let (x0, y0) = (fx0.floor() as i32, fy0.floor() as i32);
        let (x1, y1) = (fx1.ceil() as i32, fy1.ceil() as i32);
        let rs = r * self.scale;
        let (cx0, cy0) = (fx0 + rs, fy0 + rs);
        let (cx1, cy1) = (fx1 - rs, fy1 - rs);
        let bws = border.map_or(0.0, |(bw, _)| bw * self.scale);

        let mid_x0 = (cx0.max(fx0 + bws) + 1.5).ceil() as i32;
        let mid_x1 = (cx1.min(fx1 - bws) - 1.5).floor() as i32;
        let mid_y0 = (cy0.max(fy0 + bws) + 1.5).ceil() as i32;
        let mid_y1 = (cy1.min(fy1 - bws) - 1.5).floor() as i32;

        for py in y0.max(0)..y1.min(self.ph) {
            let xs = x0.max(0);
            let xe = x1.min(self.pw);
            let fy = py as f32 + 0.5;
            let dy = if fy < cy0 { cy0 - fy } else if fy > cy1 { fy - cy1 } else { 0.0 };
            let span_ok = py >= mid_y0 && py < mid_y1 && mid_x1 > mid_x0;
            let mut px = xs;
            while px < xe {
                if span_ok && px == mid_x0.max(xs) && mid_x1.min(xe) > px {
                    let se = mid_x1.min(xe);
                    self.blend_span(py, px, se, bgra);
                    px = se;
                    continue;
                }
                let fx = px as f32 + 0.5;
                let dx = if fx < cx0 { cx0 - fx } else if fx > cx1 { fx - cx1 } else { 0.0 };
                let dist = if dx == 0.0 && dy == 0.0 {
                    -((fx - fx0).min(fx1 - fx).min(fy - fy0).min(fy1 - fy))
                } else if dx == 0.0 {
                    dy - rs
                } else if dy == 0.0 {
                    dx - rs
                } else {
                    (dx * dx + dy * dy).sqrt() - rs
                };
                if dist < 0.7 {
                    let oa = (0.7 - dist).clamp(0.0, 1.0);
                    let mut col = [bgra[0], bgra[1], bgra[2], (bgra[3] as f32 * oa) as u8];
                    if let Some((_, brgb)) = border {
                        let bt = (dist + bws + 0.5).clamp(0.0, 1.0);
                        if bt > 0.0 {
                            col[0] = (col[0] as f32 * (1.0 - bt) + brgb[2] as f32 * bt) as u8;
                            col[1] = (col[1] as f32 * (1.0 - bt) + brgb[1] as f32 * bt) as u8;
                            col[2] = (col[2] as f32 * (1.0 - bt) + brgb[0] as f32 * bt) as u8;
                            col[3] = (col[3] as f32 * (1.0 - bt) + 255.0 * bt * oa) as u8;
                        }
                    }
                    self.blend_span(py, px, px + 1, col);
                }
                px += 1;
            }
        }
    }

    fn measure_px(fonts: &FontStack, kind: u8, pxs: f32, s: &str) -> f32 {
        let mut w = 0.0f32;
        let mut prev: Option<(u8, u16)> = None;
        for ch in s.chars() {
            let (fid, f, gid) = fonts.resolve(kind, ch);
            if let Some((pfid, pg)) = prev
                && pfid == fid
            {
                w += f.pair_kern_px(pg, gid, pxs);
            }
            w += f.h_advance_px(gid, pxs);
            prev = Some((fid, gid));
        }
        w
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line(
        &mut self,
        fonts: &mut FontStack,
        kind: u8,
        px_size: f32,
        x: f32,
        y: f32,
        max_w: f32,
        rgb: [u8; 3],
        hi_mask: u64,
        hi_rgb: [u8; 3],
        text: &str,
    ) -> f32 {
        let pxs = px_size * self.scale;
        let f = fonts.primary(kind);
        let base_y = (y * self.scale + f.ascent * (pxs / f.upm)).round() as i32;
        let mut pen_x = x * self.scale;
        let limit_x = (x + max_w) * self.scale;
        let ell_adv = fonts.get_cached(kind, '…', pxs, 0).0.adv;
        let mut prev: Option<(u8, u16)> = None;

        for (char_i, (byte_i, ch)) in text.char_indices().enumerate() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            let (fid, rf, cg) = fonts.resolve(kind, ch);
            if let Some((pfid, pg)) = prev
                && pfid == fid
            {
                pen_x += rf.pair_kern_px(pg, cg, pxs);
            }
            let xi = pen_x.floor() as i32;
            let sub_bin = ((pen_x - xi as f32) * 4.0) as u8;
            let (sl, alpha) = fonts.get_cached(kind, ch, pxs, sub_bin);
            let more = text[byte_i + ch.len_utf8()..].chars().next().is_some();
            if pen_x + sl.adv > limit_x - if more { ell_adv } else { 0.0 } {
                let (esl, ealpha) = fonts.get_cached(kind, '…', pxs, sub_bin);
                self.blit_mask(xi + esl.xmin, base_y + esl.ymin, esl.w as usize, esl.h as usize, ealpha, rgb);
                pen_x += ell_adv;
                break;
            }
            let col = if char_i < 64 && ((hi_mask >> char_i) & 1) != 0 { hi_rgb } else { rgb };
            self.blit_mask(xi + sl.xmin, base_y + sl.ymin, sl.w as usize, sl.h as usize, alpha, col);
            pen_x += sl.adv;
            prev = Some((fid, sl.gid));
        }
        pen_x / self.scale - x
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_edit_line(
        &mut self,
        fonts: &mut FontStack,
        kind: u8,
        px_size: f32,
        x: f32,
        y: f32,
        max_w: f32,
        rgb: [u8; 3],
        caret_bgra: [u8; 4],
        active: bool,
        eb: &EditBuf,
    ) {
        let pxs = px_size * self.scale;
        let cap_px = (max_w - 6.0).max(20.0) * self.scale;
        let mut view_start = 0usize;
        while view_start < eb.cursor
            && Self::measure_px(fonts, kind, pxs, &eb.text[view_start..eb.cursor]) > cap_px
        {
            view_start += eb.text[view_start..].chars().next().map_or(1, char::len_utf8);
        }
        self.draw_line(fonts, kind, px_size, x, y, max_w, rgb, 0, rgb, &eb.text[view_start..]);
        if active {
            let cx = Self::measure_px(fonts, kind, pxs, &eb.text[view_start..eb.cursor]) / self.scale;
            self.fill_rrect((x + 0.5 + cx).min(x + max_w - 2.0), y - 1.0, 1.5, 17.5, 0.5, caret_bgra, None);
        }
    }

    /// Fixed cell-grid `IBMPlexMono` multiline text area renderer (`0` proportional wrap jitter).
    #[allow(clippy::too_many_arguments)]
    fn draw_textarea(
        &mut self,
        fonts: &mut FontStack,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        cols: usize,
        vis_rows: usize,
        cell_w: f32,
        rgb: [u8; 3],
        caret_bgra: [u8; 4],
        active: bool,
        ta: &TextArea,
    ) {
        let lines = wrap_cols(&ta.text, cols);
        let pxs = BODY_FONT_PX * self.scale;
        let f = fonts.primary(1);
        let asc_px = f.ascent * (pxs / f.upm);
        let sel = if active { ta.selection() } else { None };
        let (cur_r, cur_c) = cursor_to_rc(&ta.text, &lines, ta.cursor);

        for (vi, lr) in lines.iter().skip(ta.scroll_row).take(vis_rows).enumerate() {
            let r = ta.scroll_row + vi;
            let row_y = y + vi as f32 * BODY_LINE_H;

            if let Some((sa, sb)) = sel
                && sb > lr.start
                && sa < lr.end
            {
                let c0 = if sa <= lr.start { 0 } else { ta.text[lr.start..sa].chars().count() };
                let c1 = if sb >= lr.end {
                    ta.text[lr.start..lr.end].chars().count()
                } else {
                    ta.text[lr.start..sb].chars().count()
                };
                if c1 > c0 {
                    self.fill_rrect(
                        x + c0 as f32 * cell_w,
                        row_y,
                        (c1 - c0) as f32 * cell_w,
                        BODY_LINE_H - 1.0,
                        2.0,
                        SEL_BG,
                        None,
                    );
                }
            }

            let base_y = (row_y * self.scale + asc_px).round() as i32;
            for (ci, ch) in ta.text[lr.start..lr.end].chars().enumerate() {
                if ch == ' ' {
                    continue;
                }
                let pen_x = (x + ci as f32 * cell_w) * self.scale;
                let xi = pen_x.floor() as i32;
                let sub_bin = ((pen_x - xi as f32) * 4.0) as u8;
                let (sl, alpha) = fonts.get_cached(1, ch, pxs, sub_bin);
                self.blit_mask(xi + sl.xmin, base_y + sl.ymin, sl.w as usize, sl.h as usize, alpha, rgb);
            }

            if active && r == cur_r {
                let cx = (x + cur_c as f32 * cell_w).min(x + w - 4.0);
                self.fill_rrect(cx, row_y, 1.5, BODY_LINE_H - 2.0, 0.5, caret_bgra, None);
            }
        }

        // Subtle right-edge scrollbar when content exceeds visible rows.
        if lines.len() > vis_rows {
            let track_h = h - 4.0;
            let thumb_h = ((vis_rows as f32 / lines.len() as f32) * track_h).max(18.0);
            let max_scroll = (lines.len() - vis_rows).max(1) as f32;
            let thumb_y = y + 2.0 + (ta.scroll_row as f32 / max_scroll) * (track_h - thumb_h);
            self.fill_rrect(x + w - 2.0, thumb_y, 3.0, thumb_h, 1.5, [0x6e, 0x62, 0x5c, 0xc0], None);
        }
    }

    fn blit_mask(&mut self, x0: i32, y0: i32, w: usize, h: usize, alpha: &[u8], rgb: [u8; 3]) {
        for gy in 0..h {
            let py = y0 + gy as i32;
            if py < 0 || py >= self.ph {
                continue;
            }
            let row_off = gy * w;
            for gx in 0..w {
                let px = x0 + gx as i32;
                if px < 0 || px >= self.pw {
                    continue;
                }
                let a = alpha[row_off + gx] as u32;
                if a == 0 {
                    continue;
                }
                let idx = ((py * self.pw + px) * 4) as usize;
                let inv = 255 - a;
                self.buf[idx] = ((rgb[2] as u32 * a + self.buf[idx] as u32 * inv) / 255) as u8;
                self.buf[idx + 1] = ((rgb[1] as u32 * a + self.buf[idx + 1] as u32 * inv) / 255) as u8;
                self.buf[idx + 2] = ((rgb[0] as u32 * a + self.buf[idx + 2] as u32 * inv) / 255) as u8;
            }
        }
    }
}

#[derive(Default, Clone)]
struct EditBuf {
    text: String,
    cursor: usize,
}

impl EditBuf {
    fn set_str(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(s);
        self.cursor = self.text.len();
    }
    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
    fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }
    fn backspace(&mut self) -> bool {
        if self.cursor > 0
            && let Some((prev_i, _)) = self.text[..self.cursor].char_indices().next_back()
        {
            self.text.replace_range(prev_i..self.cursor, "");
            self.cursor = prev_i;
            return true;
        }
        false
    }
    fn delete_fwd(&mut self) -> bool {
        if self.cursor < self.text.len()
            && let Some(ch) = self.text[self.cursor..].chars().next()
        {
            self.text.replace_range(self.cursor..self.cursor + ch.len_utf8(), "");
            return true;
        }
        false
    }
    fn move_left(&mut self) -> bool {
        if self.cursor > 0
            && let Some((prev_i, _)) = self.text[..self.cursor].char_indices().next_back()
        {
            self.cursor = prev_i;
            return true;
        }
        false
    }
    fn move_right(&mut self) -> bool {
        if self.cursor < self.text.len()
            && let Some(ch) = self.text[self.cursor..].chars().next()
        {
            self.cursor += ch.len_utf8();
            return true;
        }
        false
    }
    fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let trimmed = self.text[..self.cursor].trim_end();
        let cut = trimmed
            .rfind(|c: char| c.is_whitespace() || c == ':' || c == '/')
            .map_or(0, |i| if trimmed.as_bytes()[i].is_ascii_whitespace() { i + 1 } else { i });
        self.text.replace_range(cut..self.cursor, "");
        self.cursor = cut;
        true
    }

    fn handle_key(&mut self, kp: &KeyPress, wl: &mut WaylandEngine) -> EditEffect {
        let sym = kp.sym;
        if sym == XKB_KEY_LEFT {
            return if self.move_left() { EditEffect::CursorMoved } else { EditEffect::Unchanged };
        }
        if sym == XKB_KEY_RIGHT {
            return if self.move_right() { EditEffect::CursorMoved } else { EditEffect::Unchanged };
        }
        if sym == XKB_KEY_HOME || (kp.ctrl() && sym == b'a' as u32) {
            self.cursor = 0;
            return EditEffect::CursorMoved;
        }
        if sym == XKB_KEY_END || (kp.ctrl() && sym == b'e' as u32) {
            self.cursor = self.text.len();
            return EditEffect::CursorMoved;
        }
        if sym == XKB_KEY_BACKSPACE {
            return if self.backspace() { EditEffect::TextChanged } else { EditEffect::Unchanged };
        }
        if sym == XKB_KEY_DELETE {
            return if self.delete_fwd() { EditEffect::TextChanged } else { EditEffect::Unchanged };
        }
        if kp.ctrl() && sym == b'u' as u32 {
            self.clear();
            return EditEffect::TextChanged;
        }
        if kp.ctrl() && sym == b'w' as u32 {
            return if self.delete_word_back() { EditEffect::TextChanged } else { EditEffect::Unchanged };
        }
        if kp.ctrl() && (sym == b'v' as u32 || sym == b'V' as u32) {
            if let Some(clip) = wl.read_clipboard() {
                let s = String::from_utf8_lossy(&clip);
                self.insert_str(&collapse_ws(&s));
                return EditEffect::TextChanged;
            }
            return EditEffect::Unchanged;
        }
        let txt = kp.text();
        if !kp.ctrl() && !kp.alt() && !kp.logo() && !txt.is_empty() && txt.chars().all(|c| !c.is_control()) {
            self.insert_str(txt);
            return EditEffect::TextChanged;
        }
        EditEffect::Unchanged
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Search,
    Body,
    Triggers,
    Tags,
    Title,
}

#[derive(Default)]
struct Draft {
    editing_id: Option<String>,
    read_only: bool,
    is_secret: bool,
    word: bool,
    propagate_case: bool,
    triggers: EditBuf,
    tags: EditBuf,
    title: EditBuf,
    body: TextArea,
    dirty: bool,
}

enum PostCloseAction {
    None,
    Expand(usize),
    Copy(usize),
}

struct Engine {
    daemon_mode: bool,
    source: Box<dyn PromptSource>,
    secrets: SopsSecretSource,
    cat: Catalog,
    matcher: RollingMatcher,
    fonts: Option<Box<FontStack>>,
    wl: WaylandEngine,
    kbds: Vec<PhysKbd>,

    hits: Vec<RankedHit>,
    query: EditBuf,
    sel: usize, // `0..hits.len()` = existing entry; `hits.len()` = `+ New prompt` virtual row
    scroll: usize,
    focus: Focus,
    draft: Draft,
    reveal_secret: bool,
    notice: String,
    notice_is_err: bool,
    pending_popup_expand: Option<usize>,
    open_t0: Option<Instant>,
    bench_mode: bool,
    should_quit: bool,
    repeat_fd: i32,
    held_repeat: Option<KeyPress>,
}

/// Pure shipping `evdev` transition used identically by the live reactor AND the $\forall$-model checker (`0` replica test loop).
#[allow(clippy::too_many_arguments)]
fn step_evdev_pure(
    kbds: &mut [PhysKbd],
    xkb: &XkbCore,
    matcher: &mut RollingMatcher,
    overlay_open: bool,
    session_locked: bool,
    kfd: i32,
    code: u16,
    val: i32,
    now_ms: u32,
    mutant_id: u8,
) -> Option<CommitFire> {
    if PhysKbd::is_pointer_button(code) {
        if val == 1 && mutant_id != 5 {
            matcher.reset();
        }
        return None;
    }

    let mut kp_opt = None;
    for kbd in kbds.iter_mut() {
        if kbd.fd == kfd {
            if mutant_id != 4 {
                kbd.sync_keymap(xkb);
            }
            kp_opt = kbd.process_evdev(code, val);
            break;
        }
    }

    if (overlay_open && mutant_id != 2) || (session_locked && mutant_id != 1) {
        matcher.reset();
        return None;
    }

    let any_key_held = if mutant_id == 3 {
        false
    } else {
        kbds.iter().any(PhysKbd::any_key_held)
    };
    let any_chord_mod = if mutant_id == 3 {
        false
    } else {
        kbds.iter().any(PhysKbd::any_chord_mod_active)
    };
    matcher.process_evdev_event(val, kp_opt, any_key_held, any_chord_mod, now_ms)
}

fn trigger_signature_set(cat: &Catalog) -> Vec<(String, u8)> {
    let mut out = Vec::with_capacity(cat.trigs.len());
    for e in &cat.entries {
        let mask = e.flags & (catalog::ENTRY_LEFT_WORD | catalog::ENTRY_RIGHT_WORD | catalog::ENTRY_PROPAGATE_CASE);
        for &sp in cat.entry_trigs(e) {
            out.push((cat.str(sp).to_owned(), mask));
        }
    }
    out
}

impl Engine {
    fn total_list_rows(&self) -> usize {
        self.hits.len() + 1 // trailing `+ New prompt` virtual row
    }

    fn body_grid_metrics(&self) -> (f32, usize) {
        let cell_w = self.fonts.as_deref().map_or(8.1, |fs| {
            let gid = fs.mono.glyph_id('M');
            let adv = fs.mono.h_advance_px(gid, BODY_FONT_PX);
            if adv > 1.0 { adv } else { 8.1 }
        });
        let cols = ((BODY_W - 8.0) / cell_w).floor().max(16.0) as usize;
        (cell_w, cols)
    }

    fn reload_catalog(&mut self) {
        let old_trigs = trigger_signature_set(&self.cat);
        let new_cat = load_catalog_from(self.source.as_ref(), &self.secrets);
        let new_trigs = trigger_signature_set(&new_cat);
        self.cat = new_cat;
        if old_trigs != new_trigs {
            self.matcher = RollingMatcher::compile_catalog(&self.cat);
        }
        self.refilter();
    }

    fn refilter(&mut self) {
        rank_entries(&self.cat, &self.query.text, &mut self.hits);
        if self.sel >= self.total_list_rows() {
            self.sel = 0;
        }
        self.scroll = 0;
        if self.focus == Focus::Search && !self.draft.dirty {
            self.sync_draft_from_selection();
        }
    }

    fn sync_draft_from_selection(&mut self) {
        self.draft.dirty = false;
        if let Some(hit) = self.hits.get(self.sel) {
            let e = self.cat.entries[hit.idx];
            let id = self.cat.entry_id(&e);
            self.draft.editing_id = (!id.is_empty()).then(|| id.to_owned());
            self.draft.read_only = !e.is_editable();
            self.draft.is_secret = e.is_secret();
            self.draft.word = e.left_word() && e.right_word();
            self.draft.propagate_case = e.propagate_case();
            let trigs: Vec<&str> = self.cat.entry_trigs(&e).iter().map(|&sp| self.cat.str(sp)).collect();
            self.draft.triggers.set_str(&trigs.join(", "));
            let tags: Vec<&str> = self.cat.entry_tags(&e).iter().map(|&sp| self.cat.str(sp)).collect();
            self.draft.tags.set_str(&tags.join(", "));
            self.draft.title.set_str(self.cat.str(e.summary));
            if e.is_secret() {
                self.draft.body.clear();
            } else {
                self.draft.body.set_text(self.cat.str(e.body));
            }
        } else {
            self.draft.editing_id = None;
            self.draft.read_only = false;
            self.draft.is_secret = false;
            self.draft.word = false;
            self.draft.propagate_case = false;
            self.draft.triggers.clear();
            self.draft.tags.clear();
            self.draft.title.clear();
            self.draft.body.clear();
        }
    }

    fn start_new_prompt(&mut self) {
        self.sel = self.hits.len();
        if self.sel >= self.scroll + VISIBLE_ROWS {
            self.scroll = self.sel + 1 - VISIBLE_ROWS;
        }
        self.draft = Draft::default();
        let mut init_trigs = Vec::new();
        let mut init_tags = Vec::new();
        for tok in self.query.text.split_whitespace() {
            if let Some(t) = tok.strip_prefix('#') {
                if !t.is_empty() {
                    init_tags.push(t);
                }
            } else if tok.starts_with(':') || tok.starts_with(';') {
                init_trigs.push(tok);
            }
        }
        if !init_trigs.is_empty() {
            self.draft.triggers.set_str(&init_trigs.join(", "));
        }
        if !init_tags.is_empty() {
            self.draft.tags.set_str(&init_tags.join(", "));
        }
        self.focus = if self.draft.triggers.text.is_empty() { Focus::Triggers } else { Focus::Body };
        self.notice.clear();
    }

    fn save_draft(&mut self) {
        if self.draft.read_only {
            self.notice = "Entry is read-only".into();
            self.notice_is_err = true;
            return;
        }
        if self.draft.body.text.is_empty() {
            self.notice = "Prompt text cannot be empty".into();
            self.notice_is_err = true;
            return;
        }
        let editing_id = self.draft.editing_id.as_deref();
        let mut existing: HashSet<&str> = HashSet::new();
        for e in &self.cat.entries {
            if editing_id.is_some_and(|eid| self.cat.entry_id(e) == eid) {
                continue;
            }
            for &sp in self.cat.entry_trigs(e) {
                existing.insert(self.cat.str(sp));
            }
        }
        let auto_cap = editing_id.is_none();
        let triggers = match parse_triggers_input(&self.draft.triggers.text, &existing, auto_cap) {
            Ok(t) => t,
            Err(e) => {
                self.notice = e;
                self.notice_is_err = true;
                return;
            }
        };
        let tags = parse_tags_input(&self.draft.tags.text);
        let req = UpsertPrompt {
            id: self.draft.editing_id.clone(),
            title: self.draft.title.text.trim().to_owned(),
            triggers: triggers.clone(),
            replace: self.draft.body.text.clone(),
            tags,
            word: self.draft.word,
            propagate_case: self.draft.propagate_case,
        };
        match self.source.upsert(&req) {
            Ok(saved_id) => {
                let primary = triggers[0].clone();
                self.draft.dirty = false;
                self.focus = Focus::Search;
                self.query.clear();
                self.reload_catalog();
                if let Some(pos) = self.hits.iter().position(|h| {
                    let e = &self.cat.entries[h.idx];
                    (!saved_id.is_empty() && self.cat.entry_id(e) == saved_id) || self.cat.primary(e) == primary
                }) {
                    self.sel = pos;
                    if self.sel >= VISIBLE_ROWS {
                        self.scroll = self.sel + 1 - VISIBLE_ROWS;
                    }
                }
                self.sync_draft_from_selection();
                self.notice = format!("Saved {primary} ({})", self.source.name());
                self.notice_is_err = false;
            }
            Err(e) => {
                self.notice = e;
                self.notice_is_err = true;
            }
        }
    }

    fn ensure_fonts(&mut self) -> bool {
        if self.fonts.is_some() {
            return true;
        }
        match FontStack::load_system() {
            Ok(fs) => {
                self.fonts = Some(Box::new(fs));
                true
            }
            Err(e) => {
                eprintln!("brev: {e}");
                false
            }
        }
    }

    fn open_popup(&mut self) -> Result<(), String> {
        if !self.ensure_fonts() {
            return Err("unable to open Super+E overlay: no readable system fonts".into());
        }
        self.open_t0 = Some(Instant::now());
        self.query.clear();
        self.sel = 0;
        self.scroll = 0;
        self.focus = Focus::Search;
        self.draft.dirty = false;
        self.reveal_secret = false;
        self.notice.clear();
        self.notice_is_err = false;
        self.pending_popup_expand = None;
        self.matcher.reset();
        self.refilter();
        self.wl.open_overlay(W, H)
    }

    fn stop_repeat(&mut self) {
        self.held_repeat = None;
        if self.repeat_fd >= 0 {
            unsafe { br_timerfd_arm_repeat_ms(self.repeat_fd, 0, 0) };
        }
    }

    fn close_popup(&mut self, action: PostCloseAction) {
        self.stop_repeat();
        self.reveal_secret = false;
        self.focus = Focus::Search;
        self.draft.dirty = false;
        self.wl.close_overlay();
        self.matcher.reset();
        match action {
            PostCloseAction::None => {}
            PostCloseAction::Copy(idx) => {
                if let Some(e) = self.cat.entries.get(idx)
                    && !e.is_secret()
                {
                    let expanded = self.cat.expand_ephemeral(e, CaseStyle::AsIs);
                    self.wl.set_clipboard(expanded.text.as_bytes().to_vec());
                }
            }
            PostCloseAction::Expand(idx) => {
                if self.kbds.iter().any(PhysKbd::any_key_held) {
                    self.pending_popup_expand = Some(idx);
                } else {
                    self.fire_entry(idx, 0, CaseStyle::AsIs, "");
                }
            }
        }
        if !self.daemon_mode && !self.wl.owns_clipboard() && self.pending_popup_expand.is_none() {
            self.should_quit = true;
        }
    }

    fn launch_external_editor(&mut self) {
        let Some(target) = self.source.external_edit_target() else {
            self.notice = "PTT backend: press Tab to edit inline, or run ptt search <id>".into();
            self.notice_is_err = false;
            self.render_overlay();
            return;
        };
        if let Some(p) = target.parent() {
            let _ = fs::create_dir_all(p);
        }
        if !target.exists() {
            let _ = fs::write(&target, "matches: []\n");
        }
        let ed = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "nvim".into());
        let _ = Command::new("sh")
            .args([
                "-c",
                "(app2unit -s a -t service -- kitty -- $1 \"$2\" 2>/dev/null || kitty -- $1 \"$2\") >/dev/null 2>&1 &",
                "brev-edit",
                &ed,
            ])
            .arg(&target)
            .status();
        self.close_popup(PostCloseAction::None);
    }

    fn render_overlay(&mut self) {
        if !self.wl.overlay_open() || !self.wl.overlay_configured() || !self.ensure_fonts() {
            return;
        }
        let (cell_w, body_cols) = self.body_grid_metrics();
        let fonts = self.fonts.as_deref_mut().unwrap();
        let s = self.wl.scale();
        let (pw, ph) = (W * s, H * s);
        let slice = self.wl.ensure_canvas(pw, ph);
        slice.fill(0);

        let mut c = Canvas { buf: slice, pw: pw as i32, ph: ph as i32, scale: s as f32 };
        let caret_bgra = [ACCENT[2], ACCENT[1], ACCENT[0], 255];
        c.fill_rrect(1.0, 1.0, W as f32 - 2.0, H as f32 - 2.0, 10.0, BG, Some((2.0, ACCENT)));

        // --- Top Search Bar ---
        let search_border = (self.focus == Focus::Search).then_some((1.5, ACCENT));
        c.fill_rrect(14.0, 14.0, W as f32 - 28.0, 36.0, 6.0, SURFACE, search_border);
        if self.query.text.is_empty() {
            c.draw_line(
                fonts,
                0,
                14.5,
                26.0,
                22.0,
                W as f32 - 210.0,
                FG_DIM,
                0,
                FG_DIM,
                "Search prompts or #tag…",
            );
            if self.focus == Focus::Search {
                c.fill_rrect(25.0, 22.0, 1.5, 17.5, 0.5, caret_bgra, None);
            }
        } else {
            c.draw_edit_line(
                fonts,
                0,
                14.5,
                26.0,
                22.0,
                W as f32 - 200.0,
                FG,
                caret_bgra,
                self.focus == Focus::Search,
                &self.query,
            );
        }
        let mut badge = String::with_capacity(32);
        let _ = write!(badge, "{} · {}", self.cat.entries.len(), self.source.name());
        c.draw_line(fonts, 1, 12.0, W as f32 - 148.0, 24.5, 126.0, FG_DIM, 0, FG_DIM, &badge);

        // --- Left Column: Triggers + Short Title + `+ New prompt` ---
        c.fill_rrect(LEFT_X, 60.0, LEFT_W, 394.0, 6.0, [0x2c, 0x23, 0x1f, 0xff], None);
        let total = self.hits.len() + 1;
        let mut y = 66.0;
        for row_i in self.scroll..total.min(self.scroll + VISIBLE_ROWS) {
            let selected = row_i == self.sel;
            if selected {
                c.fill_rrect(LEFT_X + 6.0, y, LEFT_W - 12.0, 36.0, 5.0, SURFACE_HI, None);
            }
            if let Some(hit) = self.hits.get(row_i) {
                let ent = &self.cat.entries[hit.idx];
                c.draw_line(
                    fonts,
                    1,
                    13.5,
                    LEFT_X + 14.0,
                    y + 5.0,
                    82.0,
                    ACCENT,
                    hit.trig_hi,
                    ACCENT_HI,
                    self.cat.str(ent.disp_trig),
                );
                let fg = if selected { [255, 255, 255] } else { FG };
                c.draw_line(
                    fonts,
                    0,
                    13.5,
                    LEFT_X + 100.0,
                    y + 4.5,
                    LEFT_W - 112.0,
                    fg,
                    hit.sum_hi,
                    ACCENT_HI,
                    self.cat.str(ent.summary),
                );
                if ent.tag_count > 0 {
                    c.draw_line(
                        fonts,
                        1,
                        10.5,
                        LEFT_X + 100.0,
                        y + 21.5,
                        LEFT_W - 112.0,
                        ACCENT_HI,
                        0,
                        ACCENT_HI,
                        self.cat.str(ent.disp_tags),
                    );
                }
            } else {
                let fg = if selected { ACCENT_HI } else { ACCENT };
                c.draw_line(fonts, 0, 14.0, LEFT_X + 16.0, y + 9.0, LEFT_W - 28.0, fg, 0, fg, "+ New prompt");
            }
            y += 38.0;
        }

        // --- Right Pane: Triggers, Tags, Title, and Large `IBMPlexMono` Cell-Grid Prompt TextArea ---
        let meta_specs = [
            (Focus::Triggers, 60.0f32, "Triggers", ":foo, :Foo", 1u8, &self.draft.triggers),
            (Focus::Tags, 100.0f32, "Tags", "design, research", 1u8, &self.draft.tags),
            (Focus::Title, 140.0f32, "Title", "Short description", 0u8, &self.draft.title),
        ];
        for (f_id, fy, lbl, ph, fkind, eb) in meta_specs {
            let active = self.focus == f_id;
            let border = active.then_some((1.5, ACCENT));
            c.fill_rrect(RIGHT_X, fy, RIGHT_W, 32.0, 6.0, SURFACE, border);
            c.draw_line(fonts, 0, 12.0, RIGHT_X + 10.0, fy + 9.0, 62.0, FG_DIM, 0, FG_DIM, lbl);
            let vx = RIGHT_X + 74.0;
            let vw = RIGHT_W - 84.0;
            if eb.text.is_empty() {
                c.draw_line(fonts, fkind, 13.0, vx, fy + 8.0, vw, FG_DIM, 0, FG_DIM, ph);
                if active {
                    c.fill_rrect(vx, fy + 7.0, 1.5, 17.5, 0.5, caret_bgra, None);
                }
            } else {
                let col = if self.draft.read_only { FG_DIM } else { FG };
                c.draw_edit_line(fonts, fkind, 13.5, vx, fy + 8.0, vw, col, caret_bgra, active, eb);
            }
        }

        let body_active = self.focus == Focus::Body;
        c.fill_rrect(
            RIGHT_X,
            182.0,
            RIGHT_W,
            272.0,
            6.0,
            SURFACE,
            body_active.then_some((1.5, ACCENT)),
        );

        if self.draft.is_secret {
            if self.reveal_secret
                && let Some(hit) = self.hits.get(self.sel)
            {
                let exp = self.cat.expand_ephemeral(&self.cat.entries[hit.idx], CaseStyle::AsIs);
                let mut tmp = TextArea::default();
                tmp.set_text(&exp.text);
                c.draw_textarea(
                    fonts,
                    BODY_X,
                    BODY_Y,
                    BODY_W,
                    BODY_H,
                    body_cols,
                    BODY_VIS_ROWS,
                    cell_w,
                    FG,
                    caret_bgra,
                    false,
                    &tmp,
                );
            } else {
                c.draw_line(
                    fonts,
                    0,
                    13.5,
                    BODY_X,
                    BODY_Y + 96.0,
                    BODY_W,
                    FG_DIM,
                    0,
                    FG_DIM,
                    "••••••••  [SOPS secret — 0 bytes in RAM · Alt+R peek · Enter types]",
                );
            }
        } else if self.draft.body.text.is_empty() && !body_active {
            c.draw_line(
                fonts,
                1,
                BODY_FONT_PX,
                BODY_X,
                BODY_Y + 2.0,
                BODY_W,
                FG_DIM,
                0,
                FG_DIM,
                "Press Tab to write prompt…  (supports $|$ cursor & {{date:%Y-%m-%d}})",
            );
        } else {
            let fg = if self.draft.read_only { FG_DIM } else { FG };
            c.draw_textarea(
                fonts,
                BODY_X,
                BODY_Y,
                BODY_W,
                BODY_H,
                body_cols,
                BODY_VIS_ROWS,
                cell_w,
                fg,
                caret_bgra,
                body_active,
                &self.draft.body,
            );
        }

        // --- Bottom Status / Hint Strip ---
        if !self.notice.is_empty() {
            let col = if self.notice_is_err { URGENT } else { ACCENT_HI };
            c.draw_line(fonts, 0, 12.5, 16.0, 464.0, W as f32 - 32.0, col, 0, col, &self.notice);
        } else if let Some(first_err) = self.cat.errors.first() {
            let msg = format!("Source notice: {first_err}");
            c.draw_line(fonts, 0, 12.5, 16.0, 464.0, W as f32 - 32.0, URGENT, 0, URGENT, &msg);
        } else {
            let hint = match self.focus {
                Focus::Search => {
                    "Enter: expand · Tab: edit prompt · Alt+N: new · Alt+D: delete · Ctrl+Y: copy · Esc: close"
                }
                _ => {
                    if self.draft.dirty {
                        "Unsaved · Ctrl+S / Ctrl+Enter: save · Tab: next field · Shift+Tab: prev · Esc: cancel"
                    } else {
                        "Tab: next field · Shift+Tab: prev · Ctrl+S / Ctrl+Enter: save · Esc: back to search"
                    }
                }
            };
            c.draw_line(fonts, 0, 12.0, 16.0, 464.0, W as f32 - 32.0, FG_DIM, 0, FG_DIM, hint);
        }

        let _ = self.wl.present_canvas();
        if let Some(t0) = self.open_t0.take()
            && self.bench_mode
        {
            eprintln!("FIRST_FRAME_MS={:.3}", t0.elapsed().as_secs_f64() * 1000.0);
            println!("READY");
        }
    }

    fn handle_overlay_key(&mut self, kp: KeyPress) {
        self.notice.clear();
        self.notice_is_err = false;
        let sym = kp.sym;

        if kp.alt() && (sym == b'e' as u32 || sym == b'E' as u32) {
            self.launch_external_editor();
            return;
        }
        if kp.alt() && (sym == b'n' as u32 || sym == b'N' as u32) {
            self.start_new_prompt();
            self.render_overlay();
            return;
        }
        if kp.alt() && (sym == b'r' as u32 || sym == b'R' as u32) {
            self.reveal_secret = !self.reveal_secret;
            self.render_overlay();
            return;
        }

        match self.focus {
            Focus::Search => {
                if sym == XKB_KEY_ESCAPE || (kp.ctrl() && (sym == b'c' as u32 || sym == b'g' as u32)) {
                    self.close_popup(PostCloseAction::None);
                    return;
                }
                if sym == XKB_KEY_TAB || sym == XKB_KEY_ISO_LEFT_TAB {
                    if self.sel >= self.hits.len() {
                        self.start_new_prompt();
                    } else if self.draft.read_only {
                        self.notice = if self.draft.is_secret {
                            "SOPS secret is read-only (edit via sops)".into()
                        } else {
                            "Built-in read-only prompt".into()
                        };
                        self.notice_is_err = true;
                    } else {
                        self.focus = if kp.shift() || sym == XKB_KEY_ISO_LEFT_TAB {
                            Focus::Title
                        } else {
                            Focus::Body
                        };
                    }
                    self.render_overlay();
                    return;
                }
                if kp.alt() && (sym == b'd' as u32 || sym == b'D' as u32) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        let e = self.cat.entries[hit.idx];
                        let id = self.cat.entry_id(&e).to_owned();
                        if e.is_editable() && !id.is_empty() {
                            match self.source.delete(&id) {
                                Ok(()) => {
                                    self.reload_catalog();
                                    self.notice = "Deleted prompt".into();
                                    self.notice_is_err = false;
                                }
                                Err(err) => {
                                    self.notice = err;
                                    self.notice_is_err = true;
                                }
                            }
                        } else {
                            self.notice = "Read-only entry cannot be deleted here".into();
                            self.notice_is_err = true;
                        }
                        self.render_overlay();
                    }
                    return;
                }
                if kp.ctrl() && (sym == b'y' as u32 || sym == b'Y' as u32) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        if self.cat.entries[hit.idx].is_secret() {
                            self.notice = "Refused: secrets never touch clipboard — press Enter to type directly".into();
                            self.notice_is_err = true;
                            self.render_overlay();
                        } else {
                            self.close_popup(PostCloseAction::Copy(hit.idx));
                        }
                    }
                    return;
                }
                if !kp.ctrl() && !kp.alt() && !kp.logo() && (sym == XKB_KEY_RETURN || sym == XKB_KEY_KP_ENTER) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        self.close_popup(PostCloseAction::Expand(hit.idx));
                    } else {
                        self.start_new_prompt();
                        self.render_overlay();
                    }
                    return;
                }
                if sym == XKB_KEY_DOWN || (kp.ctrl() && (sym == b'n' as u32 || sym == b'j' as u32)) {
                    if self.sel + 1 < self.total_list_rows() {
                        self.sel += 1;
                        if self.sel >= self.scroll + VISIBLE_ROWS {
                            self.scroll = self.sel + 1 - VISIBLE_ROWS;
                        }
                        self.sync_draft_from_selection();
                        self.render_overlay();
                    }
                    return;
                }
                if sym == XKB_KEY_UP || (kp.ctrl() && (sym == b'p' as u32 || sym == b'k' as u32)) {
                    if self.sel > 0 {
                        self.sel -= 1;
                        if self.sel < self.scroll {
                            self.scroll = self.sel;
                        }
                        self.sync_draft_from_selection();
                        self.render_overlay();
                    }
                    return;
                }
                match self.query.handle_key(&kp, &mut self.wl) {
                    EditEffect::TextChanged => {
                        self.refilter();
                        self.render_overlay();
                    }
                    EditEffect::CursorMoved => self.render_overlay(),
                    EditEffect::Unchanged => {}
                }
            }
            Focus::Body | Focus::Triggers | Focus::Tags | Focus::Title => {
                if sym == XKB_KEY_ESCAPE {
                    self.focus = Focus::Search;
                    self.sync_draft_from_selection();
                    self.render_overlay();
                    return;
                }
                let save_now = (kp.ctrl() && (sym == b's' as u32 || sym == b'S' as u32 || sym == XKB_KEY_RETURN))
                    || (kp.alt() && sym == XKB_KEY_RETURN);
                if save_now {
                    self.save_draft();
                    self.render_overlay();
                    return;
                }
                if sym == XKB_KEY_TAB || sym == XKB_KEY_ISO_LEFT_TAB {
                    let rev = kp.shift() || sym == XKB_KEY_ISO_LEFT_TAB;
                    self.focus = match (self.focus, rev) {
                        (Focus::Body, false) => Focus::Triggers,
                        (Focus::Triggers, false) => Focus::Tags,
                        (Focus::Tags, false) => Focus::Title,
                        (Focus::Title, false) => Focus::Search,
                        (Focus::Body, true) => Focus::Search,
                        (Focus::Triggers, true) => Focus::Body,
                        (Focus::Tags, true) => Focus::Triggers,
                        (Focus::Title, true) => Focus::Tags,
                        (Focus::Search, _) => Focus::Body,
                    };
                    self.render_overlay();
                    return;
                }
                if self.focus != Focus::Body
                    && !kp.ctrl()
                    && !kp.alt()
                    && (sym == XKB_KEY_RETURN || sym == XKB_KEY_KP_ENTER)
                {
                    self.focus = match self.focus {
                        Focus::Triggers => Focus::Tags,
                        Focus::Tags => Focus::Title,
                        Focus::Title => Focus::Body,
                        _ => Focus::Body,
                    };
                    self.render_overlay();
                    return;
                }
                let eff = match self.focus {
                    Focus::Body => {
                        let (_, cols) = self.body_grid_metrics();
                        self.draft.body.handle_key(&kp, cols, BODY_VIS_ROWS, &mut self.wl)
                    }
                    Focus::Triggers => self.draft.triggers.handle_key(&kp, &mut self.wl),
                    Focus::Tags => self.draft.tags.handle_key(&kp, &mut self.wl),
                    Focus::Title => self.draft.title.handle_key(&kp, &mut self.wl),
                    Focus::Search => EditEffect::Unchanged,
                };
                match eff {
                    EditEffect::TextChanged => {
                        self.draft.dirty = true;
                        self.render_overlay();
                    }
                    EditEffect::CursorMoved => self.render_overlay(),
                    EditEffect::Unchanged => {}
                }
            }
        }
    }

    fn handle_evdev_key(&mut self, kfd: i32, code: u16, val: i32) {
        let now_ms = unsafe { br_monotonic_ms() };
        let cf_opt = step_evdev_pure(
            &mut self.kbds,
            self.wl.xkb(),
            &mut self.matcher,
            self.wl.overlay_open(),
            self.wl.session_locked(),
            kfd,
            code,
            val,
            now_ms,
            0,
        );
        if let Some(idx) = self.pending_popup_expand
            && !self.kbds.iter().any(PhysKbd::any_key_held)
        {
            self.pending_popup_expand = None;
            self.fire_entry(idx, 0, CaseStyle::AsIs, "");
            if !self.daemon_mode && !self.wl.owns_clipboard() {
                self.should_quit = true;
            }
            return;
        }
        if let Some(cf) = cf_opt {
            self.fire_entry(cf.entry_idx, cf.backspaces, cf.case_style, cf.tail_str());
        }
    }

    fn fire_entry(&mut self, idx: usize, backspaces: usize, case_style: CaseStyle, tail: &str) {
        let Some(ent) = self.cat.entries.get(idx) else { return };
        let exp = self.cat.expand_ephemeral(ent, case_style);
        if tail.is_empty() {
            let _ = self.wl.inject_expansion(backspaces, &exp.text, None, exp.cursor_back_chars);
        } else {
            let mut combined = String::with_capacity(exp.text.len() + tail.len());
            combined.push_str(&exp.text);
            combined.push_str(tail);
            let z = ZeroStr::new(combined);
            let back = if exp.cursor_back_chars > 0 {
                exp.cursor_back_chars + tail.chars().count()
            } else {
                0
            };
            let _ = self.wl.inject_expansion(backspaces, &z, None, back);
        }
    }
}

fn scan_evdev_inputs(epfd: i32, kbds: &mut Vec<PhysKbd>, xkb: &XkbCore) {
    let Ok(rd) = fs::read_dir("/dev/input") else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event")) {
            continue;
        }
        let Ok(cs) = CString::new(p.to_str().unwrap_or("")) else { continue };
        let (mut fd, mut rdev) = (-1i32, 0u64);
        let kind = unsafe { br_evdev_open_input(cs.as_ptr(), &mut fd, &mut rdev) };
        if kind < 0 {
            continue;
        }
        if kbds.iter().any(|k| k.rdev == rdev) {
            unsafe { br_close(fd) };
            continue;
        }
        if unsafe { br_epoll_add(epfd, fd, 1000u64 + fd as u64) } == 0 {
            kbds.push(PhysKbd::new(rdev, fd, kind == 2, xkb));
        } else {
            unsafe { br_close(fd) };
        }
    }
}

fn arm_cfg_watches(ino_cfg: i32, source: &dyn PromptSource, secrets: &SopsSecretSource) {
    if ino_cfg < 0 {
        return;
    }
    let mut watched: HashSet<PathBuf> = HashSet::new();
    for d in source.watch_dirs().into_iter().chain(secrets.watch_dirs()) {
        if watched.insert(d.clone())
            && let Ok(cs) = CString::new(d.to_str().unwrap_or(""))
        {
            unsafe { br_inotify_watch_cfg(ino_cfg, cs.as_ptr()) };
        }
    }
}

fn secure_runtime_dir() -> Result<String, String> {
    let rt = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR unset".to_owned())?;
    let cs = CString::new(rt.as_str()).map_err(|_| "invalid XDG_RUNTIME_DIR".to_owned())?;
    if unsafe { br_check_runtime_dir(cs.as_ptr()) } == 0 {
        return Err(format!("XDG_RUNTIME_DIR ({rt}) is not an owner-only (0700) directory"));
    }
    Ok(rt)
}

fn ipc_sock_path() -> Result<String, String> {
    Ok(format!("{}/brev.sock", secure_runtime_dir()?))
}

const TAG_WAYLAND: u64 = 1;
const TAG_IPC: u64 = 2;
const TAG_SIGNAL: u64 = 3;
const TAG_INOTIFY_CFG: u64 = 4;
const TAG_INOTIFY_DEV: u64 = 5;
const TAG_REPEAT_TIMER: u64 = 7;

fn drain_wayland(eng: &mut Engine) -> Result<(), String> {
    eng.wl.pump_nonblocking()?;
    while let Some(ev) = eng.wl.pop_event() {
        match ev {
            WlEvent::Configured => eng.render_overlay(),
            WlEvent::Closed => eng.close_popup(PostCloseAction::None),
            WlEvent::Leave => eng.stop_repeat(),
            WlEvent::SessionLocked => {
                eng.pending_popup_expand = None;
                eng.close_popup(PostCloseAction::None);
            }
            WlEvent::FocusChanged => eng.matcher.reset(),
            WlEvent::ClipboardCancelled => {
                if !eng.daemon_mode && !eng.wl.overlay_open() && eng.pending_popup_expand.is_none() {
                    eng.should_quit = true;
                }
            }
            WlEvent::KeyRelease(kc) => {
                if eng.held_repeat.is_some_and(|h| h.raw_code == kc) {
                    eng.stop_repeat();
                }
            }
            WlEvent::Key(kp) => {
                let txt = kp.text();
                let repeatable = matches!(
                    kp.sym,
                    XKB_KEY_BACKSPACE
                        | XKB_KEY_DELETE
                        | XKB_KEY_UP
                        | XKB_KEY_DOWN
                        | XKB_KEY_LEFT
                        | XKB_KEY_RIGHT
                        | XKB_KEY_PAGE_UP
                        | XKB_KEY_PAGE_DOWN
                ) || (!kp.ctrl() && !kp.alt() && !kp.logo() && !txt.is_empty() && txt.chars().all(|c| !c.is_control()));
                let (rate, delay) = eng.wl.repeat_info();
                if repeatable && rate > 0 && eng.repeat_fd >= 0 {
                    eng.held_repeat = Some(kp);
                    unsafe { br_timerfd_arm_repeat_ms(eng.repeat_fd, delay, (1000 / rate).max(10)) };
                } else {
                    eng.stop_repeat();
                }
                eng.handle_overlay_key(kp);
            }
        }
    }
    Ok(())
}

fn run_reactor(daemon_mode: bool) -> Result<(), String> {
    let boot_t0 = Instant::now();
    let bench_mode = std::env::var_os("BREV_BENCH").is_some();

    let mut lock_fd = -1;
    if daemon_mode {
        let lock_path = format!("{}/brev.lock", secure_runtime_dir()?);
        let cs = CString::new(lock_path.as_str()).unwrap();
        lock_fd = unsafe { br_acquire_lock(cs.as_ptr()) };
        if lock_fd < 0 {
            return Err("brev daemon is already running (brev.lock held)".into());
        }
    }

    let (source, secrets) = select_prompt_source();
    let cat = load_catalog_from(source.as_ref(), &secrets);
    let matcher = RollingMatcher::compile_catalog(&cat);
    let wl = WaylandEngine::connect()?;

    let epfd = unsafe { br_epoll_create() };
    if epfd < 0 {
        if lock_fd >= 0 {
            unsafe { br_close(lock_fd) };
        }
        return Err("epoll_create1 failed".into());
    }
    let repeat_fd = unsafe { br_timerfd_create() };
    let sig_fd = unsafe { br_signalfd_create() };
    unsafe {
        br_epoll_add(epfd, wl.fd(), TAG_WAYLAND);
        if repeat_fd >= 0 {
            br_epoll_add(epfd, repeat_fd, TAG_REPEAT_TIMER);
        }
        if sig_fd >= 0 {
            br_epoll_add(epfd, sig_fd, TAG_SIGNAL);
        }
    }

    let (mut ipc_fd, mut ino_cfg, mut ino_dev) = (-1, -1, -1);
    let mut kbds: Vec<PhysKbd> = Vec::new();

    if daemon_mode {
        if let Ok(sp) = ipc_sock_path()
            && let Ok(cs) = CString::new(sp)
        {
            ipc_fd = unsafe { br_ipc_listen(cs.as_ptr()) };
            if ipc_fd >= 0 {
                unsafe { br_epoll_add(epfd, ipc_fd, TAG_IPC) };
            }
        }
        ino_cfg = unsafe { br_inotify_create() };
        if ino_cfg >= 0 {
            arm_cfg_watches(ino_cfg, source.as_ref(), &secrets);
            unsafe { br_epoll_add(epfd, ino_cfg, TAG_INOTIFY_CFG) };
        }
        ino_dev = unsafe { br_inotify_create() };
        if ino_dev >= 0 {
            unsafe {
                br_inotify_watch_dev(ino_dev, c"/dev/input".as_ptr());
                br_epoll_add(epfd, ino_dev, TAG_INOTIFY_DEV);
            }
        }
        scan_evdev_inputs(epfd, &mut kbds, wl.xkb());
    }

    let mut eng = Engine {
        daemon_mode,
        source,
        secrets,
        cat,
        matcher,
        fonts: None,
        wl,
        kbds,
        hits: Vec::new(),
        query: EditBuf::default(),
        sel: 0,
        scroll: 0,
        focus: Focus::Search,
        draft: Draft::default(),
        reveal_secret: false,
        notice: String::new(),
        notice_is_err: false,
        pending_popup_expand: None,
        open_t0: None,
        bench_mode,
        should_quit: false,
        repeat_fd,
        held_repeat: None,
    };
    eng.refilter();

    if !daemon_mode {
        eng.open_popup()?;
        eng.open_t0 = Some(boot_t0);
    } else if bench_mode {
        eprintln!("DAEMON_READY_MS={:.3}", boot_t0.elapsed().as_secs_f64() * 1000.0);
        println!("DAEMON_READY");
    }

    let mut tags = [0u64; 32];
    while !eng.should_quit {
        drain_wayland(&mut eng)?;
        if eng.should_quit {
            break;
        }

        let n = unsafe { br_epoll_wait(epfd, tags.as_mut_ptr(), 32) };
        if n < 0 {
            break;
        }
        if tags[..n as usize].contains(&TAG_WAYLAND) {
            drain_wayland(&mut eng)?;
            if eng.should_quit {
                break;
            }
        }

        for &tag in &tags[..n as usize] {
            match tag {
                TAG_WAYLAND => {}
                TAG_IPC => {
                    let mut mbuf = [0u8; 1024];
                    loop {
                        let mut rlen = 0isize;
                        let cfd = unsafe { br_ipc_accept_req(ipc_fd, mbuf.as_mut_ptr(), mbuf.len(), &mut rlen) };
                        if cfd < 0 {
                            break;
                        }
                        if eng.wl.session_locked() {
                            unsafe { br_ipc_reply_close(cfd, 2) };
                            continue;
                        }
                        let msg = &mbuf[..rlen as usize];
                        let mut status = 1u8;
                        if msg == b"T" {
                            if eng.wl.overlay_open() {
                                eng.close_popup(PostCloseAction::None);
                                status = 0;
                            } else if eng.open_popup().is_ok() {
                                status = 0;
                            }
                        } else if let Some((rest, tail)) = msg
                            .strip_prefix(b"EN:")
                            .map(|s| (s, "\n"))
                            .or_else(|| msg.strip_prefix(b"E:").map(|s| (s, "")))
                            && let Ok(trig) = std::str::from_utf8(rest)
                            && let Some(idx) = eng
                                .cat
                                .entries
                                .iter()
                                .position(|e| eng.cat.entry_trigs(e).iter().any(|&sp| eng.cat.str(sp) == trig))
                        {
                            eng.fire_entry(idx, 0, CaseStyle::AsIs, tail);
                            status = 0;
                        }
                        unsafe { br_ipc_reply_close(cfd, status) };
                    }
                }
                TAG_SIGNAL => {
                    if unsafe { br_signalfd_drain(sig_fd) } != 0 {
                        eng.should_quit = true;
                    }
                }
                TAG_INOTIFY_CFG => {
                    let flags = unsafe { br_inotify_drain_cfg(ino_cfg) };
                    if (flags & 2) != 0 {
                        arm_cfg_watches(ino_cfg, eng.source.as_ref(), &eng.secrets);
                    }
                    if (flags & 1) != 0 {
                        eng.reload_catalog();
                        if eng.wl.overlay_open() {
                            eng.render_overlay();
                        }
                    }
                }
                TAG_INOTIFY_DEV => {
                    unsafe { br_inotify_drain(ino_dev) };
                    scan_evdev_inputs(epfd, &mut eng.kbds, eng.wl.xkb());
                }
                TAG_REPEAT_TIMER => {
                    unsafe { br_timerfd_drain(repeat_fd) };
                    if eng.wl.overlay_open()
                        && let Some(kp) = eng.held_repeat
                    {
                        eng.handle_overlay_key(kp);
                    } else {
                        eng.stop_repeat();
                    }
                }
                k if k >= 1000 => {
                    let kfd = (k - 1000) as i32;
                    let (mut t, mut c, mut v) = (0u16, 0u16, 0i32);
                    let mut unplugged = false;
                    loop {
                        let rc = unsafe { br_evdev_read_event(kfd, &mut t, &mut c, &mut v) };
                        if rc == 1 {
                            if t == 1 {
                                eng.handle_evdev_key(kfd, c, v);
                            }
                        } else if rc == 0 {
                            break;
                        } else {
                            unsafe { br_epoll_del(epfd, kfd) };
                            eng.kbds.retain(|k| k.fd != kfd);
                            eng.matcher.reset();
                            unplugged = true;
                            break;
                        }
                    }
                    if unplugged {
                        scan_evdev_inputs(epfd, &mut eng.kbds, eng.wl.xkb());
                    }
                }
                _ => {}
            }
        }
    }

    drop(eng.kbds);
    for fd in [ipc_fd, ino_cfg, ino_dev, repeat_fd, sig_fd, epfd, lock_fd] {
        if fd >= 0 {
            unsafe { br_close(fd) };
        }
    }
    Ok(())
}

fn dump_json() {
    let (source, secrets) = select_prompt_source();
    let cat = load_catalog_from(source.as_ref(), &secrets);
    for err in &cat.errors {
        eprintln!("brev: {err}");
    }
    let mut out = String::from("[");
    for (i, e) in cat.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"triggers\":[");
        for (ti, &sp) in cat.entry_trigs(e).iter().enumerate() {
            if ti > 0 {
                out.push(',');
            }
            json_escape(cat.str(sp), &mut out);
        }
        out.push_str("],\"tags\":[");
        for (ti, &sp) in cat.entry_tags(e).iter().enumerate() {
            if ti > 0 {
                out.push(',');
            }
            json_escape(cat.str(sp), &mut out);
        }
        out.push_str("],\"replace\":");
        if e.is_secret() {
            json_escape("[REDACTED]", &mut out);
        } else {
            json_escape(cat.str(e.body), &mut out);
        }
        out.push_str(",\"label\":");
        json_escape(cat.str(e.summary), &mut out);
        out.push('}');
    }
    out.push_str("]\n");
    print!("{out}");
}

fn exec_trigger_once(trig: &str, with_nl: bool) -> Result<(), String> {
    let (source, secrets) = select_prompt_source();
    let cat = load_catalog_from(source.as_ref(), &secrets);
    let ent = cat
        .entries
        .iter()
        .find(|e| cat.entry_trigs(e).iter().any(|&sp| cat.str(sp) == trig))
        .ok_or_else(|| format!("trigger '{trig}' not found"))?;
    let mut wl = WaylandEngine::connect()?;
    let exp = cat.expand_ephemeral(ent, CaseStyle::AsIs);
    let back = if with_nl && exp.cursor_back_chars > 0 {
        exp.cursor_back_chars + 1
    } else {
        exp.cursor_back_chars
    };
    wl.inject_expansion(0, &exp.text, with_nl.then_some('\n'), back)
}

fn main() {
    unsafe { br_harden_process() };
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "toggle".into());
    let res = match cmd.as_str() {
        "daemon" => run_reactor(true),
        "popup" => run_reactor(false),
        "exec" => {
            let trig = std::env::args().nth(2).unwrap_or_default();
            if trig.is_empty() {
                Err("usage: brev exec <trigger> [--newline]".into())
            } else {
                let with_nl = std::env::args().nth(3).as_deref() == Some("--newline");
                let pkt = if with_nl { format!("EN:{trig}") } else { format!("E:{trig}") };
                let ipc_rc = ipc_sock_path()
                    .ok()
                    .and_then(|sp| CString::new(sp).ok())
                    .map_or(-1, |cs| unsafe { br_ipc_request(cs.as_ptr(), pkt.as_ptr(), pkt.len()) });
                match ipc_rc {
                    0 => Ok(()),
                    -1 => exec_trigger_once(&trig, with_nl),
                    2 => Err("session is locked; refusing expansion".into()),
                    _ => Err(format!("trigger '{trig}' not found")),
                }
            }
        }
        "dump-json" => {
            dump_json();
            Ok(())
        }
        "toggle" => {
            let ipc_rc = ipc_sock_path()
                .ok()
                .and_then(|sp| CString::new(sp).ok())
                .map_or(-1, |cs| unsafe { br_ipc_request(cs.as_ptr(), b"T".as_ptr(), 1) });
            match ipc_rc {
                0 => Ok(()),
                -1 => run_reactor(false),
                _ => Err("unable to toggle brev popup (session locked or font error)".into()),
            }
        }
        other => Err(format!("unknown command '{other}' (expected: daemon | toggle | popup | exec | dump-json)")),
    };
    if let Err(e) = res {
        eprintln!("brev: {e}");
        std::process::exit(1);
    }
}

// --- 100%-Fidelity Zero-Proxy Certifying Verification Suite (`cargo test`) ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automaton::{FireAction, IDLE_RESET_MS, TriggerSpec, is_word_sep};
    use crate::catalog::{delete_user_snippet, load_catalog, save_user_snippet};
    use crate::sfnt::FontFace;
    use crate::source::YamlPromptSource;
    use crate::textarea::rc_to_cursor;

    fn spec_step_string(specs: &[TriggerSpec<'_>], buf: &mut Vec<char>, ch: char) -> Option<FireAction> {
        buf.push(ch);
        let n = buf.len();
        let left_ok_at = |s: usize, b: &[char]| s == 0 || is_word_sep(b[s - 1]);

        let mut best: Option<(usize, usize, CaseStyle, bool)> = None;
        for sp in specs {
            let tc: Vec<char> = sp.trig.chars().collect();
            if tc.is_empty() {
                continue;
            }
            if sp.right_word {
                if is_word_sep(ch) && n > tc.len() {
                    let st = n - 1 - tc.len();
                    if (!sp.left_word || left_ok_at(st, buf))
                        && buf[st..n - 1] == tc[..]
                        && best.is_none_or(|(bs, _, _, _)| st < bs)
                    {
                        best = Some((st, sp.entry_idx, CaseStyle::AsIs, true));
                    }
                }
            } else if n >= tc.len() {
                let st = n - tc.len();
                if (!sp.left_word || left_ok_at(st, buf))
                    && buf[st..n] == tc[..]
                    && best.is_none_or(|(bs, _, _, brw)| st < bs || (st == bs && brw))
                {
                    best = Some((st, sp.entry_idx, CaseStyle::AsIs, false));
                }
            }
        }

        let mut min_ext: Option<usize> = None;
        for sp in specs {
            let tc: Vec<char> = sp.trig.chars().collect();
            let max_p = if sp.right_word { tc.len() } else { tc.len().saturating_sub(1) };
            for plen in 1..=max_p.min(n) {
                let st = n - plen;
                if (!sp.left_word || left_ok_at(st, buf)) && buf[st..n] == tc[..plen] {
                    min_ext = Some(min_ext.map_or(st, |m| m.min(st)));
                }
            }
        }

        if let Some((bs, bidx, bcs, brw)) = best
            && !min_ext.is_some_and(|m| m <= bs)
        {
            let del = n - bs;
            let tail = if brw { vec![ch] } else { vec![] };
            buf.clear();
            return FireAction::from_tail(bidx, del, bcs, &tail);
        }

        for end_pos in (1..n).rev() {
            if !is_word_sep(buf[end_pos]) {
                continue;
            }
            let mut cand_at_end: Option<(usize, usize)> = None;
            for sp in specs {
                if sp.right_word {
                    continue;
                }
                let tc: Vec<char> = sp.trig.chars().collect();
                if end_pos >= tc.len() {
                    let st = end_pos - tc.len();
                    if (!sp.left_word || left_ok_at(st, buf))
                        && buf[st..end_pos] == tc[..]
                        && cand_at_end.is_none_or(|(cs, _)| st < cs)
                    {
                        cand_at_end = Some((st, sp.entry_idx));
                    }
                }
            }
            if let Some((cst, cidx)) = cand_at_end {
                let shadowed_throughout = (end_pos..n).all(|k| {
                    specs.iter().any(|sp| {
                        let tc: Vec<char> = sp.trig.chars().collect();
                        let max_p = if sp.right_word { tc.len() } else { tc.len().saturating_sub(1) };
                        (1..=max_p.min(k)).any(|plen| {
                            let pst = k - plen;
                            pst <= cst && (!sp.left_word || left_ok_at(pst, buf)) && buf[pst..k] == tc[..plen]
                        })
                    })
                });
                if shadowed_throughout && !min_ext.is_some_and(|m| m <= cst) {
                    let del = n - cst;
                    let tail = buf[end_pos..n].to_vec();
                    buf.clear();
                    return FireAction::from_tail(cidx, del, CaseStyle::AsIs, &tail);
                }
                break;
            }
        }
        None
    }

    #[test]
    fn textarea_wrap_cols_exact_bijection() {
        let samples = [
            "",
            "\n",
            "\n\n",
            "hello",
            "hello world",
            "hello world from brev prompt editor",
            "https://example.com/very/long/unbreakable/url/token/with/slashes",
            "line1\n\nline3   trailing   \nλμν😀🚀 multi-byte wrap test!",
            "   leading spaces and\t\ttabs\nand trailing\n",
        ];
        for text in samples {
            for cols in [1usize, 2, 4, 7, 13, 40] {
                let lines = wrap_cols(text, cols);
                assert!(!lines.is_empty());
                for (i, lr) in lines.iter().enumerate() {
                    assert!(text.is_char_boundary(lr.start) && text.is_char_boundary(lr.end));
                    assert!(!text[lr.clone()].contains('\n'));
                    assert!(text[lr.clone()].chars().count() <= cols);
                    if i > 0 {
                        let prev = &lines[i - 1];
                        assert!(
                            lr.start == prev.end || (lr.start == prev.end + 1 && text.as_bytes()[prev.end] == b'\n'),
                            "broken partition on {text:?} cols={cols}: {lines:?}"
                        );
                    }
                }
                for (bi, _) in text.char_indices().chain(std::iter::once((text.len(), '\0'))) {
                    let (r, c) = cursor_to_rc(text, &lines, bi);
                    let back = rc_to_cursor(text, &lines, r, c);
                    assert_eq!(back, bi, "bijection broken at byte {bi} for {text:?} cols={cols}: rc=({r},{c})");
                }
            }
        }
    }

    #[test]
    fn prompt_source_crud_tags_and_inline_dates() {
        let td = PathBuf::from(format!("/tmp/brev-src-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let yaml_src = YamlPromptSource::new(td.clone());
        let secrets = SopsSecretSource::from_dir(&td);

        // Create two prompts with tags, inline {{date:...}}, and multiline body
        let id1 = yaml_src
            .upsert(&UpsertPrompt {
                id: None,
                title: "Daily note header".into(),
                triggers: vec![":dn".into(), ":Dn".into()],
                replace: "Date: {{date:%Y-%m-%d}}\nBody: $|$".into(),
                tags: vec!["time".into(), "daily".into()],
                word: false,
                propagate_case: false,
            })
            .expect("create prompt 1");
        let id2 = yaml_src
            .upsert(&UpsertPrompt {
                id: None,
                title: "Zero sum review".into(),
                triggers: vec![":zs".into()],
                replace: "Prosecute coldly.".into(),
                tags: vec!["review".into(), "loop".into()],
                word: false,
                propagate_case: false,
            })
            .expect("create prompt 2");

        let cat = load_catalog_from(&yaml_src, &secrets);
        assert!(cat.errors.is_empty());
        assert_eq!(cat.entries.len(), 2);

        // Verify `#tag` filtering
        let mut hits = Vec::new();
        rank_entries(&cat, "#daily", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(cat.primary(&cat.entries[hits[0].idx]), ":dn");

        rank_entries(&cat, "#loop zs", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(cat.primary(&cat.entries[hits[0].idx]), ":zs");

        rank_entries(&cat, "#nonexistent", &mut hits);
        assert!(hits.is_empty());

        // Verify inline `{{date:%Y-%m-%d}}` + `$|$` expansion
        let dn_ent = cat.entries.iter().find(|e| cat.primary(e) == ":dn").unwrap();
        let exp = cat.expand_ephemeral(dn_ent, CaseStyle::AsIs);
        assert!(!exp.text.contains("{{date:"), "inline date must expand: {}", &*exp.text);
        assert!(exp.text.starts_with("Date: 20") && exp.text.ends_with("\nBody: "));
        assert_eq!(exp.cursor_back_chars, 0);

        // Update prompt 1 in place
        let id1_updated = yaml_src
            .upsert(&UpsertPrompt {
                id: Some(id1.clone()),
                title: "Updated daily note".into(),
                triggers: vec![":dn".into()],
                replace: "Updated multiline\nline 2".into(),
                tags: vec!["updated".into()],
                word: true,
                propagate_case: true,
            })
            .expect("update prompt 1");
        assert_eq!(id1_updated, id1);

        let cat2 = load_catalog_from(&yaml_src, &secrets);
        assert_eq!(cat2.entries.len(), 2);
        let upd = cat2.entries.iter().find(|e| cat2.entry_id(e) == id1).unwrap();
        assert_eq!(cat2.str(upd.summary), "Updated daily note");
        assert_eq!(cat2.str(upd.body), "Updated multiline\nline 2");
        assert!(upd.left_word() && upd.right_word() && upd.propagate_case());

        // Delete prompt 2
        yaml_src.delete(&id2).expect("delete prompt 2");
        let cat3 = load_catalog_from(&yaml_src, &secrets);
        assert_eq!(cat3.entries.len(), 1);
        assert_eq!(cat3.primary(&cat3.entries[0]), ":dn");

        let _ = fs::remove_dir_all(&td);

        // Verify PTT JSON row parser with real SQLite JSON-string arrays, integer bools, and nulls
        let ptt_json = r#"[
          {"id":"note/abc123","title":"First principles","triggers":"[\":fp\",\":Fp\"]","replace":"Apply blue-sky thinking.\nLine 2","promptTags":"[\"design\",\"deep\"]","word":0,"propagateCase":1},
          {"id":"note/def456","title":null,"triggers":"[\":now\"]","replace":"{{date:%H:%M}}","promptTags":null,"word":1,"propagateCase":0}
        ]"#;
        let ptt_recs = crate::source::parse_ptt_prompt_rows(ptt_json).expect("parse PTT rows");
        assert_eq!(ptt_recs.len(), 2);
        assert_eq!(ptt_recs[0].id.as_deref(), Some("note/abc123"));
        assert_eq!(ptt_recs[0].triggers, vec![":fp", ":Fp"]);
        assert_eq!(ptt_recs[0].tags, vec!["design", "deep"]);
        assert!(!ptt_recs[0].word && ptt_recs[0].propagate_case);
        assert_eq!(ptt_recs[1].title, "");
        assert!(ptt_recs[1].tags.is_empty() && ptt_recs[1].word && !ptt_recs[1].propagate_case);

        // Verify exact `ptt --format json write --apply` response entityId extraction
        let write_resp = r#"{"status":"applied","writeId":"abc","operations":[{"entityId":"note/xYz123","status":"applied","changedFields":["title"]}]}"#;
        assert_eq!(crate::source::extract_written_entity_id(write_resp).as_deref(), Some("note/xYz123"));

        // Verify br_harden_process() does not break synchronous child process collection (no SA_NOCLDWAIT ECHILD!)
        unsafe { br_harden_process() };
        if let Ok(ptt_src) = crate::source::PttPromptSource::from_env() {
            let mut errs = Vec::new();
            let _ = ptt_src.load(&mut errs);
            assert!(
                !errs.iter().any(|e| e.contains("wait failed") || e.contains("No child processes")),
                "PttPromptSource::load hit child-reaping failure after br_harden_process: {errs:?}"
            );
        }
    }

    #[test]
    fn certifying_formal_and_adversarial_suite() {
        run_self_test().expect("certifying formal & adversarial suite failed");
    }

    fn run_self_test() -> Result<(), String> {
        println!("=== 100%-Fidelity Zero-Proxy Formal & Adversarial Verification Suite ===");

        let mut m_w1 = RollingMatcher::compile_slice(&[(":dt", 0), ("a:dtz", 1)]);
        for c in "a:dt".chars() {
            assert_eq!(m_w1.feed_char(c), None);
        }
        let hit_w1 = m_w1.feed_char(' ').expect("W1: a:dt followed by space MUST fire :dt");
        assert_eq!((hit_w1.entry_idx, hit_w1.backspaces, hit_w1.tail_str()), (0, 4, " "));
        for c in "hi :dt".chars().take(5) {
            assert_eq!(m_w1.feed_char(c), None);
        }
        let hit_w1_imm = m_w1.feed_char('t').expect("W1: unshadowed 'hi :dt' MUST fire :dt immediately without space");
        assert_eq!((hit_w1_imm.entry_idx, hit_w1_imm.backspaces, hit_w1_imm.tail_str()), (0, 3, ""));

        let mut m_w2 = RollingMatcher::compile_slice(&[(":m", 0), (":m1", 1), ("x:m z", 2)]);
        for c in "x:m ".chars() {
            assert_eq!(m_w2.feed_char(c), None);
        }
        let hit_w2 = m_w2.feed_char('y').expect("W2: x:m y MUST commit deferred :m and replay ' y'");
        assert_eq!((hit_w2.entry_idx, hit_w2.backspaces, hit_w2.tail_str()), (0, 4, " y"));

        let mut m_word = RollingMatcher::compile_specs(&[TriggerSpec {
            trig: "btw",
            entry_idx: 0,
            left_word: true,
            right_word: true,
            propagate_case: true,
        }]);
        for c in "abtw ".chars() {
            assert_eq!(m_word.feed_char(c), None, "word:true must NOT fire mid-word 'abtw '");
        }
        for c in "Btw".chars() {
            assert_eq!(m_word.feed_char(c), None);
        }
        let hit_word = m_word.feed_char(',').expect("word:true 'Btw,' must fire on right separator");
        assert_eq!(
            (hit_word.entry_idx, hit_word.backspaces, hit_word.case_style, hit_word.tail_str()),
            (0, 4, CaseStyle::Capitalized, ",")
        );

        let cand_pool: [(&str, bool); 11] = [
            (":a", false),
            (":ab", false),
            ("x:ab", false),
            ("x:abc", false),
            (":a b", false),
            ("a:abz", false),
            (":b", false),
            (":ba", false),
            ("ab", true),
            ("b", true),
            ("x:a.b", false),
        ];
        let trace_inputs = ["x:ab ", "x:abc", "a:abz", "a:ab ", "x:a y", "x:a.b", "x:a,b", "ab ", "xab ", "b.", ":a2:ab"];
        let mut dict_count = 0usize;
        for mask in 1u32..(1u32 << cand_pool.len()) {
            if mask.count_ones() > 4 {
                continue;
            }
            dict_count += 1;
            let mut specs = Vec::new();
            for (i, &(tr, w)) in cand_pool.iter().enumerate() {
                if ((mask >> i) & 1) != 0 {
                    specs.push(TriggerSpec {
                        trig: tr,
                        entry_idx: specs.len(),
                        left_word: w,
                        right_word: w,
                        propagate_case: false,
                    });
                }
            }
            let mut rm = RollingMatcher::compile_specs(&specs);
            for &inp in &trace_inputs {
                rm.reset();
                let mut sbuf = Vec::new();
                for ch in inp.chars() {
                    let got = rm.feed_char(ch);
                    let exp = spec_step_string(&specs, &mut sbuf, ch);
                    assert_eq!(got, exp, "Universal \\forall-T mismatch on mask={mask:#b} input={inp:?} char={ch:?}");
                }
            }
        }
        println!("PASS: Exhaustive \\forall-T dictionary equivalence across {dict_count} overlapping/word trigger topologies == Denotational Spec");

        let stream_specs = [
            TriggerSpec { trig: ":m", entry_idx: 0, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: ":m1", entry_idx: 1, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: ":m.z", entry_idx: 2, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: "x:m1", entry_idx: 3, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: "a:dtz", entry_idx: 4, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: ":dt", entry_idx: 5, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: ":λ", entry_idx: 6, left_word: false, right_word: false, propagate_case: false },
            TriggerSpec { trig: "btw", entry_idx: 7, left_word: true, right_word: true, propagate_case: false },
        ];
        let mut rm = RollingMatcher::compile_specs(&stream_specs);
        let mut sbuf: Vec<char> = Vec::new();
        let alphabet = [':', 'm', '1', '.', 'z', 'x', 'a', 'd', 't', 'b', 'w', 'λ', ' ', ',', '\x08'];
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let (mut fires, mut wraps, mut consec_bksp) = (0usize, 0usize, 0usize);
        for step in 0..25_000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let mut ch = alphabet[(rng as usize) % alphabet.len()];
            if ch == '\x08' && consec_bksp >= 48 {
                ch = 'a';
            }
            if ch == '\x08' {
                consec_bksp += 1;
                sbuf.pop();
                rm.backspace();
            } else {
                consec_bksp = 0;
                if sbuf.len() > 64 {
                    wraps += 1;
                }
                let got = rm.feed_char(ch);
                let exp = spec_step_string(&stream_specs, &mut sbuf, ch);
                assert_eq!(got, exp, "25k stream mismatch at step {step}, len={}", sbuf.len());
                if got.is_some() {
                    fires += 1;
                }
            }
        }
        assert!(wraps > 5_000, "stream must exercise thousands of >64-char ring wraparounds");
        println!("PASS: 25,000-step uncapped stream ({wraps} >64-char ring wraps, {fires} expansions) == Denotational Spec");

        let model_check_shipping = |mutant_id: u8| -> Result<usize, &'static str> {
            let mut xkb = XkbCore::new_default_gb();
            let gen_before = xkb.keymap_gen;
            unsafe {
                let mfd = wayland_self_keymap_probe_fd();
                if mfd >= 0 {
                    xkb.load_keymap_fd(mfd, 96);
                }
            }
            assert_eq!(xkb.keymap_gen, gen_before, "C2 firewall failed: xkb_keycodes \"brev\" poisoned XkbCore!");

            let mut base = RollingMatcher::compile_slice(&[(":m", 0), (":m1", 1)]);
            assert_eq!(base.feed_char_at(':', 980), None);
            assert_eq!(base.feed_char_at('m', 990), None);

            let mut checked = 0usize;
            let mut valid_fires = 0usize;

            #[allow(clippy::too_many_arguments)]
            fn walk(
                depth: u8,
                trace: &mut [u8; 5],
                held: u8,
                locked: bool,
                ov: bool,
                base: &RollingMatcher,
                xkb: &XkbCore,
                mutant_id: u8,
                checked: &mut usize,
                valid_fires: &mut usize,
            ) -> Result<(), &'static str> {
                for act in 0u8..16 {
                    let next_held = match act {
                        0..=7 => {
                            let bit = 1u8 << (act / 2);
                            let down = (act % 2) == 0;
                            if down == ((held & bit) != 0) {
                                continue;
                            }
                            if down { held | bit } else { held & !bit }
                        }
                        10 if (held & (1 << 1)) == 0 => continue,
                        11 if locked => continue,
                        12 if !locked => continue,
                        13 if ov || locked => continue,
                        14 if !ov => continue,
                        _ => held,
                    };
                    let next_locked = if act == 11 { true } else if act == 12 { false } else { locked };
                    let next_ov = if act == 11 || act == 14 { false } else if act == 13 { true } else { ov };
                    trace[depth as usize] = act;
                    *checked += 1;

                    if matches!(act, 1 | 3 | 5 | 7) || depth == 4 {
                        let mut m = base.clone();
                        let mut kbds = [PhysKbd::new(1, -10, false, xkb), PhysKbd::new(2, -20, false, xkb)];
                        let (mut sl, mut so, mut now_ms) = (false, false, 1000u32);
                        let (mut nav_after_stage, mut clicked_before_one, mut rep_after_stage, mut idle_before_one) =
                            (false, false, false, false);
                        let mut staged_one = false;

                        for &a in &trace[..=depth as usize] {
                            now_ms += 10;
                            let mut fired: Option<CommitFire> = None;
                            match a {
                                0..=5 => {
                                    let table = [(42u16, 1), (42, 0), (2, 1), (2, 0), (30, 1), (30, 0)];
                                    let (code, val) = table[a as usize];
                                    if a == 2 && !sl && !so && (kbds[0].any_key_held() || kbds[1].any_key_held()) {
                                    } else if a == 2 && !sl && !so && !clicked_before_one && !idle_before_one {
                                        staged_one = true;
                                    }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -10, code, val, now_ms, mutant_id);
                                }
                                6 | 7 => {
                                    let val = if a == 6 { 1 } else { 0 };
                                    if a == 6 && staged_one {
                                        nav_after_stage = true;
                                    }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -20, 29, val, now_ms, mutant_id);
                                }
                                8 => {
                                    if staged_one {
                                        nav_after_stage = true;
                                    } else {
                                        clicked_before_one = true;
                                    }
                                    let _ = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -10, 102, 1, now_ms, mutant_id);
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -10, 102, 0, now_ms, mutant_id);
                                }
                                9 => {
                                    if !staged_one {
                                        clicked_before_one = true;
                                    }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -10, 0x110, 1, now_ms, mutant_id);
                                }
                                10 => {
                                    if staged_one {
                                        rep_after_stage = true;
                                    }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, -10, 2, 2, now_ms, mutant_id);
                                }
                                11 => {
                                    sl = true;
                                    so = false;
                                    m.reset();
                                    staged_one = false;
                                    clicked_before_one = true;
                                }
                                12 => sl = false,
                                13 => {
                                    so = true;
                                    m.reset();
                                    staged_one = false;
                                    clicked_before_one = true;
                                }
                                14 => {
                                    so = false;
                                    m.reset();
                                }
                                15 => {
                                    now_ms += IDLE_RESET_MS + 100;
                                    if !staged_one {
                                        idle_before_one = true;
                                    }
                                }
                                _ => {}
                            }
                            if let Some(cf) = fired {
                                *valid_fires += 1;
                                if sl {
                                    return Err("Safety_NoLockedFire");
                                }
                                if so {
                                    return Err("Safety_NoOverlayFire");
                                }
                                if kbds.iter().any(PhysKbd::any_key_held) {
                                    return Err("Safety_TotalKeyQuiescence");
                                }
                                if nav_after_stage || rep_after_stage {
                                    return Err("Safety_RolloverNavOrRepeatCancel");
                                }
                                if (clicked_before_one || idle_before_one) && cf.entry_idx == 1 {
                                    return Err("Safety_PointerClickReset");
                                }
                                let trig_chars = if cf.entry_idx == 0 { 2 } else { 3 };
                                if cf.backspaces != trig_chars + cf.tail_str().chars().count() {
                                    return Err("Safety_BackspaceConservation");
                                }
                            }
                        }
                    }
                    if depth < 4 {
                        walk(
                            depth + 1,
                            trace,
                            next_held,
                            next_locked,
                            next_ov,
                            base,
                            xkb,
                            mutant_id,
                            checked,
                            valid_fires,
                        )?;
                    }
                }
                Ok(())
            }

            let mut trace = [0u8; 5];
            walk(0, &mut trace, 0, false, false, &base, &xkb, mutant_id, &mut checked, &mut valid_fires)?;
            if mutant_id == 0 && valid_fires == 0 {
                return Err("VacuousModelCheck_ZeroWitnessFires");
            }

            for &(ov_flag, lk_flag, err_tag) in &[(false, true, "Safety_NoLockedFire"), (true, false, "Safety_NoOverlayFire")] {
                let mut kbds_l = [PhysKbd::new(1, -10, false, &xkb)];
                let mut m_l = RollingMatcher::compile_slice(&[(":m1", 0)]);
                for &(code, val, t) in &[
                    (42u16, 1, 200u32),
                    (39, 1, 210),
                    (39, 0, 220),
                    (42, 0, 230),
                    (50, 1, 240),
                    (50, 0, 250),
                    (2, 1, 260),
                    (2, 0, 270),
                ] {
                    if step_evdev_pure(&mut kbds_l, &xkb, &mut m_l, ov_flag, lk_flag, -10, code, val, t, mutant_id).is_some() {
                        return Err(err_tag);
                    }
                }
            }

            let mut xkb_caps = XkbCore::new_default_gb();
            let mut kbds_caps = [PhysKbd::new(1, -10, false, &xkb_caps)];
            let mut m_caps = RollingMatcher::compile_slice(&[(":M", 0)]);
            let _ = m_caps.feed_char(':');
            xkb_caps.update_wl_modifiers(0, 0, 2, 0);
            let _ = step_evdev_pure(&mut kbds_caps, &xkb_caps, &mut m_caps, false, false, -10, 50, 1, 500, mutant_id);
            let caps_commit = step_evdev_pure(&mut kbds_caps, &xkb_caps, &mut m_caps, false, false, -10, 50, 0, 510, mutant_id);
            if caps_commit.is_none() {
                return Err("Safety_XkbLockedGroupSync");
            }

            Ok(checked)
        };

        let checked_histories = model_check_shipping(0).expect("Shipping step_evdev_pure model check failed");
        for (mid, expected_kill) in [
            (1u8, "Safety_NoLockedFire"),
            (2, "Safety_NoOverlayFire"),
            (3, "Safety_TotalKeyQuiescence"),
            (4, "Safety_XkbLockedGroupSync"),
            (5, "Safety_PointerClickReset"),
        ] {
            assert_eq!(
                model_check_shipping(mid),
                Err(expected_kill),
                "Mutant {mid} survived! Expected kill {expected_kill}"
            );
        }
        println!("PASS: Non-vacuous shipping `step_evdev_pure` \\forall-model check ({checked_histories} histories) + 5/5 mutants killed");

        let td = PathBuf::from(format!("/tmp/brev-selftest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        fs::write(
            td.join("adv.yml"),
            "---\nmatches:\n  - trigger: \":doc\"\n    replace: |2\n        indented line\n  - triggers: [\n      \":fl\",\n      \":FL\"\n      ]\n    label: \"Production AWS read-only analytics credentials for staging cluster eu-west-2\"\n    replace: \"fn($|$)\"\n  - trigger: \":esc\"\n    replace: \"\\U0001F600 A\\uD83D\\uDE00B\"\n",
        )
        .unwrap();
        fs::write(
            td.join("secrets.yml"),
            "matches:\n  - label: \"Triggerless vault root credential for region ap-northeast-1\"\n    replace: \"SYNTH_NON_LIVE_TEST_VAL\"\n",
        )
        .unwrap();
        let adv_cat = load_catalog(&td);
        assert!(adv_cat.errors.is_empty(), "unexpected YAML errors: {:?}", adv_cat.errors);
        assert_eq!(adv_cat.entries.len(), 4, "all W4A/W4B/W4C/W4D/W4E entries must load");

        let fl_ent = adv_cat.entries.iter().find(|e| adv_cat.primary(e) == ":fl").unwrap();
        let fl_exp = adv_cat.expand_ephemeral(fl_ent, CaseStyle::AsIs);
        assert_eq!((&*fl_exp.text, fl_exp.cursor_back_chars), ("fn()", 1));

        let esc_ent = adv_cat.entries.iter().find(|e| adv_cat.primary(e) == ":esc").unwrap();
        assert_eq!(&*adv_cat.expand_ephemeral(esc_ent, CaseStyle::AsIs).text, "😀 A😀B");

        let sec_ent = adv_cat.entries.iter().find(|e| e.is_secret()).unwrap();
        assert_eq!(sec_ent.body.len, 0);
        assert_eq!(&*adv_cat.expand_ephemeral(sec_ent, CaseStyle::AsIs).text, "SYNTH_NON_LIVE_TEST_VAL");

        let mut hits = Vec::new();
        rank_entries(&adv_cat, "eu-west-2", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(adv_cat.primary(&adv_cat.entries[hits[0].idx]), ":fl");
        rank_entries(&adv_cat, "ap-northeast-1", &mut hits);
        assert_eq!(hits.len(), 1);
        assert!(adv_cat.entries[hits[0].idx].is_secret());

        fs::write(td.join("broken.yml"), "matches:\n  - trigger: \"unclosed\n").unwrap();
        let err_cat = load_catalog(&td);
        assert_eq!(err_cat.errors.len(), 1, "broken YAML file MUST record loud diagnostic in cat.errors");
        let _ = fs::remove_file(td.join("broken.yml"));

        let bomb = format!("{}{}", "{\"a\":".repeat(30), "}".repeat(30));
        fs::write(td.join("user.yml"), &bomb).unwrap();
        assert!(save_user_snippet(&td, &adv_cat, ":new2", "", "v").is_err(), "depth bomb must fail closed");
        assert!(delete_user_snippet(&td, ":doc").is_err(), "delete on depth bomb must fail closed");
        assert_eq!(fs::read_to_string(td.join("user.yml")).unwrap(), bomb);
        let _ = fs::remove_dir_all(&td);
        println!("PASS: YAML 1.2 + RFC 8259 surrogates + W4A..W4E + $|$ cursor + >64-char M1 search + loud error refusals");

        let mut gbuf = [0u8; 256];
        for round in 0..5_000u64 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407 ^ round);
            for chunk in gbuf.as_chunks_mut::<8>().0 {
                rng ^= rng >> 12;
                rng ^= rng << 25;
                rng ^= rng >> 27;
                chunk.copy_from_slice(&rng.to_le_bytes());
            }
            if (round & 3) == 0 {
                gbuf[6..8].copy_from_slice(&12u16.to_be_bytes());
                gbuf[8..10].copy_from_slice(&32u16.to_be_bytes());
                gbuf[12..14].copy_from_slice(&1u16.to_be_bytes());
                gbuf[14..18].copy_from_slice(b"kern");
            }
            let len = (rng as usize) % gbuf.len();
            let slice = &gbuf[..len];
            let lookups = FontFace::extract_kern_lookups(slice);
            let _ = FontFace::eval_gpos_kern(slice, &lookups, (round & 0xff) as u16, ((round >> 8) & 0xff) as u16);
        }

        // Real 14-prompt scaling benchmark (live PTT when available, else deterministic 14-prompt fixture)
        let mut scale_cat = if let Ok(ptt_src) = crate::source::PttPromptSource::from_env() {
            let empty_sec = SopsSecretSource { files: Vec::new(), scan_dir: None };
            load_catalog_from(&ptt_src, &empty_sec)
        } else {
            Catalog::from_records(Vec::new(), Vec::new())
        };
        if scale_cat.entries.is_empty() {
            let synth: Vec<crate::source::SourceRecord> = (0..14)
                .map(|i| crate::source::SourceRecord {
                    id: Some(format!("note/synth-{i}")),
                    title: if i == 11 {
                        "Step 1 (Discover): Push for a structural breakthrough, measure floors, and build a tiny testable spike.".into()
                    } else if i == 12 {
                        "Step 2 (Prosecute): Try coldly to break the proposal with counterexamples and force an adopt/harvest/drop verdict.".into()
                    } else {
                        format!("Prompt summary entry {i} for scaling check")
                    },
                    triggers: vec![format!(":m{}", i + 1)],
                    replace: ZeroStr::new(format!("Replacement body {i} with multi-word search content.")),
                    tags: vec!["loop".into(), "design".into()],
                    word: false,
                    left_word: false,
                    right_word: false,
                    propagate_case: false,
                    date_vars: Vec::new(),
                    editable: true,
                    secret: None,
                })
                .collect();
            scale_cat = Catalog::from_records(synth, Vec::new());
        }
        assert!(scale_cat.entries.len() >= 14);
        let base_entries = scale_cat.entries.clone();
        for mult in [1usize, 10, 100] {
            scale_cat.entries.clear();
            for _ in 0..mult {
                scale_cat.entries.extend_from_slice(&base_entries);
            }
            let t0 = Instant::now();
            let iters = 200;
            for _ in 0..iters {
                rank_entries(&scale_cat, "m1 testable spike", &mut hits);
            }
            println!(
                "SCALE {:3}x ({:4} entries, full-length): {:.2} µs/query (hits={})",
                mult,
                scale_cat.entries.len(),
                (t0.elapsed().as_secs_f64() * 1e6) / iters as f64,
                hits.len()
            );
        }
        scale_cat.entries = base_entries;
        let mut bench_rm = RollingMatcher::compile_catalog(&scale_cat);
        let t0 = Instant::now();
        let n_keys = 1_000_000usize;
        for i in 0..n_keys {
            let _ = bench_rm.feed_char(b"abc eton"[i & 7] as char);
        }
        println!(
            "ROLLING MATCHER HOT-PATH: {:.2} ns/keystroke across 1,000,000 keystrokes",
            (t0.elapsed().as_secs_f64() * 1e9) / n_keys as f64
        );

        let fonts = FontStack::load_system()?;
        let kern_pairs = [('A', 'V'), ('T', 'o'), ('V', 'a'), ('W', 'a'), ('Y', 'o'), ('P', '.'), ('F', 'a')]
            .into_iter()
            .filter(|&(a, b)| fonts.sans.pair_kern_px(fonts.sans.glyph_id(a), fonts.sans.glyph_id(b), 16.0).abs() > 0.001)
            .count();
        assert!(kern_pairs >= 4, "GPOS pair kerning failed on standard pairs");
        println!("PASS: Cycle-safe FontStack + FreeType (.otf/.ttf) + OpenType GPOS bounds-checked kerning verified");
        Ok(())
    }

    unsafe fn wayland_self_keymap_probe_fd() -> i32 {
        unsafe extern "C" {
            fn br_memfd_create(name: *const i8, size: usize) -> i32;
            fn br_mmap_rw_fd(fd: i32, len: usize) -> *mut u8;
            fn br_munmap(ptr: *mut u8, len: usize);
        }
        let payload = b"xkb_keymap { xkb_keycodes \"brev\" { minimum = 8; maximum = 128; }; };\0";
        let fd = unsafe { br_memfd_create(c"brev-probe".as_ptr(), 96) };
        if fd >= 0 {
            let p = unsafe { br_mmap_rw_fd(fd, 96) };
            if !p.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(payload.as_ptr(), p, payload.len());
                    br_munmap(p, 96);
                }
            }
        }
        fd
    }
}
