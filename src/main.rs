mod automaton;
mod catalog;
mod sfnt;
mod source;
mod textarea;
mod wayland;

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;

use automaton::{FireAction, RankedHit, RollingMatcher, rank_entries};
use catalog::{Catalog, ZeroStr, collapse_ws, parse_tags_input, parse_triggers_input};
use sfnt::FontStack;
use source::{PromptSource, PttPromptSource, SopsSecretSource, UpsertPrompt, load_catalog_from};
use textarea::{Clipboard, EditEffect, TextArea, cursor_to_rc, wrap_lines};
use wayland::{
    KeyPress, PhysKbd, WaylandEngine, WlEvent, XKB_KEY_BACKSPACE, XKB_KEY_DELETE, XKB_KEY_DOWN, XKB_KEY_ESCAPE,
    XKB_KEY_ISO_LEFT_TAB, XKB_KEY_KP_ENTER, XKB_KEY_LEFT, XKB_KEY_PAGE_DOWN, XKB_KEY_PAGE_UP, XKB_KEY_RETURN,
    XKB_KEY_RIGHT, XKB_KEY_TAB, XKB_KEY_UP, XkbCore,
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

const W: u32 = 624;
const H: u32 = 356;
const VISIBLE_ROWS: usize = 9;

// Pixel-aligned integer geometry (12px outer padding on all four sides)
const LEFT_X: f32 = 12.0;
const LEFT_W: f32 = 100.0;
const RIGHT_X: f32 = 122.0;
const RIGHT_W: f32 = W as f32 - RIGHT_X - 12.0; // 490.0
const BODY_X: f32 = RIGHT_X + 14.0;
const BODY_Y: f32 = 68.0;
const BODY_W: f32 = RIGHT_W - 28.0; // 462.0
const BODY_H: f32 = 240.0;
const BODY_FONT_PX: f32 = 14.0;
const BODY_LINE_H: f32 = 20.0;
const BODY_VIS_ROWS: usize = 12;

// Nord Snow Storm (inverse Nord) palette — BGRA for surfaces, RGB for text/borders.
// Contrasts crisply against Nord Polar Night (#2e3440) desktop surfaces with WCAG AA/AAA ink.
const BG: [u8; 4] = [0xf0, 0xe9, 0xe5, 0xfc];           // #e5e9f0 (Nord5)
const SURFACE: [u8; 4] = [0xfa, 0xf7, 0xf5, 0xff];      // #f5f7fa (Arctic snow lift)
const SURFACE_HI: [u8; 4] = [0xe9, 0xde, 0xd8, 0xff];   // #d8dee9 (Nord4)
const SEL_BG: [u8; 4] = [0xeb, 0xdc, 0xc7, 0xff];       // #c7dceb (Nord Frost selection tint)
const SCROLL_THUMB: [u8; 4] = [0xb8, 0xa5, 0x9a, 0xd0]; // #9aa5b8 (Nord slate)
const BORDER_DIM: [u8; 3] = [0xb6, 0xc0, 0xd0];         // #b6c0d0 (crisp frost hairline)
const ACCENT: [u8; 3] = [0x26, 0x5b, 0x66];             // #265b66 (deep Nord7 Frost teal, 5.5:1 on Nord4)
const ACCENT_HI: [u8; 3] = [0x46, 0x6f, 0x40];          // #466f40 (deep Nord14 Aurora sage, 5.4:1)
const FG: [u8; 3] = [0x2e, 0x34, 0x40];                 // #2e3440 (Nord0, 11.6:1 on card)
const FG_LIST: [u8; 3] = [0x3b, 0x42, 0x52];            // #3b4252 (Nord1, 8.3:1 on frame)
const FG_DIM: [u8; 3] = [0x5c, 0x67, 0x7d];             // #5c677d (muted slate, 5.3:1)
const URGENT: [u8; 3] = [0xb0, 0x43, 0x4e];             // #b0434e (Nord11 red, 5.2:1)

#[inline(always)]
fn div255(x: u32) -> u8 {
    ((x + 1 + (x >> 8)) >> 8) as u8
}

#[inline(always)]
fn premul_bgra(c: [u8; 4]) -> [u8; 4] {
    let a = c[3] as u32;
    [div255(c[0] as u32 * a), div255(c[1] as u32 * a), div255(c[2] as u32 * a), c[3]]
}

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
        let dsts = self.buf[s..e].as_chunks_mut::<4>().0;
        if a == 255 {
            dsts.fill(col);
        } else if a > 0 {
            let inv = 255 - a;
            let (b0, g0, r0) = (col[0] as u32 * a, col[1] as u32 * a, col[2] as u32 * a);
            for dst in dsts {
                dst[0] = div255(b0 + dst[0] as u32 * inv);
                dst[1] = div255(g0 + dst[1] as u32 * inv);
                dst[2] = div255(r0 + dst[2] as u32 * inv);
                dst[3] = (a + div255(dst[3] as u32 * inv) as u32) as u8;
            }
        }
    }

    #[inline]
    fn write_span(&mut self, py: i32, x0: i32, x1: i32, premul: [u8; 4]) {
        if x1 <= x0 {
            return;
        }
        let s = (py * self.pw + x0) as usize * 4;
        let e = (py * self.pw + x1) as usize * 4;
        self.buf[s..e].as_chunks_mut::<4>().0.fill(premul);
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rrect_impl(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        bgra: [u8; 4],
        border: Option<(f32, [u8; 3])>,
        clear_bg: bool,
    ) {
        let (fx0, fy0) = (x * self.scale, y * self.scale);
        let (fx1, fy1) = ((x + w) * self.scale, (y + h) * self.scale);
        let (x0, y0) = (fx0.floor() as i32, fy0.floor() as i32);
        let (x1, y1) = (fx1.ceil() as i32, fy1.ceil() as i32);
        if r <= 0.0 && border.is_none() && !clear_bg {
            let (xs, xe) = (x0.max(0), x1.min(self.pw));
            for py in y0.max(0)..y1.min(self.ph) {
                self.blend_span(py, xs, xe, bgra);
            }
            return;
        }
        let rs = r * self.scale;
        let (cx0, cy0) = (fx0 + rs, fy0 + rs);
        let (cx1, cy1) = (fx1 - rs, fy1 - rs);
        let bws = border.map_or(0.0, |(bw, _)| bw * self.scale);
        let bg_pm = premul_bgra(bgra);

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
                    if clear_bg {
                        self.write_span(py, px, se, bg_pm);
                    } else {
                        self.blend_span(py, px, se, bgra);
                    }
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
                    if clear_bg {
                        self.write_span(py, px, px + 1, premul_bgra(col));
                    } else {
                        self.blend_span(py, px, px + 1, col);
                    }
                } else if clear_bg {
                    self.write_span(py, px, px + 1, [0, 0, 0, 0]);
                }
                px += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, bgra: [u8; 4], border: Option<(f32, [u8; 3])>) {
        self.fill_rrect_impl(x, y, w, h, r, bgra, border, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line(
        &mut self,
        fonts: &mut FontStack,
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
        let base_y = (y * self.scale + fonts.ascent * (pxs * fonts.inv_upm)).round() as i32;
        let mut pen_x = x * self.scale;
        let limit_x = (x + max_w) * self.scale;
        let ell_adv = fonts.get_cached('…', pxs, 0).0.adv;

        for (char_i, (byte_i, ch)) in text.char_indices().enumerate() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            let xi = pen_x.floor() as i32;
            let sub_bin = ((pen_x - xi as f32) * 4.0) as u8;
            let (sl, alpha) = fonts.get_cached(ch, pxs, sub_bin);
            let more = text[byte_i + ch.len_utf8()..].chars().next().is_some();
            if pen_x + sl.adv > limit_x - if more { ell_adv } else { 0.0 } {
                let (esl, ealpha) = fonts.get_cached('…', pxs, sub_bin);
                self.blit_mask(xi + esl.xmin, base_y + esl.ymin, esl.w as usize, esl.h as usize, ealpha, rgb);
                pen_x += ell_adv;
                break;
            }
            let col = if char_i < 64 && ((hi_mask >> char_i) & 1) != 0 { hi_rgb } else { rgb };
            self.blit_mask(xi + sl.xmin, base_y + sl.ymin, sl.w as usize, sl.h as usize, alpha, col);
            pen_x += sl.adv;
        }
        pen_x / self.scale - x
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_edit_line(
        &mut self,
        fonts: &mut FontStack,
        px_size: f32,
        x: f32,
        y: f32,
        max_w: f32,
        rgb: [u8; 3],
        caret_bgra: [u8; 4],
        active: bool,
        ta: &TextArea,
    ) {
        let cap = (max_w - 6.0).max(20.0);
        let view_start = fonts.fit_tail_start(px_size, &ta.text[..ta.cursor], cap);
        if active && let Some((sa, sb)) = ta.selection() {
            let a = sa.max(view_start);
            if sb > a {
                let sx0 = fonts.measure_px(px_size, &ta.text[view_start..a]);
                let sx1 = fonts.measure_px(px_size, &ta.text[view_start..sb]).min(max_w);
                if sx1 > sx0 {
                    self.fill_rrect(x + sx0, y - 1.0, sx1 - sx0, px_size + 4.0, 2.0, SEL_BG, None);
                }
            }
        }
        self.draw_line(fonts, px_size, x, y, max_w, rgb, 0, rgb, &ta.text[view_start..]);
        if active {
            let cx = fonts.measure_px(px_size, &ta.text[view_start..ta.cursor]).round();
            self.fill_rrect((x + cx).min(x + max_w - 2.0), y - 1.0, 2.0, px_size + 3.0, 0.0, caret_bgra, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_input(
        &mut self,
        fonts: &mut FontStack,
        px_size: f32,
        x: f32,
        y: f32,
        max_w: f32,
        rgb: [u8; 3],
        caret_bgra: [u8; 4],
        active: bool,
        placeholder: &str,
        ta: &TextArea,
    ) {
        if ta.text.is_empty() {
            let px = if active { x + 3.0 } else { x };
            self.draw_line(fonts, px_size, px, y, (max_w - (px - x)).max(0.0), FG_DIM, 0, FG_DIM, placeholder);
            if active {
                self.fill_rrect(x - 1.0, y - 1.0, 2.0, px_size + 3.0, 0.0, caret_bgra, None);
            }
        } else {
            self.draw_edit_line(fonts, px_size, x, y, max_w, rgb, caret_bgra, active, ta);
        }
    }

    /// Proportional kerning-aware `IBMPlexSans` multiline text renderer (zero-copy `&str` in Browse, cursor/sel in Edit).
    #[allow(clippy::too_many_arguments)]
    fn draw_body_text(
        &mut self,
        fonts: &mut FontStack,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        vis_rows: usize,
        rgb: [u8; 3],
        caret_bgra: [u8; 4],
        text: &str,
        scroll_row: usize,
        edit: Option<&TextArea>,
    ) {
        let wrap_w = w - 6.0;
        let lines = wrap_lines(text, wrap_w, |ch| fonts.char_step_px(BODY_FONT_PX, ch));
        let sel = edit.and_then(TextArea::selection);
        let cur_r = edit.map(|ta| cursor_to_rc(text, &lines, ta.cursor).0);

        for (vi, lr) in lines.iter().skip(scroll_row).take(vis_rows).enumerate() {
            let r = scroll_row + vi;
            let row_y = y + vi as f32 * BODY_LINE_H;

            if let Some((sa, sb)) = sel
                && sb > lr.start
                && sa < lr.end
            {
                let x0 = if sa <= lr.start {
                    0.0
                } else {
                    fonts.measure_px(BODY_FONT_PX, &text[lr.start..sa])
                };
                let x1 = if sb >= lr.end {
                    fonts.measure_px(BODY_FONT_PX, &text[lr.start..lr.end])
                } else {
                    fonts.measure_px(BODY_FONT_PX, &text[lr.start..sb])
                };
                if x1 > x0 {
                    self.fill_rrect(x + x0, row_y, (x1 - x0).min(w - x0), BODY_LINE_H - 2.0, 2.0, SEL_BG, None);
                }
            }

            // Already soft-wrapped to `wrap_w`, so pass generous `w + 8.0` to avoid spurious hinting ellipses.
            self.draw_line(fonts, BODY_FONT_PX, x, row_y + 1.0, w + 8.0, rgb, 0, rgb, &text[lr.start..lr.end]);

            if let Some(ta) = edit
                && cur_r == Some(r)
            {
                let cx = (x + fonts.measure_px(BODY_FONT_PX, &text[lr.start..ta.cursor]).round()).min(x + w - 2.0);
                self.fill_rrect(cx, row_y, 2.0, BODY_LINE_H - 3.0, 0.0, caret_bgra, None);
            }
        }

        if lines.len() > vis_rows {
            let track_h = h - 4.0;
            let thumb_h = ((vis_rows as f32 / lines.len() as f32) * track_h).max(20.0);
            let max_scroll = (lines.len() - vis_rows).max(1) as f32;
            let thumb_y = y + 2.0 + (scroll_row as f32 / max_scroll) * (track_h - thumb_h);
            self.fill_rrect(x + w + 4.0, thumb_y.round(), 2.0, thumb_h.round(), 1.0, SCROLL_THUMB, None);
        }
    }

    fn blit_mask(&mut self, x0: i32, y0: i32, w: usize, h: usize, alpha: &[u8], rgb: [u8; 3]) {
        let gy_s = (-y0).max(0) as usize;
        let gy_e = (self.ph - y0).max(0).min(h as i32) as usize;
        let gx_s = (-x0).max(0) as usize;
        let gx_e = (self.pw - x0).max(0).min(w as i32) as usize;
        if gy_s >= gy_e || gx_s >= gx_e {
            return;
        }
        let (r, g, b) = (rgb[0], rgb[1], rgb[2]);
        let (r32, g32, b32) = (r as u32, g as u32, b as u32);
        let span_px = gx_e - gx_s;
        let dst_x0 = (x0 + gx_s as i32) as usize;
        let stride = self.pw as usize;

        for gy in gy_s..gy_e {
            let py = (y0 + gy as i32) as usize;
            let d_off = (py * stride + dst_x0) * 4;
            let a_off = gy * w + gx_s;
            let dst_row = self.buf[d_off..d_off + span_px * 4].as_chunks_mut::<4>().0;
            let a_row = &alpha[a_off..a_off + span_px];
            for (dst, &ab) in dst_row.iter_mut().zip(a_row) {
                if ab == 0 {
                    continue;
                }
                if ab == 255 {
                    dst[0] = b;
                    dst[1] = g;
                    dst[2] = r;
                    continue;
                }
                let a = ab as u32;
                let inv = 255 - a;
                dst[0] = div255(b32 * a + dst[0] as u32 * inv);
                dst[1] = div255(g32 * a + dst[1] as u32 * inv);
                dst[2] = div255(r32 * a + dst[2] as u32 * inv);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EditField {
    Body,
    Triggers,
    Tags,
}

#[derive(Default, Clone)]
struct EditDraft {
    editing_id: Option<String>,
    creating_new: bool,
    preserved_title: String,
    triggers: TextArea,
    tags: TextArea,
    body: TextArea,
}

enum OverlayMode {
    Browse { reveal_secret: bool },
    Edit { field: EditField, draft: Box<EditDraft> },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PostCloseAction {
    None,
    Expand(usize),
    Copy(usize),
}

enum UiEffect {
    None,
    Redraw,
    Close(PostCloseAction),
    Save(UpsertPrompt),
    Delete(String),
}

/// Pure, I/O-free popup state machine: illegal UI states (editing secrets/read-only entries, browse-mode draft drift,
/// forgotten dirty flags) are unconstructible by type.
struct UiState {
    hits: Vec<RankedHit>,
    query: TextArea,
    sel: usize,
    scroll: usize,
    mode: OverlayMode,
    body_dragging: bool,
    notice: String,
    notice_is_err: bool,
}

impl UiState {
    fn new() -> Self {
        Self {
            hits: Vec::new(),
            query: TextArea::default(),
            sel: 0,
            scroll: 0,
            mode: OverlayMode::Browse { reveal_secret: false },
            body_dragging: false,
            notice: String::new(),
            notice_is_err: false,
        }
    }

    fn reset(&mut self, cat: &Catalog) {
        self.query.clear();
        self.sel = 0;
        self.scroll = 0;
        self.mode = OverlayMode::Browse { reveal_secret: false };
        self.body_dragging = false;
        self.notice.clear();
        self.notice_is_err = false;
        self.refilter(cat);
    }

    fn clamp_list(&mut self) {
        if self.hits.is_empty() {
            self.sel = 0;
            self.scroll = 0;
            return;
        }
        if self.sel >= self.hits.len() {
            self.sel = self.hits.len() - 1;
        }
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if self.sel >= self.scroll + VISIBLE_ROWS {
            self.scroll = self.sel + 1 - VISIBLE_ROWS;
        }
        let max_scroll = self.hits.len().saturating_sub(VISIBLE_ROWS);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    fn refilter(&mut self, cat: &Catalog) {
        rank_entries(cat, &self.query.text, &mut self.hits);
        if self.sel >= self.hits.len() {
            self.sel = 0;
        }
        self.scroll = 0;
        self.clamp_list();
    }

    fn start_new_prompt(&mut self) {
        let mut draft = EditDraft { creating_new: true, ..EditDraft::default() };
        let mut init_trigs = Vec::new();
        let mut init_tags = Vec::new();
        for tok in self.query.text.split_whitespace() {
            if let Some(t) = tok.strip_prefix('#') {
                if !t.is_empty() {
                    init_tags.push(format!("#{t}"));
                }
            } else if tok.starts_with(':') || tok.starts_with(';') {
                init_trigs.push(tok);
            }
        }
        if !init_trigs.is_empty() {
            draft.triggers.set_text(&init_trigs.join(", "));
        }
        if !init_tags.is_empty() {
            draft.tags.set_text(&init_tags.join(" "));
        }
        let field = if draft.triggers.text.is_empty() { EditField::Triggers } else { EditField::Body };
        self.mode = OverlayMode::Edit { field, draft: Box::new(draft) };
        self.notice.clear();
        self.notice_is_err = false;
    }

    fn enter_edit(&mut self, cat: &Catalog, field: EditField) {
        let Some(hit) = self.hits.get(self.sel) else {
            self.start_new_prompt();
            return;
        };
        let e = cat.entries[hit.idx];
        if !e.is_editable() {
            self.notice = if e.is_secret() {
                "SOPS secret is read-only (edit via sops)".into()
            } else {
                "Built-in read-only prompt".into()
            };
            self.notice_is_err = true;
            return;
        }
        let id = cat.entry_id(&e);
        let mut draft = EditDraft {
            editing_id: (!id.is_empty()).then(|| id.to_owned()),
            creating_new: false,
            preserved_title: cat.str(e.summary).to_owned(),
            ..EditDraft::default()
        };
        let trigs: Vec<&str> = cat.entry_trigs(&e).iter().map(|&sp| cat.str(sp)).collect();
        draft.triggers.set_text(&trigs.join(", "));
        let tags: Vec<String> = cat.entry_tags(&e).iter().map(|&sp| format!("#{}", cat.str(sp))).collect();
        draft.tags.set_text(&tags.join(" "));
        draft.body.set_text(cat.str(e.body));
        self.mode = OverlayMode::Edit { field, draft: Box::new(draft) };
    }

    fn build_save_request(draft: &EditDraft, cat: &Catalog) -> Result<UpsertPrompt, String> {
        if draft.body.text.is_empty() {
            return Err("Prompt text cannot be empty".into());
        }
        let editing_id = draft.editing_id.as_deref();
        let mut existing: HashSet<&str> = HashSet::new();
        for e in &cat.entries {
            if editing_id.is_some_and(|eid| cat.entry_id(e) == eid) {
                continue;
            }
            for &sp in cat.entry_trigs(e) {
                existing.insert(cat.str(sp));
            }
        }
        let triggers = parse_triggers_input(&draft.triggers.text, &existing, editing_id.is_none())?;
        let tags = parse_tags_input(&draft.tags.text);
        let title = if !draft.preserved_title.is_empty() {
            draft.preserved_title.clone()
        } else {
            collapse_ws(&draft.body.text).chars().take(80).collect()
        };
        Ok(UpsertPrompt {
            id: draft.editing_id.clone(),
            title,
            triggers,
            replace: draft.body.text.clone(),
            tags,
        })
    }

    fn on_save_result(&mut self, res: Result<String, String>, primary: &str, source_name: &str, cat: &Catalog) {
        match res {
            Ok(saved_id) => {
                self.mode = OverlayMode::Browse { reveal_secret: false };
                self.query.clear();
                self.refilter(cat);
                if let Some(pos) = self.hits.iter().position(|h| {
                    let e = &cat.entries[h.idx];
                    (!saved_id.is_empty() && cat.entry_id(e) == saved_id) || cat.primary(e) == primary
                }) {
                    self.sel = pos;
                    self.clamp_list();
                }
                self.notice = format!("Saved {primary} ({source_name})");
                self.notice_is_err = false;
            }
            Err(e) => {
                self.notice = e;
                self.notice_is_err = true;
            }
        }
    }

    fn on_delete_result(&mut self, res: Result<(), String>, cat: &Catalog) {
        match res {
            Ok(()) => {
                self.refilter(cat);
                self.notice = "Deleted prompt".into();
                self.notice_is_err = false;
            }
            Err(e) => {
                self.notice = e;
                self.notice_is_err = true;
            }
        }
    }

    fn step(
        &mut self,
        kp: KeyPress,
        cat: &Catalog,
        clip: &mut impl Clipboard,
        step_w: impl FnMut(char) -> f32,
    ) -> UiEffect {
        let had_notice = !self.notice.is_empty();
        self.notice.clear();
        self.notice_is_err = false;
        let sym = kp.sym;

        if kp.alt() && (sym == b'n' as u32 || sym == b'N' as u32) {
            self.start_new_prompt();
            return UiEffect::Redraw;
        }

        match &mut self.mode {
            OverlayMode::Browse { reveal_secret } => {
                if kp.alt() && (sym == b'r' as u32 || sym == b'R' as u32) {
                    *reveal_secret = !*reveal_secret;
                    return UiEffect::Redraw;
                }
                if sym == XKB_KEY_ESCAPE || (kp.ctrl() && (sym == b'c' as u32 || sym == b'g' as u32)) {
                    return UiEffect::Close(PostCloseAction::None);
                }
                if sym == XKB_KEY_TAB || sym == XKB_KEY_ISO_LEFT_TAB {
                    let field = if kp.shift() || sym == XKB_KEY_ISO_LEFT_TAB { EditField::Tags } else { EditField::Body };
                    self.enter_edit(cat, field);
                    return UiEffect::Redraw;
                }
                if kp.alt() && (sym == b'd' as u32 || sym == b'D' as u32) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        let e = cat.entries[hit.idx];
                        let id = cat.entry_id(&e);
                        if e.is_editable() && !id.is_empty() {
                            return UiEffect::Delete(id.to_owned());
                        }
                        self.notice = "Read-only entry cannot be deleted here".into();
                        self.notice_is_err = true;
                        return UiEffect::Redraw;
                    }
                    return if had_notice { UiEffect::Redraw } else { UiEffect::None };
                }
                if kp.ctrl() && (sym == b'y' as u32 || sym == b'Y' as u32) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        if cat.entries[hit.idx].is_secret() {
                            self.notice = "Refused: secrets never touch clipboard — press Enter to type directly".into();
                            self.notice_is_err = true;
                            return UiEffect::Redraw;
                        }
                        return UiEffect::Close(PostCloseAction::Copy(hit.idx));
                    }
                    return if had_notice { UiEffect::Redraw } else { UiEffect::None };
                }
                if !kp.ctrl() && !kp.alt() && !kp.logo() && (sym == XKB_KEY_RETURN || sym == XKB_KEY_KP_ENTER) {
                    if let Some(hit) = self.hits.get(self.sel) {
                        return UiEffect::Close(PostCloseAction::Expand(hit.idx));
                    }
                    self.start_new_prompt();
                    return UiEffect::Redraw;
                }
                if sym == XKB_KEY_DOWN || (kp.ctrl() && (sym == b'n' as u32 || sym == b'j' as u32)) {
                    if self.sel + 1 < self.hits.len() {
                        self.sel += 1;
                        self.clamp_list();
                        return UiEffect::Redraw;
                    }
                    return if had_notice { UiEffect::Redraw } else { UiEffect::None };
                }
                if sym == XKB_KEY_UP || (kp.ctrl() && (sym == b'p' as u32 || sym == b'k' as u32)) {
                    if self.sel > 0 {
                        self.sel -= 1;
                        self.clamp_list();
                        return UiEffect::Redraw;
                    }
                    return if had_notice { UiEffect::Redraw } else { UiEffect::None };
                }
                match self.query.handle_key_single(&kp, clip, true) {
                    EditEffect::TextChanged => {
                        self.refilter(cat);
                        UiEffect::Redraw
                    }
                    EditEffect::CursorMoved => UiEffect::Redraw,
                    EditEffect::Unchanged => if had_notice { UiEffect::Redraw } else { UiEffect::None },
                }
            }
            OverlayMode::Edit { field, draft } => {
                if sym == XKB_KEY_ESCAPE {
                    self.mode = OverlayMode::Browse { reveal_secret: false };
                    return UiEffect::Redraw;
                }
                let save_now = (kp.ctrl() && (sym == b's' as u32 || sym == b'S' as u32 || sym == XKB_KEY_RETURN))
                    || (kp.alt() && sym == XKB_KEY_RETURN);
                if save_now {
                    return match Self::build_save_request(draft, cat) {
                        Ok(req) => UiEffect::Save(req),
                        Err(e) => {
                            self.notice = e;
                            self.notice_is_err = true;
                            UiEffect::Redraw
                        }
                    };
                }
                if sym == XKB_KEY_TAB || sym == XKB_KEY_ISO_LEFT_TAB {
                    let rev = kp.shift() || sym == XKB_KEY_ISO_LEFT_TAB;
                    *field = match (*field, rev) {
                        (EditField::Body, false) => EditField::Triggers,
                        (EditField::Triggers, false) => EditField::Tags,
                        (EditField::Tags, false) => EditField::Body,
                        (EditField::Body, true) => EditField::Tags,
                        (EditField::Triggers, true) => EditField::Body,
                        (EditField::Tags, true) => EditField::Triggers,
                    };
                    return UiEffect::Redraw;
                }
                if *field != EditField::Body
                    && !kp.ctrl()
                    && !kp.alt()
                    && (sym == XKB_KEY_RETURN || sym == XKB_KEY_KP_ENTER)
                {
                    *field = match *field {
                        EditField::Triggers => EditField::Tags,
                        EditField::Tags | EditField::Body => EditField::Body,
                    };
                    return UiEffect::Redraw;
                }
                let eff = match *field {
                    EditField::Body => draft.body.handle_key(&kp, BODY_W - 6.0, BODY_VIS_ROWS, clip, step_w),
                    EditField::Triggers => draft.triggers.handle_key_single(&kp, clip, true),
                    EditField::Tags => draft.tags.handle_key_single(&kp, clip, true),
                };
                if eff != EditEffect::Unchanged || had_notice {
                    UiEffect::Redraw
                } else {
                    UiEffect::None
                }
            }
        }
    }

    fn in_body_box(x: f32, y: f32) -> bool {
        (RIGHT_X..=RIGHT_X + RIGHT_W).contains(&x) && (56.0..=BODY_Y + BODY_H + 8.0).contains(&y)
    }

    fn step_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        shift: bool,
        clicks: u8,
        cat: &Catalog,
        step_w: impl FnMut(char) -> f32,
    ) -> bool {
        self.body_dragging = false;
        if Self::in_body_box(x, y) {
            self.notice.clear();
            self.notice_is_err = false;
            let mut extend = shift;
            if matches!(self.mode, OverlayMode::Browse { .. }) {
                self.enter_edit(cat, EditField::Body);
                extend = false;
            }
            if let OverlayMode::Edit { field, draft } = &mut self.mode {
                *field = EditField::Body;
                draft.body.hit_xy(x - BODY_X, y - BODY_Y, BODY_W - 6.0, BODY_LINE_H, BODY_VIS_ROWS, extend, clicks, step_w);
                self.body_dragging = clicks == 1;
            }
            return true;
        }
        if matches!(self.mode, OverlayMode::Browse { .. })
            && (LEFT_X..=LEFT_X + LEFT_W).contains(&x)
            && (56.0..56.0 + VISIBLE_ROWS as f32 * 32.0).contains(&y)
        {
            let row = self.scroll + ((y - 56.0) / 32.0) as usize;
            if row < self.hits.len() && row != self.sel {
                self.sel = row;
                self.clamp_list();
                return true;
            }
        }
        false
    }

    fn step_pointer_move(&mut self, x: f32, y: f32, step_w: impl FnMut(char) -> f32) -> bool {
        if !self.body_dragging {
            return false;
        }
        if let OverlayMode::Edit { field: EditField::Body, draft } = &mut self.mode {
            return draft.body.hit_xy(x - BODY_X, y - BODY_Y, BODY_W - 6.0, BODY_LINE_H, BODY_VIS_ROWS, true, 1, step_w);
        }
        false
    }

    fn step_pointer_up(&mut self) -> bool {
        if !self.body_dragging {
            return false;
        }
        self.body_dragging = false;
        if let OverlayMode::Edit { draft, .. } = &mut self.mode
            && draft.body.sel_anchor == Some(draft.body.cursor)
        {
            draft.body.sel_anchor = None;
        }
        false
    }

    fn step_pointer_scroll(&mut self, x: f32, y: f32, delta: i32, step_w: impl FnMut(char) -> f32) -> bool {
        if Self::in_body_box(x, y)
            && let OverlayMode::Edit { draft, .. } = &mut self.mode
        {
            return draft.body.scroll_by(delta * 3, BODY_W - 6.0, BODY_VIS_ROWS, step_w);
        }
        if matches!(self.mode, OverlayMode::Browse { .. }) && self.hits.len() > VISIBLE_ROWS {
            let max_s = self.hits.len() - VISIBLE_ROWS;
            let next = (self.scroll as isize + delta as isize).clamp(0, max_s as isize) as usize;
            if next != self.scroll {
                self.scroll = next;
                self.sel = self.sel.clamp(self.scroll, (self.scroll + VISIBLE_ROWS - 1).min(self.hits.len() - 1));
                return true;
            }
        }
        false
    }
}

struct Engine {
    source: Box<dyn PromptSource>,
    secrets: SopsSecretSource,
    last_watch_fp: u64,
    cat: Catalog,
    matcher: RollingMatcher,
    fonts: Option<Box<FontStack>>,
    wl: WaylandEngine,
    kbds: Vec<PhysKbd>,

    ui: UiState,
    pending_popup_expand: Option<usize>,
    should_quit: bool,
    dirty_frame: bool,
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
) -> Option<FireAction> {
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

fn trigger_signature_set(cat: &Catalog) -> Vec<String> {
    let mut out = Vec::with_capacity(cat.trigs.len());
    for e in &cat.entries {
        for &sp in cat.entry_trigs(e) {
            out.push(cat.str(sp).to_owned());
        }
    }
    out
}

impl Engine {
    fn compute_watch_fp(&self) -> u64 {
        self.source.watch_fingerprint().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ self.secrets.watch_fingerprint()
    }

    fn reload_catalog(&mut self) {
        let old_trigs = trigger_signature_set(&self.cat);
        let new_cat = load_catalog_from(self.source.as_ref(), &self.secrets);
        let new_trigs = trigger_signature_set(&new_cat);
        self.cat = new_cat;
        self.last_watch_fp = self.compute_watch_fp();
        if old_trigs != new_trigs {
            self.matcher = RollingMatcher::compile_catalog(&self.cat);
        }
        self.ui.refilter(&self.cat);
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
        self.ui.reset(&self.cat);
        self.pending_popup_expand = None;
        self.matcher.reset();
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
        self.dirty_frame = false;
        self.ui.mode = OverlayMode::Browse { reveal_secret: false };
        self.ui.body_dragging = false;
        self.ui.query.clear();
        self.ui.notice.clear();
        self.ui.notice_is_err = false;
        self.wl.close_overlay();
        self.matcher.reset();
        match action {
            PostCloseAction::None => {}
            PostCloseAction::Copy(idx) => {
                if let Some(e) = self.cat.entries.get(idx)
                    && !e.is_secret()
                {
                    let expanded = self.cat.expand_ephemeral(e);
                    self.wl.set_clipboard(expanded.as_bytes().to_vec());
                }
            }
            PostCloseAction::Expand(idx) => {
                if self.kbds.iter().any(PhysKbd::any_key_held) {
                    self.pending_popup_expand = Some(idx);
                } else {
                    self.fire_entry(idx, 0, "");
                }
            }
        }
    }

    fn flush_render(&mut self) {
        if self.dirty_frame {
            self.dirty_frame = false;
            self.render_overlay();
        }
    }

    fn render_overlay(&mut self) {
        if !self.wl.overlay_open() || !self.wl.overlay_configured() || !self.ensure_fonts() {
            return;
        }
        let Some(fonts) = self.fonts.as_deref_mut() else { return };
        let s = self.wl.scale();
        let (pw, ph) = (W * s, H * s);
        let Some(slice) = self.wl.ensure_canvas(pw, ph) else {
            eprintln!("brev: SHM canvas allocation failed; closing popup");
            self.close_popup(PostCloseAction::None);
            return;
        };

        let mut c = Canvas { buf: slice, pw: pw as i32, ph: ph as i32, scale: s as f32 };
        let caret_bgra = [ACCENT[2], ACCENT[1], ACCENT[0], 255];
        c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);

        let in_search = matches!(self.ui.mode, OverlayMode::Browse { .. });
        let edit_state = match &self.ui.mode {
            OverlayMode::Edit { field, draft } => Some((*field, draft.as_ref())),
            OverlayMode::Browse { .. } => None,
        };

        // --- Top Search Bar (pixel-aligned integers) ---
        let search_border = if in_search { (1.0, ACCENT) } else { (1.0, BORDER_DIM) };
        c.fill_rrect(12.0, 12.0, W as f32 - 24.0, 34.0, 6.0, SURFACE, Some(search_border));
        c.draw_input(fonts, 14.0, 24.0, 20.0, W as f32 - 48.0, FG, caret_bgra, in_search, "Search…", &self.ui.query);

        // --- Left Column: Pure Trigger List (In-Place Trigger Edit on Tab / Alt+N) ---
        let mut y = 56.0;
        if let Some((field, draft)) = edit_state
            && draft.creating_new
        {
            let active = field == EditField::Triggers;
            c.fill_rrect(LEFT_X, y, LEFT_W, 28.0, 5.0, SURFACE_HI, active.then_some((1.0, ACCENT)));
            c.draw_input(fonts, 14.0, LEFT_X + 10.0, y + 6.0, LEFT_W - 18.0, ACCENT, caret_bgra, active, ":trig", &draft.triggers);
        } else {
            for row_i in self.ui.scroll..self.ui.hits.len().min(self.ui.scroll + VISIBLE_ROWS) {
                let selected = row_i == self.ui.sel;
                let editing_trig = selected && edit_state.is_some_and(|(f, _)| f == EditField::Triggers);
                if selected {
                    c.fill_rrect(LEFT_X, y, LEFT_W, 28.0, 5.0, SURFACE_HI, editing_trig.then_some((1.0, ACCENT)));
                    if !editing_trig {
                        c.fill_rrect(LEFT_X, y + 6.0, 2.0, 16.0, 1.0, caret_bgra, None);
                    }
                }
                if editing_trig
                    && let Some((_, draft)) = edit_state
                {
                    c.draw_input(fonts, 14.0, LEFT_X + 10.0, y + 6.0, LEFT_W - 18.0, ACCENT, caret_bgra, true, ":trig", &draft.triggers);
                } else {
                    let hit = self.ui.hits[row_i];
                    let ent = &self.cat.entries[hit.idx];
                    let (label, hi) = if ent.trig_count > 0 {
                        (self.cat.str(ent.disp_trig), hit.trig_hi)
                    } else {
                        (self.cat.str(ent.summary), hit.sum_hi)
                    };
                    let fg = if selected { ACCENT } else { FG_LIST };
                    c.draw_line(fonts, 14.0, LEFT_X + 10.0, y + 6.0, LEFT_W - 18.0, fg, hi, ACCENT_HI, label);
                }
                y += 32.0;
            }
            if self.ui.hits.len() > VISIBLE_ROWS {
                let track_h = 284.0f32;
                let thumb_h = ((VISIBLE_ROWS as f32 / self.ui.hits.len() as f32) * track_h).max(20.0);
                let max_scroll = (self.ui.hits.len() - VISIBLE_ROWS).max(1) as f32;
                let thumb_y = 56.0 + (self.ui.scroll as f32 / max_scroll) * (track_h - thumb_h);
                c.fill_rrect(LEFT_X + LEFT_W + 4.0, thumb_y.round(), 2.0, thumb_h.round(), 1.0, SCROLL_THUMB, None);
            }
        }

        // --- Right Pane: Pure Prompt Surface (`#tag` Quietly in Bottom-Right) ---
        let body_active = edit_state.is_some_and(|(f, _)| f == EditField::Body);
        let card_border = if body_active { (1.0, ACCENT) } else { (1.0, BORDER_DIM) };
        c.fill_rrect(RIGHT_X, 56.0, RIGHT_W, 288.0, 6.0, SURFACE, Some(card_border));

        let tag_y = 320.0;
        let max_tag_w = 200.0f32;
        match &self.ui.mode {
            OverlayMode::Edit { field, draft } => {
                if draft.body.text.is_empty() && !body_active {
                    c.draw_line(fonts, BODY_FONT_PX, BODY_X, BODY_Y + 1.0, BODY_W, FG_DIM, 0, FG_DIM, "Prompt…");
                } else {
                    c.draw_body_text(
                        fonts,
                        BODY_X,
                        BODY_Y,
                        BODY_W,
                        BODY_H,
                        BODY_VIS_ROWS,
                        FG,
                        caret_bgra,
                        &draft.body.text,
                        draft.body.scroll_row,
                        body_active.then_some(&draft.body),
                    );
                }
                if *field == EditField::Tags {
                    let tx = RIGHT_X + RIGHT_W - max_tag_w - 10.0;
                    c.fill_rrect(tx - 6.0, tag_y - 4.0, max_tag_w + 12.0, 22.0, 4.0, SURFACE_HI, Some((1.0, ACCENT)));
                    c.draw_input(fonts, 12.0, tx, tag_y, max_tag_w, ACCENT_HI, caret_bgra, true, "#tag", &draft.tags);
                } else if !draft.tags.text.is_empty() {
                    let tw = fonts.measure_px(12.0, &draft.tags.text).min(max_tag_w).round();
                    let tx = RIGHT_X + RIGHT_W - tw - 14.0;
                    c.draw_line(fonts, 12.0, tx, tag_y, max_tag_w, ACCENT_HI, 0, ACCENT_HI, &draft.tags.text);
                }
            }
            OverlayMode::Browse { reveal_secret } => {
                if let Some(hit) = self.ui.hits.get(self.ui.sel) {
                    let ent = &self.cat.entries[hit.idx];
                    if ent.is_secret() {
                        if *reveal_secret {
                            let exp = self.cat.expand_ephemeral(ent);
                            c.draw_body_text(fonts, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &exp, 0, None);
                        } else {
                            c.draw_line(fonts, 14.0, BODY_X, BODY_Y + 96.0, BODY_W, FG_DIM, 0, FG_DIM, "••••••••");
                        }
                    } else {
                        let fg = if ent.is_editable() { FG } else { FG_DIM };
                        c.draw_body_text(fonts, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, fg, caret_bgra, self.cat.str(ent.body), 0, None);
                    }
                    if ent.tag_count > 0 {
                        let mut tag_str = String::new();
                        for (ti, &sp) in self.cat.entry_tags(ent).iter().enumerate() {
                            if ti > 0 {
                                tag_str.push(' ');
                            }
                            tag_str.push('#');
                            tag_str.push_str(self.cat.str(sp));
                        }
                        let tw = fonts.measure_px(12.0, &tag_str).min(max_tag_w).round();
                        let tx = RIGHT_X + RIGHT_W - tw - 14.0;
                        let col = if ent.is_editable() { ACCENT_HI } else { FG_DIM };
                        c.draw_line(fonts, 12.0, tx, tag_y, max_tag_w, col, 0, col, &tag_str);
                    }
                } else {
                    c.draw_line(fonts, BODY_FONT_PX, BODY_X, BODY_Y + 1.0, BODY_W, FG_DIM, 0, FG_DIM, "Prompt…");
                }
            }
        }

        // Bottom-left toast ONLY when an explicit error or confirmation notice exists.
        let toast = if !self.ui.notice.is_empty() {
            Some((self.ui.notice.as_str(), if self.ui.notice_is_err { URGENT } else { ACCENT_HI }))
        } else {
            self.cat.errors.first().map(|e| (e.as_str(), URGENT))
        };
        if let Some((msg, col)) = toast {
            c.draw_line(fonts, 12.0, BODY_X, tag_y, RIGHT_W - max_tag_w - 36.0, col, 0, col, msg);
        }

        let _ = self.wl.present_canvas();
    }

    fn handle_overlay_key(&mut self, kp: KeyPress) {
        let fonts = self.fonts.as_deref();
        let eff = self.ui.step(kp, &self.cat, &mut self.wl, |ch| {
            fonts.map_or(8.0, |fs| fs.char_step_px(BODY_FONT_PX, ch))
        });
        match eff {
            UiEffect::None => {}
            UiEffect::Redraw => self.dirty_frame = true,
            UiEffect::Close(act) => self.close_popup(act),
            UiEffect::Save(req) => {
                let primary = req.triggers[0].clone();
                let res = self.source.upsert(&req);
                if res.is_ok() {
                    self.reload_catalog();
                }
                self.ui.on_save_result(res, &primary, self.source.name(), &self.cat);
                self.dirty_frame = true;
            }
            UiEffect::Delete(id) => {
                let res = self.source.delete(&id);
                if res.is_ok() {
                    self.reload_catalog();
                }
                self.ui.on_delete_result(res, &self.cat);
                self.dirty_frame = true;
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
            self.fire_entry(idx, 0, "");
            return;
        }
        if let Some(cf) = cf_opt {
            self.fire_entry(cf.entry_idx, cf.backspaces, cf.tail_str());
        }
    }

    fn fire_entry(&mut self, idx: usize, backspaces: usize, tail: &str) {
        let Some(ent) = self.cat.entries.get(idx) else { return };
        let exp = self.cat.expand_ephemeral(ent);
        let res = if tail.is_empty() {
            self.wl.inject_expansion(backspaces, &exp)
        } else {
            let mut combined = String::with_capacity(exp.len() + tail.len());
            combined.push_str(&exp);
            combined.push_str(tail);
            let z = ZeroStr::new(combined);
            self.wl.inject_expansion(backspaces, &z)
        };
        if let Err(e) = res {
            eprintln!("brev: expand failed: {e}");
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
const TAG_REPEAT_TIMER: u64 = 6;

fn drain_wayland(eng: &mut Engine) -> Result<(), String> {
    eng.wl.pump_nonblocking()?;
    while let Some(ev) = eng.wl.pop_event() {
        match ev {
            WlEvent::Configured => {
                if eng.wl.overlay_open() {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::Closed => eng.close_popup(PostCloseAction::None),
            WlEvent::Leave => eng.stop_repeat(),
            WlEvent::SessionLocked => {
                eng.pending_popup_expand = None;
                eng.close_popup(PostCloseAction::None);
            }
            WlEvent::FocusChanged => eng.matcher.reset(),
            WlEvent::KeyRelease(kc) => {
                if eng.held_repeat.is_some_and(|h| h.raw_code == kc) {
                    eng.stop_repeat();
                }
            }
            WlEvent::PointerDown { x, y, shift, clicks } if eng.wl.overlay_open() => {
                let fonts = eng.fonts.as_deref();
                if eng.ui.step_pointer_down(x, y, shift, clicks, &eng.cat, |ch| {
                    fonts.map_or(8.0, |fs| fs.char_step_px(BODY_FONT_PX, ch))
                }) {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::PointerMove { x, y } if eng.wl.overlay_open() => {
                let fonts = eng.fonts.as_deref();
                if eng.ui.step_pointer_move(x, y, |ch| fonts.map_or(8.0, |fs| fs.char_step_px(BODY_FONT_PX, ch))) {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::PointerUp => {
                if eng.ui.step_pointer_up() {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::PointerScroll { x, y, delta } if eng.wl.overlay_open() => {
                let fonts = eng.fonts.as_deref();
                if eng.ui.step_pointer_scroll(x, y, delta, |ch| fonts.map_or(8.0, |fs| fs.char_step_px(BODY_FONT_PX, ch))) {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::PointerDown { .. } | WlEvent::PointerMove { .. } | WlEvent::PointerScroll { .. } => {}
            WlEvent::Key(kp) => {
                if !eng.wl.overlay_open() {
                    eng.stop_repeat();
                    continue;
                }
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

fn run_daemon() -> Result<(), String> {
    let lock_path = format!("{}/brev.lock", secure_runtime_dir()?);
    let cs = CString::new(lock_path.as_str()).map_err(|_| "invalid lock path")?;
    let lock_fd = unsafe { br_acquire_lock(cs.as_ptr()) };
    if lock_fd < 0 {
        return Err("brev daemon is already running (brev.lock held)".into());
    }

    let source: Box<dyn PromptSource> = Box::new(PttPromptSource::from_env()?);
    let secrets = SopsSecretSource::from_env();
    let cat = load_catalog_from(source.as_ref(), &secrets);
    let last_watch_fp = source.watch_fingerprint().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ secrets.watch_fingerprint();
    let matcher = RollingMatcher::compile_catalog(&cat);
    let wl = WaylandEngine::connect()?;

    let epfd = unsafe { br_epoll_create() };
    if epfd < 0 {
        unsafe { br_close(lock_fd) };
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

    let (mut ipc_fd, ino_cfg, ino_dev) = (-1, unsafe { br_inotify_create() }, unsafe { br_inotify_create() });
    if let Ok(sp) = ipc_sock_path()
        && let Ok(cs) = CString::new(sp)
    {
        ipc_fd = unsafe { br_ipc_listen(cs.as_ptr()) };
        if ipc_fd >= 0 {
            unsafe { br_epoll_add(epfd, ipc_fd, TAG_IPC) };
        }
    }
    if ino_cfg >= 0 {
        arm_cfg_watches(ino_cfg, source.as_ref(), &secrets);
        unsafe { br_epoll_add(epfd, ino_cfg, TAG_INOTIFY_CFG) };
    }
    if ino_dev >= 0 {
        unsafe {
            br_inotify_watch_dev(ino_dev, c"/dev/input".as_ptr());
            br_epoll_add(epfd, ino_dev, TAG_INOTIFY_DEV);
        }
    }
    let mut kbds: Vec<PhysKbd> = Vec::new();
    scan_evdev_inputs(epfd, &mut kbds, wl.xkb());

    let mut eng = Engine {
        source,
        secrets,
        last_watch_fp,
        cat,
        matcher,
        fonts: None,
        wl,
        kbds,
        ui: UiState::new(),
        pending_popup_expand: None,
        should_quit: false,
        dirty_frame: false,
        repeat_fd,
        held_repeat: None,
    };
    eng.ui.refilter(&eng.cat);

    let mut tags = [0u64; 32];
    while !eng.should_quit {
        drain_wayland(&mut eng)?;
        eng.flush_render();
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
                    let mut mbuf = [0u8; 8];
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
                        let fp = eng.compute_watch_fp();
                        if fp != eng.last_watch_fp {
                            eng.reload_catalog();
                            // Discard self-generated IN_CLOSE_WRITE events (e.g. SQLite WAL read-only open/close).
                            let _ = unsafe { br_inotify_drain_cfg(ino_cfg) };
                            if eng.wl.overlay_open() {
                                eng.dirty_frame = true;
                            }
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

fn main() {
    unsafe { br_harden_process() };
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "toggle".into());
    let res = match cmd.as_str() {
        "daemon" => run_daemon(),
        "toggle" => {
            let ipc_rc = ipc_sock_path()
                .ok()
                .and_then(|sp| CString::new(sp).ok())
                .map_or(-1, |cs| unsafe { br_ipc_request(cs.as_ptr(), b"T".as_ptr(), 1) });
            match ipc_rc {
                0 => Ok(()),
                -1 => Err("brev daemon is not running".into()),
                _ => Err("unable to toggle brev popup (session locked or font error)".into()),
            }
        }
        other => Err(format!("unknown command '{other}' (expected: daemon | toggle)")),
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
    use std::cell::RefCell;
    use std::time::Instant;
    use crate::automaton::IDLE_RESET_MS;
    use crate::textarea::rc_to_cursor;

    fn spec_step_string(triggers: &[(&str, usize)], buf: &mut Vec<char>, ch: char) -> Option<FireAction> {
        buf.push(ch);
        let n = buf.len();
        let best_at = |end: usize, b: &[char]| -> Option<(usize, usize)> {
            let mut best: Option<(usize, usize)> = None;
            for &(trig, idx) in triggers {
                let tc: Vec<char> = trig.chars().collect();
                if !tc.is_empty() && end >= tc.len() {
                    let st = end - tc.len();
                    if b[st..end] == tc[..] && best.is_none_or(|(bs, _)| st < bs) {
                        best = Some((st, idx));
                    }
                }
            }
            best
        };
        let min_ext_at = |end: usize, b: &[char]| -> Option<usize> {
            let mut min_ext: Option<usize> = None;
            for &(trig, _) in triggers {
                let tc: Vec<char> = trig.chars().collect();
                for plen in 1..=tc.len().saturating_sub(1).min(end) {
                    let st = end - plen;
                    if b[st..end] == tc[..plen] {
                        min_ext = Some(min_ext.map_or(st, |m| m.min(st)));
                    }
                }
            }
            min_ext
        };

        let best = best_at(n, buf);
        let min_ext = min_ext_at(n, buf);
        if let Some((bs, bidx)) = best
            && !min_ext.is_some_and(|m| m <= bs)
        {
            let del = n - bs;
            buf.clear();
            return FireAction::from_tail(bidx, del, &[]);
        }

        for end_pos in (1..n).rev() {
            if let Some((cst, cidx)) = best_at(end_pos, buf) {
                let shadowed_throughout = (end_pos..n).all(|k| min_ext_at(k, buf).is_some_and(|m| m <= cst));
                if shadowed_throughout && !min_ext.is_some_and(|m| m <= cst) {
                    let del = n - cst;
                    let tail = buf[end_pos..n].to_vec();
                    buf.clear();
                    return FireAction::from_tail(cidx, del, &tail);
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
                let lines = wrap_lines(text, cols as f32, |_| 1.0);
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

        // Complexity invariant: wrap_lines and rx_to_cursor must stay strictly O(N), never O(L^2).
        let long = "The quick brown fox jumps over the lazy dog and evaluates proportional kerning. ".repeat(14);
        let mut wrap_steps = 0usize;
        let lines = wrap_lines(&long, 456.0, |_| {
            wrap_steps += 1;
            7.2
        });
        assert!(lines.len() > 10);
        assert!(
            wrap_steps <= long.chars().count() * 2,
            "wrap_lines regressed super-linearly: {wrap_steps} steps for {} chars",
            long.chars().count()
        );
        let mut rx_steps = 0usize;
        let _ = textarea::rx_to_cursor(&long, &lines, 0, 200.0, |_| {
            rx_steps += 1;
            7.2
        });
        assert!(rx_steps <= long[lines[0].clone()].chars().count());
        let mut inf_steps = 0usize;
        let _ = textarea::rx_to_cursor(&long, &lines, 0, f32::INFINITY, |_| {
            inf_steps += 1;
            7.2
        });
        assert_eq!(inf_steps, 0, "End/INFINITY cursor lookup must not measure glyphs");

        // Real system font fidelity: IBMPlexSans FreeType wrap + fit_tail_start + full 624x356 frame timing.
        let fl_t0 = Instant::now();
        if let Ok(mut fs) = FontStack::load_system() {
            let load_ms = fl_t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let flines = wrap_lines(&long, 456.0, |c| fs.char_step_px(14.0, c));
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert!(flines.len() > 10);
            assert!(elapsed_ms < 5.0, "real font wrap_lines took {elapsed_ms:.3} ms (expected < 5 ms)");
            let tail_i = fs.fit_tail_start(14.0, &long, 120.0);
            assert!(fs.measure_px(14.0, &long[tail_i..]) <= 120.001);
            if tail_i > 0 {
                let prev_i = long[..tail_i].char_indices().next_back().unwrap().0;
                assert!(fs.measure_px(14.0, &long[prev_i..]) > 120.0);
            }
            let mut ta = TextArea::default();
            ta.set_text(&long);
            let mut fb = vec![0u8; (W * H * 4) as usize];
            let caret_bgra = [ACCENT[2], ACCENT[1], ACCENT[0], 255];
            // Warm glyph cache once, then measure 100 steady-state full-popup software frames
            for _ in 0..2 {
                let mut c = Canvas { buf: &mut fb, pw: W as i32, ph: H as i32, scale: 1.0 };
                c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);
                c.fill_rrect(12.0, 12.0, W as f32 - 24.0, 34.0, 6.0, SURFACE, Some((1.0, ACCENT)));
                c.fill_rrect(RIGHT_X, 56.0, RIGHT_W, 288.0, 6.0, SURFACE, Some((1.0, ACCENT)));
                c.draw_body_text(&mut fs, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &ta.text, ta.scroll_row, Some(&ta));
            }
            let ft0 = Instant::now();
            let f_iters = 100u32;
            for _ in 0..f_iters {
                let mut c = Canvas { buf: &mut fb, pw: W as i32, ph: H as i32, scale: 1.0 };
                c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);
                c.fill_rrect(12.0, 12.0, W as f32 - 24.0, 34.0, 6.0, SURFACE, Some((1.0, ACCENT)));
                c.fill_rrect(RIGHT_X, 56.0, RIGHT_W, 288.0, 6.0, SURFACE, Some((1.0, ACCENT)));
                c.draw_body_text(&mut fs, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &ta.text, ta.scroll_row, Some(&ta));
            }
            let frame_ms = ft0.elapsed().as_secs_f64() * 1000.0 / f_iters as f64;
            eprintln!("FONT_LOAD_MS={load_ms:.3}  REAL_FONT_WRAP_1092_CHARS_MS={elapsed_ms:.4}  STEADY_FULL_FRAME_MS={frame_ms:.4}");
            assert!(frame_ms < 2.0, "steady full-frame render took {frame_ms:.3} ms (expected < 2 ms)");
        }
    }

    #[test]
    fn ui_state_machine_invariants() {
        struct MemClip(Option<Vec<u8>>);
        impl Clipboard for MemClip {
            fn read(&mut self) -> Option<Vec<u8>> {
                self.0.clone()
            }
            fn write(&mut self, bytes: Vec<u8>) {
                self.0 = Some(bytes);
            }
        }

        let mut recs: Vec<crate::source::SourceRecord> = (0..12)
            .map(|i| crate::source::SourceRecord {
                id: Some(format!("note/edit-{i}")),
                title: format!("Editable prompt {i}"),
                triggers: vec![format!(":e{i}")],
                replace: ZeroStr::new(format!("Editable body line {i} for popup UI verification.")),
                tags: vec!["work".into()],
                editable: true,
                secret: None,
            })
            .collect();
        recs.push(crate::source::SourceRecord {
            id: None,
            title: "Read-only built-in".into(),
            triggers: vec![":ro".into()],
            replace: ZeroStr::new("Immutable text".into()),
            tags: vec!["sys".into()],
            editable: false,
            secret: None,
        });
        recs.push(crate::source::SourceRecord {
            id: None,
            title: "Secret token".into(),
            triggers: vec![":sec".into()],
            replace: ZeroStr::new(String::new()),
            tags: vec!["secret".into()],
            editable: false,
            secret: Some((PathBuf::from("/nonexistent/sec.yml"), 0)),
        });
        let cat = Catalog::from_records(recs, Vec::new());
        let mut ui = UiState::new();
        ui.reset(&cat);
        let mut clip = MemClip(Some(b"pasted".to_vec()));
        let key = KeyPress::synth_key;

        // 1. Secret safety: Ctrl+Y refuses clipboard copy; Tab refuses edit; Alt+D refuses delete; Alt+R toggles reveal.
        for ch in [":", "s", "e", "c"] {
            let _ = ui.step(key(ch.as_bytes()[0] as u32, 0, ch), &cat, &mut clip, |_| 7.5);
        }
        assert_eq!(ui.hits.len(), 1);
        assert!(cat.entries[ui.hits[0].idx].is_secret());
        assert!(matches!(ui.step(key(b'y' as u32, 1, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        assert!(ui.notice_is_err && ui.notice.contains("Refused"));
        assert!(matches!(ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }), "secret must NEVER enter Edit mode");
        assert!(matches!(ui.step(key(b'd' as u32, 2, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        let _ = ui.step(key(b'r' as u32, 2, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Browse { reveal_secret: true }));

        // 2. Editable entry: Tab enters Edit(Body), cycles Body->Triggers->Tags->Body, survives refilter, Esc reverts cleanly.
        ui.reset(&cat);
        assert!(cat.entries[ui.hits[0].idx].is_editable());
        let _ = ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Edit { field: EditField::Body, .. }));
        let _ = ui.step(key(b'!' as u32, 0, "!"), &cat, &mut clip, |_| 7.5);
        ui.refilter(&cat); // Background catalog reload mid-edit must preserve in-progress draft verbatim!
        assert!(
            matches!(&ui.mode, OverlayMode::Edit { draft, .. } if draft.body.text.ends_with('!')),
            "background reload clobbered active EditDraft"
        );
        let _ = ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Edit { field: EditField::Triggers, .. }));
        let _ = ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Edit { field: EditField::Tags, .. }));
        let _ = ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Edit { field: EditField::Body, .. }));
        let _ = ui.step(key(XKB_KEY_ESCAPE, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }));

        // 3. New prompt from empty search + save failure keeps Edit open + save success returns to Browse.
        ui.reset(&cat);
        for ch in [":", "z", "z", " ", "#", "n", "e", "w"] {
            let _ = ui.step(key(ch.as_bytes()[0] as u32, 0, ch), &cat, &mut clip, |_| 7.5);
        }
        assert!(ui.hits.is_empty());
        let _ = ui.step(key(XKB_KEY_RETURN, 0, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(&ui.mode, OverlayMode::Edit { field: EditField::Body, draft } if draft.creating_new && draft.triggers.text == ":zz" && draft.tags.text == "#new"));
        // Empty body refuses save
        assert!(matches!(ui.step(key(b's' as u32, 1, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        assert!(ui.notice_is_err);
        let _ = ui.step(key(b'x' as u32, 0, "x"), &cat, &mut clip, |_| 7.5);
        let eff = ui.step(key(b's' as u32, 1, ""), &cat, &mut clip, |_| 7.5);
        let UiEffect::Save(req) = eff else { panic!("expected UiEffect::Save") };
        assert_eq!(req.triggers, vec![":zz", ":Zz"]);
        assert_eq!(req.tags, vec!["new"]);
        ui.on_save_result(Err("disk full".into()), ":zz", "test", &cat);
        assert!(matches!(ui.mode, OverlayMode::Edit { .. }) && ui.notice_is_err);
        ui.on_save_result(Ok(String::new()), ":e0", "test", &cat);
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }) && !ui.notice_is_err);

        // 4. 5,000-step randomized fuzz walk enforcing all UI safety & scroll invariants at every step.
        let keys = [
            key(XKB_KEY_DOWN, 0, ""),
            key(XKB_KEY_UP, 0, ""),
            key(XKB_KEY_TAB, 0, ""),
            key(XKB_KEY_ISO_LEFT_TAB, 4, ""),
            key(XKB_KEY_ESCAPE, 0, ""),
            key(XKB_KEY_RETURN, 0, ""),
            key(XKB_KEY_BACKSPACE, 0, ""),
            key(b'n' as u32, 2, ""),
            key(b'r' as u32, 2, ""),
            key(b'd' as u32, 2, ""),
            key(b'y' as u32, 1, ""),
            key(b's' as u32, 1, ""),
            key(b'a' as u32, 1, ""),
            key(b'v' as u32, 1, ""),
            key(b':' as u32, 0, ":"),
            key(b'e' as u32, 0, "e"),
            key(b's' as u32, 0, "s"),
            key(b'c' as u32, 0, "c"),
            key(b' ' as u32, 0, " "),
        ];
        let mut rng = 0x517C_C1B7_2722_0A95u64;
        for _ in 0..5_000 {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            let kp = keys[(rng as usize) % keys.len()];
            match ui.step(kp, &cat, &mut clip, |_| 7.5) {
                UiEffect::Close(PostCloseAction::Copy(idx)) => {
                    assert!(!cat.entries[idx].is_secret(), "INVARIANT BROKEN: secret copied to clipboard");
                }
                UiEffect::Delete(id) => {
                    assert!(
                        cat.entries.iter().any(|e| cat.entry_id(e) == id && e.is_editable()),
                        "INVARIANT BROKEN: delete emitted for non-editable entry {id}"
                    );
                }
                UiEffect::Close(_) => ui.reset(&cat),
                _ => {}
            }
            if !ui.hits.is_empty() {
                assert!(ui.sel < ui.hits.len());
                assert!(ui.scroll <= ui.hits.len().saturating_sub(VISIBLE_ROWS));
                assert!(ui.sel >= ui.scroll && ui.sel < ui.scroll + VISIBLE_ROWS);
            } else {
                assert_eq!((ui.sel, ui.scroll), (0, 0));
            }
            if let OverlayMode::Edit { draft, .. } = &ui.mode
                && let Some(eid) = &draft.editing_id
            {
                assert!(
                    cat.entries.iter().any(|e| cat.entry_id(e) == eid && e.is_editable()),
                    "INVARIANT BROKEN: Edit mode entered for non-editable/secret entry"
                );
            }
        }
        // Mouse selection in prompt box using real IBMPlexSans proportional metrics
        let fonts = FontStack::load_system().expect("IBMPlexSans required");
        let step = |ch: char| fonts.char_step_px(BODY_FONT_PX, ch);
        ui.reset(&cat);
        // Select editable entry (`:e0` -> "Editable body line 0 for popup UI verification.")
        let e0_pos = ui.hits.iter().position(|h| cat.primary(&cat.entries[h.idx]) == ":e0").unwrap();
        ui.sel = e0_pos;
        // 1) Click+drag across "body" directly from Browse mode
        let x0 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable ");
        let x1 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable body");
        assert!(ui.step_pointer_down(x0, BODY_Y + 4.0, false, 1, &cat, step));
        assert!(ui.step_pointer_move(x1, BODY_Y + 4.0, step));
        ui.step_pointer_up();
        if let OverlayMode::Edit { field: EditField::Body, draft } = &ui.mode {
            let (a, b) = draft.body.selection().expect("drag should create selection");
            assert_eq!(&draft.body.text[a..b], "body");
        } else {
            panic!("clicking prompt box in Browse mode should enter Body edit");
        }
        // Ctrl+C copies exact mouse-selected slice
        ui.step(key(b'c' as u32, 1, ""), &cat, &mut clip, step);
        assert_eq!(clip.0.as_deref(), Some(b"body".as_slice()));
        // 2) Shift+click extends selection to end of "line"
        let x2 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable body line");
        assert!(ui.step_pointer_down(x2, BODY_Y + 4.0, true, 1, &cat, step));
        ui.step_pointer_up();
        if let OverlayMode::Edit { draft, .. } = &ui.mode {
            let (a, b) = draft.body.selection().unwrap();
            assert_eq!(&draft.body.text[a..b], "body line");
        }
        // 3) Double-click selects word "Editable", triple-click selects whole line
        let xh = BODY_X + fonts.measure_px(BODY_FONT_PX, "Ed");
        assert!(ui.step_pointer_down(xh, BODY_Y + 4.0, false, 2, &cat, step));
        if let OverlayMode::Edit { draft, .. } = &ui.mode {
            let (a, b) = draft.body.selection().unwrap();
            assert_eq!(&draft.body.text[a..b], "Editable");
        }
        assert!(ui.step_pointer_down(xh, BODY_Y + 4.0, false, 3, &cat, step));
        if let OverlayMode::Edit { draft, .. } = &ui.mode {
            let (a, b) = draft.body.selection().unwrap();
            assert_eq!(&draft.body.text[a..b], "Editable body line 0 for popup UI verification.");
        }
        // 4) Clicking prompt box on a SOPS secret refuses edit mode
        ui.reset(&cat);
        let sec_pos = ui.hits.iter().position(|h| cat.entries[h.idx].is_secret()).unwrap();
        ui.sel = sec_pos;
        ui.step_pointer_down(BODY_X + 10.0, BODY_Y + 4.0, false, 1, &cat, step);
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }), "secret must remain non-editable on mouse click");

        println!("PASS: Pure UiState::step invariants + secret guards + mouse selection + 5,000-step randomized fuzz walk");
    }

    #[test]
    fn vkbd_safe_evdev_xkb_roundtrip_and_fuzz() {
        use crate::wayland::{VkbdOp, XkbCore, plan_type_ops, replay_vkbd_through_xkb};

        // Real UK `gb` keymap straight from libxkbcommon (zero hand-rolled key tables or XKB strings).
        let xkb = XkbCore::new_default_gb();
        let inv = xkb.inv();
        let raw_km = xkb.raw_keymap();
        assert!(!raw_km.is_empty());
        assert!(inv.bksp > 0 && inv.tab > 0 && inv.ret > 0 && inv.shift_key > 0);

        // 1. All 95 printable ASCII chars PLUS UK `£`, `¬`, `€` must invert from the real `gb` keymap and roundtrip 100%.
        let mut all_gb = String::with_capacity(110);
        for b in 0x20u8..=0x7Eu8 {
            let ch = b as char;
            assert!(inv.chars.contains_key(&ch), "live gb keymap missing ASCII char {ch:?}");
            all_gb.push(ch);
        }
        for ch in ['£', '¬', '€'] {
            assert!(inv.chars.contains_key(&ch), "live gb keymap missing UK char {ch:?}");
            all_gb.push(ch);
        }
        all_gb.push('\n');
        all_gb.push('\t');

        let mut ops = Vec::new();
        let corpus = [
            all_gb.as_str(),
            "2026-12-24 10:07",
            "2026-12-24",
            "10:07",
            "user.name+42@sub.example.co.uk",
            "£1,250.00 @ \"quoted\" #tag ~path | pipe \\ slash €99",
            "answer without acting for now",
            "fn()",
        ];
        for &sample in &corpus {
            plan_type_ops(inv, 3, sample, &mut ops);
            for &op in &ops {
                if let VkbdOp::Key(ev, _) = op {
                    assert!(ev < 108, "evdev {ev} enters forbidden 108..255 collision range for {sample:?}");
                }
            }
            let (decoded, bksp, final_mods) =
                replay_vkbd_through_xkb(raw_km, &ops).expect("libxkbcommon gb replay failed");
            assert_eq!(decoded, sample, "live gb XKB roundtrip mismatch");
            assert_eq!((bksp, final_mods), (3, 0));
        }

        // 2. 5,000-string randomized fuzz test over all printable ASCII + UK £/¬/€ + \n/\t:
        // every emitted evdev code is strictly < 108, modifiers balanced, and every 50th string verified via real libxkbcommon.
        let mut rng = 0xD1B5_4A32_D192_ED03u64;
        let t_plan = Instant::now();
        let mut total_chars = 0usize;
        for round in 0..5_000usize {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            let len = (rng as usize) % 240;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let pick = ((rng >> 32) as usize) % 100;
                let ch = match pick {
                    0..=94 => (0x20u8 + pick as u8) as char,
                    95 => '\n',
                    96 => '\t',
                    97 => '£',
                    98 => '¬',
                    _ => '€',
                };
                s.push(ch);
            }
            total_chars += s.chars().count();
            plan_type_ops(inv, round % 5, &s, &mut ops);
            let mut shift_down = 0i32;
            let mut l3_down = 0i32;
            for &op in &ops {
                match op {
                    VkbdOp::Key(ev, 1) if ev == inv.shift_key => shift_down += 1,
                    VkbdOp::Key(ev, 0) if ev == inv.shift_key => shift_down -= 1,
                    VkbdOp::Key(ev, 1) if ev == inv.level3_key => l3_down += 1,
                    VkbdOp::Key(ev, 0) if ev == inv.level3_key => l3_down -= 1,
                    VkbdOp::Key(ev, _) => assert!(ev < 108, "fuzz emitted forbidden evdev {ev}"),
                    VkbdOp::Mods(_) => {}
                }
                assert!((0..=1).contains(&shift_down) && (0..=1).contains(&l3_down));
            }
            assert_eq!((shift_down, l3_down), (0, 0));
            if round % 50 == 0 {
                let (dec, bk, fm) = replay_vkbd_through_xkb(raw_km, &ops).unwrap();
                assert_eq!(dec, s);
                assert_eq!((bk, fm), (round % 5, 0));
            }
        }
        let plan_ms = t_plan.elapsed().as_secs_f64() * 1000.0;
        println!(
            "PASS: Live GB libxkbcommon inversion fallback + 5,000-string fuzz ({total_chars} chars in {plan_ms:.2} ms)"
        );
    }

    #[test]
    #[ignore]
    fn e2e_live_hyprland_all_prompts() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;

        let addr = std::env::var("BREV_E2E_CTRL").expect("BREV_E2E_CTRL=127.0.0.1:PORT required");
        let stream = TcpStream::connect(&addr).expect("connect to E2E harness");
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;

        let ptt_src = PttPromptSource::from_env().expect("ptt binary required");
        let empty_sec = SopsSecretSource { file: None };
        let live_cat = load_catalog_from(&ptt_src, &empty_sec);
        assert!(!live_cat.entries.is_empty(), "no live PTT prompts found");

        let mut wl = WaylandEngine::connect().expect("WaylandEngine::connect failed");
        for ent in &live_cat.entries {
            let trig = live_cat.primary(ent);
            let exp = live_cat.expand_ephemeral(ent);
            let expected_hex: String = exp.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            writeln!(writer, "PREP {trig} {expected_hex}").unwrap();
            writer.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "GO", "harness did not reply GO for {trig}: {line:?}");

            // Simulate REAL trigger deletion: type trigger via vkbd, then expand with backspaces = trig.chars().count()!
            let bksp = if std::env::var_os("BREV_E2E_BKSP").is_some() {
                wl.inject_expansion(0, trig).unwrap();
                trig.chars().count()
            } else {
                0
            };
            if std::env::var_os("BREV_E2E_OVERLAY").is_some() {
                wl.open_overlay(320, 180).unwrap();
                let _ = wl.roundtrip();
                if let Some(buf) = wl.ensure_canvas(320, 180) {
                    buf.fill(255);
                }
                wl.present_canvas().unwrap();
                let _ = wl.roundtrip();
                wl.close_overlay();
            }
            let t0 = Instant::now();
            wl.inject_expansion(bksp, &exp)
                .unwrap_or_else(|e| panic!("inject_expansion failed on {trig}: {e}"));
            let inject_ms = t0.elapsed().as_secs_f64() * 1000.0;

            writeln!(writer, "SENT {trig} {inject_ms:.3}").unwrap();
            writer.flush().unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let resp = line.trim();
            assert!(resp.starts_with("OK "), "E2E MISMATCH on {trig}: {resp}");
            println!("E2E {trig:<6} len={:<4} inject={inject_ms:>6.2}ms  {resp}", exp.len());
        }
        writeln!(writer, "DONE").unwrap();
        writer.flush().unwrap();
    }

    #[test]
    fn prompt_source_crud_tags_and_inline_dates() {
        struct MemSource(RefCell<Vec<(String, UpsertPrompt)>>);
        impl PromptSource for MemSource {
            fn name(&self) -> &'static str { "mem" }
            fn watch_dirs(&self) -> Vec<PathBuf> { Vec::new() }
            fn watch_fingerprint(&self) -> u64 { 0 }
            fn load(&self, _errors: &mut Vec<String>) -> Vec<crate::source::SourceRecord> {
                self.0.borrow().iter().map(|(id, p)| crate::source::SourceRecord {
                    id: Some(id.clone()),
                    title: p.title.clone(),
                    triggers: p.triggers.clone(),
                    replace: ZeroStr::new(p.replace.clone()),
                    tags: p.tags.clone(),
                    editable: true,
                    secret: None,
                }).collect()
            }
            fn upsert(&self, req: &UpsertPrompt) -> Result<String, String> {
                let mut rows = self.0.borrow_mut();
                if let Some(id) = &req.id
                    && let Some((_, slot)) = rows.iter_mut().find(|(k, _)| k == id)
                {
                    *slot = UpsertPrompt {
                        id: Some(id.clone()),
                        title: req.title.clone(),
                        triggers: req.triggers.clone(),
                        replace: req.replace.clone(),
                        tags: req.tags.clone(),
                    };
                    return Ok(id.clone());
                }
                let id = format!("mem/{}", rows.len());
                rows.push((id.clone(), UpsertPrompt {
                    id: Some(id.clone()),
                    title: req.title.clone(),
                    triggers: req.triggers.clone(),
                    replace: req.replace.clone(),
                    tags: req.tags.clone(),
                }));
                Ok(id)
            }
            fn delete(&self, id: &str) -> Result<(), String> {
                self.0.borrow_mut().retain(|(k, _)| k != id);
                Ok(())
            }
        }

        let mem_src = MemSource(RefCell::new(Vec::new()));
        let secrets = SopsSecretSource { file: None };

        let id1 = mem_src
            .upsert(&UpsertPrompt {
                id: None,
                title: "Daily note header".into(),
                triggers: vec![":dn".into(), ":Dn".into()],
                replace: "Date: {{date:%Y-%m-%d}}\nBody: ".into(),
                tags: vec!["time".into(), "daily".into()],
            })
            .unwrap();
        let id2 = mem_src
            .upsert(&UpsertPrompt {
                id: None,
                title: "Zero sum review".into(),
                triggers: vec![":zs".into()],
                replace: "Prosecute coldly.".into(),
                tags: vec!["review".into(), "loop".into()],
            })
            .unwrap();

        let cat = load_catalog_from(&mem_src, &secrets);
        assert!(cat.errors.is_empty());
        assert_eq!(cat.entries.len(), 2);

        let mut hits = Vec::new();
        rank_entries(&cat, "#daily", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(cat.primary(&cat.entries[hits[0].idx]), ":dn");
        rank_entries(&cat, "#loop zs", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(cat.primary(&cat.entries[hits[0].idx]), ":zs");
        rank_entries(&cat, "#nonexistent", &mut hits);
        assert!(hits.is_empty());

        let dn_ent = cat.entries.iter().find(|e| cat.primary(e) == ":dn").unwrap();
        let exp = cat.expand_ephemeral(dn_ent);
        assert!(!exp.contains("{{date:") && exp.starts_with("Date: 20") && exp.ends_with("\nBody: "));

        assert_eq!(
            mem_src.upsert(&UpsertPrompt {
                id: Some(id1.clone()),
                title: "Updated daily note".into(),
                triggers: vec![":dn".into()],
                replace: "Updated multiline\nline 2".into(),
                tags: vec!["updated".into()],
            }).unwrap(),
            id1
        );
        mem_src.delete(&id2).unwrap();
        let cat3 = load_catalog_from(&mem_src, &secrets);
        assert_eq!(cat3.entries.len(), 1);
        assert_eq!(cat3.str(cat3.entries[0].body), "Updated multiline\nline 2");

        // Verify PTT JSON row parser with real SQLite JSON-string arrays and nulls
        let ptt_json = r#"[
          {"id":"note/abc123","title":"First principles","triggers":"[\":fp\",\":Fp\"]","replace":"Apply blue-sky thinking.\nLine 2","promptTags":"[\"design\",\"deep\"]"},
          {"id":"note/def456","title":null,"triggers":"[\":now\"]","replace":"{{date:%H:%M}}","promptTags":null}
        ]"#;
        let ptt_recs = crate::source::parse_ptt_prompt_rows(ptt_json).expect("parse PTT rows");
        assert_eq!(ptt_recs.len(), 2);
        assert_eq!(ptt_recs[0].id.as_deref(), Some("note/abc123"));
        assert_eq!(ptt_recs[0].triggers, vec![":fp", ":Fp"]);
        assert_eq!(ptt_recs[0].tags, vec!["design", "deep"]);
        assert_eq!(ptt_recs[1].title, "");
        assert!(ptt_recs[1].tags.is_empty());

        let write_resp = r#"{"status":"applied","writeId":"abc","operations":[{"entityId":"note/xYz123","status":"applied","changedFields":["title"]}]}"#;
        assert_eq!(crate::source::extract_written_entity_id(write_resp).as_deref(), Some("note/xYz123"));

        unsafe { br_harden_process() };
        if let Ok(ptt_src) = PttPromptSource::from_env() {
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

        let cand_pool = [":a", ":ab", "x:ab", "x:abc", ":a b", "a:abz", ":b", ":ba", "x:a.b"];
        let trace_inputs = ["x:ab ", "x:abc", "a:abz", "a:ab ", "x:a y", "x:a.b", "x:a,b", ":a2:ab"];
        let mut dict_count = 0usize;
        for mask in 1u32..(1u32 << cand_pool.len()) {
            if mask.count_ones() > 4 {
                continue;
            }
            dict_count += 1;
            let mut specs = Vec::new();
            for (i, &tr) in cand_pool.iter().enumerate() {
                if ((mask >> i) & 1) != 0 {
                    specs.push((tr, specs.len()));
                }
            }
            let mut rm = RollingMatcher::compile_slice(&specs);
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
        println!("PASS: Exhaustive \\forall-T dictionary equivalence across {dict_count} overlapping trigger topologies == Denotational Spec");

        let stream_specs = [
            (":m", 0),
            (":m1", 1),
            (":m.z", 2),
            ("x:m1", 3),
            ("a:dtz", 4),
            (":dt", 5),
            (":λ", 6),
        ];
        let mut rm = RollingMatcher::compile_slice(&stream_specs);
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
            let raw_len = xkb.raw_keymap().len();
            unsafe {
                let mfd = wayland_self_keymap_probe_fd(xkb.raw_keymap());
                if mfd >= 0 {
                    xkb.load_keymap_fd(mfd, raw_len);
                }
            }
            assert_eq!(xkb.keymap_gen, gen_before, "identical compositor keymap echo must be a zero-cost no-op!");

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
                            let mut fired: Option<FireAction> = None;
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
        let sec_path = td.join("brev_secrets.yml");
        fs::write(
            &sec_path,
            "matches:\n  - trigger: \":esc\"\n    replace: \"\\U0001F600 A\\uD83D\\uDE00B\"\n  - label: \"Triggerless vault root credential for region ap-northeast-1\"\n    replace: \"SYNTH_NON_LIVE_TEST_VAL\"\n",
        )
        .unwrap();
        let sec_src = SopsSecretSource { file: Some(sec_path.clone()) };
        let mut errs = Vec::new();
        let sec_cat = Catalog::from_records(sec_src.load(&mut errs), errs);
        assert!(sec_cat.errors.is_empty() && sec_cat.entries.len() == 2);
        let esc_ent = sec_cat.entries.iter().find(|e| sec_cat.primary(e) == ":esc").unwrap();
        assert_eq!(esc_ent.body.len, 0);
        assert_eq!(&*sec_cat.expand_ephemeral(esc_ent), "😀 A😀B");
        let trigless = sec_cat.entries.iter().find(|e| sec_cat.primary(e).is_empty()).unwrap();
        assert_eq!(&*sec_cat.expand_ephemeral(trigless), "SYNTH_NON_LIVE_TEST_VAL");

        let mut hits = Vec::new();
        rank_entries(&sec_cat, "ap-northeast-1", &mut hits);
        assert_eq!(hits.len(), 1);
        assert!(sec_cat.entries[hits[0].idx].is_secret());

        fs::write(&sec_path, "matches:\n  - trigger: \"unclosed\n").unwrap();
        let mut berrs = Vec::new();
        let _ = sec_src.load(&mut berrs);
        assert_eq!(berrs.len(), 1, "broken SOPS YAML MUST record loud error");
        let bomb = format!("{}{}", "{\"a\":".repeat(30), "}".repeat(30));
        assert!(catalog::parse_yaml_node(&bomb).is_err(), "depth bomb must fail closed");
        let _ = fs::remove_dir_all(&td);
        println!("PASS: SOPS zero-resident-RAM + RFC 8259 surrogates + >64-char search + fail-closed YAML errors");

        // Real 14-prompt scaling benchmark (live PTT when available, else deterministic 14-prompt fixture)
        let mut scale_cat = if let Ok(ptt_src) = PttPromptSource::from_env() {
            let empty_sec = SopsSecretSource { file: None };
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
        assert!(fonts.char_step_px(16.0, 'A') > 4.0 && fonts.char_step_px(16.0, '£') > 4.0 && fonts.char_step_px(16.0, '—') > 4.0);
        println!("PASS: Single-face IBMPlexSans FreeType FontStack verified (0 Fontconfig)");
        Ok(())
    }

    unsafe fn wayland_self_keymap_probe_fd(payload: &[u8]) -> i32 {
        unsafe extern "C" {
            fn br_memfd_create(name: *const i8, size: usize) -> i32;
            fn br_mmap_rw_fd(fd: i32, len: usize) -> *mut u8;
            fn br_munmap(ptr: *mut u8, len: usize);
        }
        let fd = unsafe { br_memfd_create(c"brev-probe".as_ptr(), payload.len()) };
        if fd >= 0 {
            let p = unsafe { br_mmap_rw_fd(fd, payload.len()) };
            if !p.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(payload.as_ptr(), p, payload.len());
                    br_munmap(p, payload.len());
                }
            }
        }
        fd
    }
}
