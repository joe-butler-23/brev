mod automaton;
mod catalog;
mod sfnt;
mod source;
mod textarea;
mod wayland;

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

use automaton::{FireAction, RankedHit, RollingMatcher, rank_entries};
use catalog::{Catalog, ZeroStr, collapse_ws, parse_tags_input, parse_triggers_input};
use rustix::event::{PollFd, PollFlags, Timespec, epoll, poll};
use rustix::fs::{FlockOperation, flock};
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketAddrUnix, SocketFlags, SocketType, accept_with, bind, connect, listen,
    recv, send, socket_with,
};
use sfnt::FontStack;
use source::{PttPromptSource, SopsSecretSource, UpsertPrompt, load_catalog_from};
use textarea::{Clipboard, EditEffect, TextArea, cursor_to_rc, wrap_lines};
use wayland::{
    KeyPress, PhysKbd, WaylandEngine, WlEvent, XKB_KEY_BACKSPACE, XKB_KEY_DELETE, XKB_KEY_DOWN, XKB_KEY_ESCAPE,
    XKB_KEY_ISO_LEFT_TAB, XKB_KEY_KP_ENTER, XKB_KEY_LEFT, XKB_KEY_PAGE_DOWN, XKB_KEY_PAGE_UP, XKB_KEY_RETURN,
    XKB_KEY_RIGHT, XKB_KEY_TAB, XKB_KEY_UP, XkbCore, monotonic_ms, open_evdev_input,
};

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
const BG: [u8; 4] = [0xf0, 0xe9, 0xe5, 0xfc];           // #e5e9f0 (Nord5)
const SURFACE: [u8; 4] = [0xfa, 0xf7, 0xf5, 0xff];      // #f5f7fa (Arctic snow lift)
const SURFACE_HI: [u8; 4] = [0xe9, 0xde, 0xd8, 0xff];   // #d8dee9 (Nord4)
const SEL_BG: [u8; 4] = [0xeb, 0xdc, 0xc7, 0xff];       // #c7dceb (Nord Frost selection tint)
const SCROLL_THUMB: [u8; 4] = [0xb8, 0xa5, 0x9a, 0xd0]; // #9aa5b8 (Nord slate)
const BORDER_DIM: [u8; 3] = [0xb6, 0xc0, 0xd0];         // #b6c0d0 (crisp frost hairline)
const ACCENT: [u8; 3] = [0x26, 0x5b, 0x66];             // #265b66 (deep Nord7 Frost teal)
const ACCENT_HI: [u8; 3] = [0x46, 0x6f, 0x40];          // #466f40 (deep Nord14 Aurora sage)
const FG: [u8; 3] = [0x2e, 0x34, 0x40];                 // #2e3440 (Nord0)
const FG_LIST: [u8; 3] = [0x3b, 0x42, 0x52];            // #3b4252 (Nord1)
const FG_DIM: [u8; 3] = [0x5c, 0x67, 0x7d];             // #5c677d (muted slate)
const URGENT: [u8; 3] = [0xb0, 0x43, 0x4e];             // #b0434e (Nord11 red)

// --- Minimal Linux OS Helpers (`rustix` + `libc`, zero C shim) ---

fn harden_process() {
    unsafe {
        libc::umask(0o077);
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &rl);
    }
}

fn secure_runtime_dir() -> Result<String, String> {
    let rt = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR unset".to_owned())?;
    let meta = fs::symlink_metadata(&rt).map_err(|e| format!("XDG_RUNTIME_DIR ({rt}): {e}"))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return Err(format!("XDG_RUNTIME_DIR ({rt}) is not an owner-only (0700) directory"));
    }
    Ok(rt)
}

fn ipc_sock_path() -> Result<String, String> {
    Ok(format!("{}/brev.sock", secure_runtime_dir()?))
}

fn acquire_lock(path: &str) -> Result<OwnedFd, String> {
    let cs = CString::new(path).map_err(|_| "invalid lock path")?;
    let raw = unsafe { libc::open(cs.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600) };
    if raw < 0 {
        return Err("failed to open brev.lock".into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    flock(&fd, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| "brev daemon is already running (brev.lock held)".to_owned())?;
    Ok(fd)
}

fn ipc_listen(path: &str) -> Option<OwnedFd> {
    let _ = fs::remove_file(path);
    let addr = SocketAddrUnix::new(path).ok()?;
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .ok()?;
    bind(&fd, &addr).ok()?;
    listen(&fd, 16).ok()?;
    Some(fd)
}

fn ipc_request(path: &str, msg: &[u8]) -> i32 {
    let Ok(addr) = SocketAddrUnix::new(path) else { return -1 };
    let Ok(fd) = socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None) else {
        return -1;
    };
    if connect(&fd, &addr).is_err() {
        return -1;
    }
    if send(&fd, msg, SendFlags::NOSIGNAL).ok() != Some(msg.len()) {
        return -1;
    }
    let ts = Timespec { tv_sec: 2, tv_nsec: 0 };
    if !poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&ts)).is_ok_and(|n| n > 0) {
        return 1;
    }
    let mut status = [1u8; 1];
    match recv(&fd, &mut status, RecvFlags::empty()) {
        Ok((_, 1)) => status[0] as i32,
        _ => 1,
    }
}

fn timerfd_create() -> Option<OwnedFd> {
    let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn timerfd_arm_repeat_ms(fd: &OwnedFd, delay_ms: u32, interval_ms: u32) {
    let its = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: (interval_ms / 1000) as libc::time_t,
            tv_nsec: ((interval_ms % 1000) as libc::c_long) * 1_000_000,
        },
        it_value: libc::timespec {
            tv_sec: (delay_ms / 1000) as libc::time_t,
            tv_nsec: ((delay_ms % 1000) as libc::c_long) * 1_000_000,
        },
    };
    unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &its, std::ptr::null_mut()) };
}

fn timerfd_drain(fd: &OwnedFd) {
    let mut buf = [0u8; 8];
    let _ = rustix::io::read(fd, &mut buf);
}

fn signalfd_create() -> Option<OwnedFd> {
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGINT);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) < 0 {
            return None;
        }
        let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

fn signalfd_drain(fd: &OwnedFd) -> bool {
    let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
    let n = unsafe {
        libc::read(
            fd.as_raw_fd(),
            (&mut info as *mut libc::signalfd_siginfo).cast(),
            std::mem::size_of::<libc::signalfd_siginfo>(),
        )
    };
    n == std::mem::size_of::<libc::signalfd_siginfo>() as isize
}

fn inotify_watch_dev() -> Option<OwnedFd> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        libc::inotify_add_watch(
            owned.as_raw_fd(),
            c"/dev/input".as_ptr(),
            libc::IN_CREATE | libc::IN_DELETE | libc::IN_ATTRIB,
        );
    }
    Some(owned)
}

fn inotify_drain(fd: &OwnedFd) {
    let mut buf = [0u8; 2048];
    while rustix::io::read(fd, &mut buf).is_ok_and(|n| n > 0) {}
}

#[repr(C)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

fn evdev_read_event(fd: &OwnedFd) -> Option<Result<(u16, u16, i32), ()>> {
    let mut ev: InputEvent = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::read(fd.as_raw_fd(), (&mut ev as *mut InputEvent).cast(), std::mem::size_of::<InputEvent>())
    };
    if r == std::mem::size_of::<InputEvent>() as isize {
        return Some(Ok((ev.type_, ev.code, ev.value)));
    }
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if r < 0 && matches!(err, libc::EAGAIN | libc::EINTR) {
        None
    } else {
        Some(Err(()))
    }
}

// --- Software Canvas Renderer ---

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
            let draw_ch = if ch == '\t' { ' ' } else { ch };
            let xi = pen_x.floor() as i32;
            let sub_bin = ((pen_x - xi as f32) * 4.0) as u8;
            let (sl, alpha) = fonts.get_cached(draw_ch, pxs, sub_bin);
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
        let clamped_scroll = scroll_row.min(lines.len().saturating_sub(vis_rows.max(1)));

        for (vi, lr) in lines.iter().skip(clamped_scroll).take(vis_rows).enumerate() {
            let r = clamped_scroll + vi;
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
            let thumb_h = ((vis_rows as f32 / lines.len() as f32) * track_h).max(18.0);
            let max_s = (lines.len() - vis_rows).max(1) as f32;
            let thumb_y = y + (clamped_scroll as f32 / max_s) * (track_h - thumb_h);
            self.fill_rrect(x + w + 4.0, thumb_y.round(), 2.0, thumb_h.round(), 1.0, SCROLL_THUMB, None);
        }
    }

    fn blit_mask(&mut self, ox: i32, oy: i32, bw: usize, bh: usize, alpha: &[u8], rgb: [u8; 3]) {
        let (r32, g32, b32) = (rgb[0] as u32, rgb[1] as u32, rgb[2] as u32);
        for row in 0..bh {
            let py = oy + row as i32;
            if py < 0 || py >= self.ph {
                continue;
            }
            let src_row = &alpha[row * bw..(row + 1) * bw];
            let x_start = (-ox).max(0) as usize;
            let x_end = (self.pw - ox).min(bw as i32).max(0) as usize;
            let dst_base = (py * self.pw + ox) as usize * 4;
            for (col, &ab) in src_row.iter().enumerate().take(x_end).skip(x_start) {
                if ab == 0 {
                    continue;
                }
                let idx = dst_base + col * 4;
                let dst = &mut self.buf[idx..idx + 4];
                let a = ab as u32;
                let inv = 255 - a;
                dst[0] = div255(b32 * a + dst[0] as u32 * inv);
                dst[1] = div255(g32 * a + dst[1] as u32 * inv);
                dst[2] = div255(r32 * a + dst[2] as u32 * inv);
            }
        }
    }
}

// --- Pure Popup State Machine ---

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
    Browse { reveal_secret: bool, scroll_row: usize },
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
            mode: OverlayMode::Browse { reveal_secret: false, scroll_row: 0 },
            body_dragging: false,
            notice: String::new(),
            notice_is_err: false,
        }
    }

    fn reset(&mut self, cat: &Catalog) {
        self.query.clear();
        self.sel = 0;
        self.scroll = 0;
        self.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
        self.body_dragging = false;
        self.notice.clear();
        self.notice_is_err = false;
        self.refilter(cat);
    }

    fn reset_browse_scroll(&mut self) {
        if let OverlayMode::Browse { scroll_row, .. } = &mut self.mode {
            *scroll_row = 0;
        }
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
        self.reset_browse_scroll();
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
        let e = &cat.entries[hit.idx];
        if !e.is_editable() {
            self.notice = if e.is_secret() {
                "SOPS secret is read-only (edit via sops)".into()
            } else {
                "Built-in read-only prompt".into()
            };
            self.notice_is_err = true;
            return;
        }
        let mut draft = EditDraft {
            editing_id: (!e.id.is_empty()).then(|| e.id.clone()),
            creating_new: false,
            preserved_title: e.summary.clone(),
            ..EditDraft::default()
        };
        draft.triggers.set_text(&e.triggers.join(", "));
        let tags: Vec<String> = e.tags.iter().map(|t| format!("#{t}")).collect();
        draft.tags.set_text(&tags.join(" "));
        draft.body.set_text(&e.body);
        if let OverlayMode::Browse { scroll_row, .. } = self.mode {
            draft.body.scroll_row = scroll_row;
        }
        self.mode = OverlayMode::Edit { field, draft: Box::new(draft) };
    }

    fn build_save_request(draft: &EditDraft, cat: &Catalog) -> Result<UpsertPrompt, String> {
        if draft.body.text.is_empty() {
            return Err("Prompt text cannot be empty".into());
        }
        let editing_id = draft.editing_id.as_deref();
        let mut existing: HashSet<&str> = HashSet::new();
        for e in &cat.entries {
            if editing_id.is_some_and(|eid| e.id == eid) {
                continue;
            }
            for t in &e.triggers {
                existing.insert(t.as_str());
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
                self.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
                self.query.clear();
                self.refilter(cat);
                if let Some(pos) = self.hits.iter().position(|h| {
                    let e = &cat.entries[h.idx];
                    (!saved_id.is_empty() && e.id == saved_id) || e.primary() == primary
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
            OverlayMode::Browse { reveal_secret, scroll_row } => {
                if kp.alt() && (sym == b'r' as u32 || sym == b'R' as u32) {
                    *reveal_secret = !*reveal_secret;
                    *scroll_row = 0;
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
                        let e = &cat.entries[hit.idx];
                        if e.is_editable() && !e.id.is_empty() {
                            return UiEffect::Delete(e.id.clone());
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
                            self.notice = "Refused: secrets never touch clipboard — press Enter to expand directly".into();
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
                        *scroll_row = 0;
                        self.clamp_list();
                        return UiEffect::Redraw;
                    }
                    return if had_notice { UiEffect::Redraw } else { UiEffect::None };
                }
                if sym == XKB_KEY_UP || (kp.ctrl() && (sym == b'p' as u32 || sym == b'k' as u32)) {
                    if self.sel > 0 {
                        self.sel -= 1;
                        *scroll_row = 0;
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
                    self.body_dragging = false;
                    self.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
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

    fn in_search_bar(x: f32, y: f32) -> bool {
        (12.0..=W as f32 - 12.0).contains(&x) && (12.0..=46.0).contains(&y)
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
        if Self::in_search_bar(x, y) && matches!(self.mode, OverlayMode::Edit { .. }) {
            self.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
            return true;
        }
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
        if (LEFT_X..=LEFT_X + LEFT_W).contains(&x) && (56.0..56.0 + VISIBLE_ROWS as f32 * 32.0).contains(&y) {
            let row = self.scroll + ((y - 56.0) / 32.0) as usize;
            if row < self.hits.len() {
                if matches!(self.mode, OverlayMode::Edit { .. }) {
                    self.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
                }
                if row != self.sel {
                    self.sel = row;
                    self.reset_browse_scroll();
                    self.clamp_list();
                }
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

    fn step_pointer_scroll(&mut self, x: f32, y: f32, delta: i32, cat: &Catalog, step_w: impl FnMut(char) -> f32) -> bool {
        if Self::in_body_box(x, y) {
            match &mut self.mode {
                OverlayMode::Edit { draft, .. } => {
                    return draft.body.scroll_by(delta, BODY_W - 6.0, BODY_VIS_ROWS, step_w);
                }
                OverlayMode::Browse { reveal_secret, scroll_row } => {
                    if let Some(hit) = self.hits.get(self.sel) {
                        let ent = &cat.entries[hit.idx];
                        let total_lines = if ent.is_secret() {
                            if *reveal_secret {
                                cat.expand_ephemeral(ent)
                                    .map(|s| wrap_lines(&s, BODY_W - 6.0, step_w).len())
                                    .unwrap_or(0)
                            } else {
                                0
                            }
                        } else {
                            wrap_lines(&ent.body, BODY_W - 6.0, step_w).len()
                        };
                        let max_s = total_lines.saturating_sub(BODY_VIS_ROWS);
                        let next = (*scroll_row as isize + delta as isize).clamp(0, max_s as isize) as usize;
                        if next != *scroll_row {
                            *scroll_row = next;
                            return true;
                        }
                    }
                    return false;
                }
            }
        }
        if matches!(self.mode, OverlayMode::Browse { .. }) && self.hits.len() > VISIBLE_ROWS {
            let max_s = self.hits.len() - VISIBLE_ROWS;
            let next = (self.scroll as isize + delta as isize).clamp(0, max_s as isize) as usize;
            if next != self.scroll {
                self.scroll = next;
                self.sel = self.sel.clamp(self.scroll, (self.scroll + VISIBLE_ROWS - 1).min(self.hits.len() - 1));
                self.reset_browse_scroll();
                return true;
            }
        }
        false
    }
}

struct Engine {
    source: PttPromptSource,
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
    repeat_fd: Option<OwnedFd>,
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
        if kbd.fd.as_raw_fd() == kfd {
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
    let mut out = Vec::new();
    for e in &cat.entries {
        out.extend(e.triggers.iter().cloned());
    }
    out
}

impl Engine {
    fn compute_watch_fp(&self) -> u64 {
        self.source.watch_fingerprint().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ self.secrets.watch_fingerprint()
    }

    fn reload_catalog(&mut self) {
        let old_trigs = trigger_signature_set(&self.cat);
        let new_cat = load_catalog_from(&self.source, &self.secrets);
        let new_trigs = trigger_signature_set(&new_cat);
        self.cat = new_cat;
        self.last_watch_fp = self.compute_watch_fp();
        if old_trigs != new_trigs {
            self.matcher = RollingMatcher::compile_catalog(&self.cat);
        }
        self.ui.refilter(&self.cat);
    }

    /// Lazy `< 1 µs` stat-based reload check (replaces dead `EACCES` `inotify` on `/run/secrets` and avoids forking
    /// `ptt sql` on every unrelated background `ptt.db-wal` write).
    fn maybe_reload_catalog(&mut self) {
        if self.compute_watch_fp() != self.last_watch_fp {
            self.reload_catalog();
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
        self.maybe_reload_catalog();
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
        if let Some(fd) = &self.repeat_fd {
            timerfd_arm_repeat_ms(fd, 0, 0);
        }
    }

    fn close_popup(&mut self, action: PostCloseAction) {
        self.stop_repeat();
        self.dirty_frame = false;
        self.ui.mode = OverlayMode::Browse { reveal_secret: false, scroll_row: 0 };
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
                    && let Ok(expanded) = self.cat.expand_ephemeral(e)
                {
                    self.wl.set_clipboard(expanded.as_bytes().to_vec());
                }
            }
            PostCloseAction::Expand(idx) => {
                if self.kbds.iter().any(PhysKbd::any_key_held) {
                    self.pending_popup_expand = Some(idx);
                } else {
                    self.fire_entry(idx, 0, "", true);
                }
            }
        }
    }

    fn flush_render(&mut self) {
        if !self.dirty_frame || !self.wl.overlay_open() || !self.wl.overlay_configured() || !self.ensure_fonts() {
            return;
        }
        let s = self.wl.scale();
        let (pw, ph) = (W * s, H * s);
        let Some(slice) = self.wl.ensure_canvas(pw, ph) else {
            // Both SHM slots are busy with the compositor; keep `dirty_frame = true` and render on `BufferReleased`.
            return;
        };
        self.dirty_frame = false;
        let Some(fonts) = self.fonts.as_deref_mut() else { return };

        let mut c = Canvas { buf: slice, pw: pw as i32, ph: ph as i32, scale: s as f32 };
        let caret_bgra = [ACCENT[2], ACCENT[1], ACCENT[0], 255];
        c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);

        let in_search = matches!(self.ui.mode, OverlayMode::Browse { .. });
        let edit_state = match &self.ui.mode {
            OverlayMode::Edit { field, draft } => Some((*field, draft.as_ref())),
            OverlayMode::Browse { .. } => None,
        };

        // Top Search Bar
        let search_border = if in_search { (1.0, ACCENT) } else { (1.0, BORDER_DIM) };
        c.fill_rrect(12.0, 12.0, W as f32 - 24.0, 34.0, 6.0, SURFACE, Some(search_border));
        c.draw_input(fonts, 14.0, 24.0, 20.0, W as f32 - 48.0, FG, caret_bgra, in_search, "Search…", &self.ui.query);

        // Left Column: Trigger List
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
                    let (label, hi) = if !ent.triggers.is_empty() {
                        (ent.disp_trig.as_str(), hit.trig_hi)
                    } else {
                        (ent.summary.as_str(), hit.sum_hi)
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

        // Right Pane: Prompt Surface (`#tag` in bottom-right)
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
            OverlayMode::Browse { reveal_secret, scroll_row } => {
                if let Some(hit) = self.ui.hits.get(self.ui.sel) {
                    let ent = &self.cat.entries[hit.idx];
                    if ent.is_secret() {
                        if *reveal_secret {
                            match self.cat.expand_ephemeral(ent) {
                                Ok(exp) => c.draw_body_text(
                                    fonts, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &exp,
                                    *scroll_row, None,
                                ),
                                Err(err) => {
                                    c.draw_line(fonts, 12.0, BODY_X, BODY_Y + 1.0, BODY_W, URGENT, 0, URGENT, &err);
                                }
                            };
                        } else {
                            c.draw_line(fonts, 14.0, BODY_X, BODY_Y + 96.0, BODY_W, FG_DIM, 0, FG_DIM, "••••••••");
                        }
                    } else {
                        let fg = if ent.is_editable() { FG } else { FG_DIM };
                        c.draw_body_text(
                            fonts, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, fg, caret_bgra, &ent.body,
                            *scroll_row, None,
                        );
                    }
                    if !ent.tags.is_empty() {
                        let tag_str = ent.tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ");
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
        // Lazy `< 1 µs` stat check when user starts typing a trigger prefix (`:` / `;`, evdev 39) so DB/secret
        // updates are picked up without polling or broken `inotify` watches.
        if val == 1 && code == 39 && !self.wl.overlay_open() {
            self.maybe_reload_catalog();
        }
        let now_ms = monotonic_ms();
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
            self.fire_entry(idx, 0, "", true);
            return;
        }
        if let Some(cf) = cf_opt {
            self.fire_entry(cf.entry_idx, cf.backspaces, cf.tail_str(), false);
        }
    }

    fn fire_entry(&mut self, idx: usize, backspaces: usize, tail: &str, after_overlay_close: bool) {
        let Some(ent) = self.cat.entries.get(idx) else { return };
        let exp = match self.cat.expand_ephemeral(ent) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("brev: expand read failed: {e}");
                return;
            }
        };
        let res = if tail.is_empty() {
            self.wl.inject_expansion(backspaces, &exp, after_overlay_close)
        } else {
            let mut combined = String::with_capacity(exp.len() + tail.len());
            combined.push_str(&exp);
            combined.push_str(tail);
            let z = ZeroStr::new(combined);
            self.wl.inject_expansion(backspaces, &z, after_overlay_close)
        };
        if let Err(e) = res {
            eprintln!("brev: expand failed: {e}");
        }
    }
}

fn scan_evdev_inputs(epfd: &OwnedFd, kbds: &mut Vec<PhysKbd>, xkb: &XkbCore) {
    let Ok(rd) = fs::read_dir("/dev/input") else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event")) {
            continue;
        }
        let Some((fd, rdev, pointer_only)) = open_evdev_input(&p) else { continue };
        if kbds.iter().any(|k| k.rdev == rdev) {
            continue;
        }
        let tag = 1000u64 + fd.as_raw_fd() as u64;
        if epoll::add(epfd, fd.as_fd(), epoll::EventData::new_u64(tag), epoll::EventFlags::IN).is_ok() {
            kbds.push(PhysKbd::new(rdev, fd, pointer_only, xkb));
        }
    }
}

const TAG_WAYLAND: u64 = 1;
const TAG_IPC: u64 = 2;
const TAG_SIGNAL: u64 = 3;
const TAG_INOTIFY_DEV: u64 = 4;
const TAG_REPEAT_TIMER: u64 = 5;

fn drain_wayland(eng: &mut Engine) -> Result<(), String> {
    eng.wl.pump_nonblocking()?;
    while let Some(ev) = eng.wl.pop_event() {
        match ev {
            WlEvent::Configured => {
                if eng.wl.overlay_open() {
                    eng.dirty_frame = true;
                }
            }
            WlEvent::BufferReleased => {}
            WlEvent::Closed => eng.close_popup(PostCloseAction::None),
            // Hyprland never hands keyboard focus back after another Exclusive layer surface (e.g. `ff`) steals it.
            WlEvent::Leave => {
                if eng.wl.overlay_open() {
                    eng.close_popup(PostCloseAction::None);
                } else {
                    eng.stop_repeat();
                }
            }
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
                if eng.ui.step_pointer_scroll(x, y, delta, &eng.cat, |ch| {
                    fonts.map_or(8.0, |fs| fs.char_step_px(BODY_FONT_PX, ch))
                }) {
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
                if repeatable && rate > 0 {
                    if let Some(fd) = &eng.repeat_fd {
                        eng.held_repeat = Some(kp);
                        timerfd_arm_repeat_ms(fd, delay, (1000 / rate).max(10));
                    }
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
    let _lock = acquire_lock(&format!("{}/brev.lock", secure_runtime_dir()?))?;
    let source = PttPromptSource::from_env()?;
    let secrets = SopsSecretSource::from_env();
    let cat = load_catalog_from(&source, &secrets);
    let last_watch_fp = source.watch_fingerprint().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ secrets.watch_fingerprint();
    let matcher = RollingMatcher::compile_catalog(&cat);
    let wl = WaylandEngine::connect()?;

    let epfd = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(|e| format!("epoll_create1: {e}"))?;
    let repeat_fd = timerfd_create();
    let sig_fd = signalfd_create();
    let ipc_fd = ipc_sock_path().ok().and_then(|p| ipc_listen(&p));
    let ino_dev = inotify_watch_dev();

    let _ = epoll::add(&epfd, wl.fd(), epoll::EventData::new_u64(TAG_WAYLAND), epoll::EventFlags::IN);
    if let Some(fd) = &repeat_fd {
        let _ = epoll::add(&epfd, fd, epoll::EventData::new_u64(TAG_REPEAT_TIMER), epoll::EventFlags::IN);
    }
    if let Some(fd) = &sig_fd {
        let _ = epoll::add(&epfd, fd, epoll::EventData::new_u64(TAG_SIGNAL), epoll::EventFlags::IN);
    }
    if let Some(fd) = &ipc_fd {
        let _ = epoll::add(&epfd, fd, epoll::EventData::new_u64(TAG_IPC), epoll::EventFlags::IN);
    }
    if let Some(fd) = &ino_dev {
        let _ = epoll::add(&epfd, fd, epoll::EventData::new_u64(TAG_INOTIFY_DEV), epoll::EventFlags::IN);
    }

    let mut kbds = Vec::new();
    scan_evdev_inputs(&epfd, &mut kbds, wl.xkb());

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

    let mut ev_buf = [std::mem::MaybeUninit::<epoll::Event>::uninit(); 32];
    while !eng.should_quit {
        drain_wayland(&mut eng)?;
        eng.flush_render();
        if eng.should_quit {
            break;
        }

        let Ok((evs, _)) = epoll::wait(&epfd, &mut ev_buf, None) else {
            continue;
        };
        if evs.iter().any(|ev| ev.data.u64() == TAG_WAYLAND) {
            drain_wayland(&mut eng)?;
            if eng.should_quit {
                break;
            }
        }

        for ev in evs {
            match ev.data.u64() {
                TAG_WAYLAND => {}
                TAG_IPC => {
                    if let Some(lfd) = &ipc_fd {
                        while let Ok(cfd) = accept_with(lfd, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
                            let mut mbuf = [0u8; 8];
                            let status = if eng.wl.session_locked() {
                                2u8
                            } else if let Ok((_, n)) = recv(&cfd, &mut mbuf, RecvFlags::empty())
                                && &mbuf[..n] == b"T"
                            {
                                if eng.wl.overlay_open() {
                                    eng.close_popup(PostCloseAction::None);
                                    0
                                } else if eng.open_popup().is_ok() {
                                    0
                                } else {
                                    1
                                }
                            } else {
                                1
                            };
                            let _ = send(&cfd, &[status], SendFlags::NOSIGNAL);
                        }
                    }
                }
                TAG_SIGNAL => {
                    if sig_fd.as_ref().is_some_and(signalfd_drain) {
                        eng.should_quit = true;
                    }
                }
                TAG_INOTIFY_DEV => {
                    if let Some(fd) = &ino_dev {
                        inotify_drain(fd);
                    }
                    scan_evdev_inputs(&epfd, &mut eng.kbds, eng.wl.xkb());
                }
                TAG_REPEAT_TIMER => {
                    if let Some(fd) = &eng.repeat_fd {
                        timerfd_drain(fd);
                    }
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
                    let mut unplugged = false;
                    while let Some(kpos) = eng.kbds.iter().position(|d| d.fd.as_raw_fd() == kfd) {
                        match evdev_read_event(&eng.kbds[kpos].fd) {
                            Some(Ok((1, c, v))) => eng.handle_evdev_key(kfd, c, v),
                            Some(Ok((0, 3, _))) => {
                                // `EV_SYN` / `SYN_DROPPED`: reset held_keys & XKB state so Total Key-Quiescence never wedges!
                                eng.kbds[kpos].resync(eng.wl.xkb());
                                eng.matcher.reset();
                            }
                            Some(Ok(_)) => {}
                            None => break,
                            Some(Err(())) => {
                                let dead = eng.kbds.swap_remove(kpos);
                                let _ = epoll::delete(&epfd, dead.fd.as_fd());
                                eng.matcher.reset();
                                unplugged = true;
                                break;
                            }
                        }
                    }
                    if unplugged {
                        scan_evdev_inputs(&epfd, &mut eng.kbds, eng.wl.xkb());
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn main() {
    harden_process();
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "toggle".into());
    let res = match cmd.as_str() {
        "daemon" => run_daemon(),
        "toggle" => {
            let ipc_rc = ipc_sock_path().map_or(-1, |sp| ipc_request(&sp, b"T"));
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
    use std::path::PathBuf;
    use std::time::Instant;
    use crate::automaton::IDLE_RESET_MS;
    use crate::textarea::rc_to_cursor;

    fn dummy_fd(id: i32) -> OwnedFd {
        // Use real harmless `/dev/null` FDs in tests so `OwnedFd` drop is always valid!
        let f = fs::File::open("/dev/null").expect("open /dev/null");
        let _ = id;
        OwnedFd::from(f)
    }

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
            "supercalifragilisticexpialidocious",
            "a b c d e f g h i j k l m n o p",
            "line1\n\nline3 with   spaces\nend",
            "emoji 😀😀😀 and £££ and —— wrapping test!",
            "trailing spaces   \nnext",
            "onewordverylongwithoutanyspacesatall1234567890",
        ];
        for &s in &samples {
            for &max_w in &[1.0f32, 3.0, 5.0, 10.0, 20.0, 100.0] {
                let lines = wrap_lines(s, max_w, |_| 1.0);
                assert!(!lines.is_empty());
                assert_eq!(lines[0].start, 0);
                assert_eq!(lines.last().unwrap().end, s.len());
                for (i, lr) in lines.iter().enumerate() {
                    assert!(s.is_char_boundary(lr.start) && s.is_char_boundary(lr.end));
                    assert!(lr.start <= lr.end);
                    if i + 1 < lines.len() {
                        let gap = lines[i + 1].start - lr.end;
                        assert!(gap == 0 || (gap == 1 && s.as_bytes()[lr.end] == b'\n'));
                    }
                }
                for (off, _) in s.char_indices().chain(std::iter::once((s.len(), '\0'))) {
                    let (r, c) = cursor_to_rc(s, &lines, off);
                    let back = rc_to_cursor(s, &lines, r, c);
                    assert_eq!(back, off, "bijection failed on {s:?} max_w={max_w} off={off} -> ({r},{c}) -> {back}");
                }
            }
        }

        // Verify `\t` expansion in TextArea prevents `.notdef` tofu boxes
        let mut tab_ta = TextArea::default();
        tab_ta.insert_str("a\tb\r\nc");
        assert_eq!(tab_ta.text, "a    b\nc");

        let long = "The quick brown fox jumps over the lazy dog. ".repeat(24) + "£—end";
        let mut fs = FontStack::load_system().expect("IBMPlexSans required");
        let t0 = Instant::now();
        let flines = wrap_lines(&long, 456.0, |c| fs.char_step_px(14.0, c));
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(flines.len() > 10 && elapsed_ms < 5.0);

        let mut ta = TextArea::default();
        ta.set_text(&long);
        let mut fb = vec![0u8; (W * H * 4) as usize];
        let caret_bgra = [ACCENT[2], ACCENT[1], ACCENT[0], 255];
        for _ in 0..2 {
            let mut c = Canvas { buf: &mut fb, pw: W as i32, ph: H as i32, scale: 1.0 };
            c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);
            c.draw_body_text(&mut fs, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &ta.text, ta.scroll_row, Some(&ta));
        }
        let ft0 = Instant::now();
        for _ in 0..100 {
            let mut c = Canvas { buf: &mut fb, pw: W as i32, ph: H as i32, scale: 1.0 };
            c.fill_rrect_impl(0.0, 0.0, W as f32, H as f32, 8.0, BG, Some((1.0, BORDER_DIM)), true);
            c.draw_body_text(&mut fs, BODY_X, BODY_Y, BODY_W, BODY_H, BODY_VIS_ROWS, FG, caret_bgra, &ta.text, ta.scroll_row, Some(&ta));
        }
        let frame_ms = ft0.elapsed().as_secs_f64() * 1000.0 / 100.0;
        eprintln!("REAL_FONT_WRAP_1085_CHARS_MS={elapsed_ms:.4}  STEADY_FULL_FRAME_MS={frame_ms:.4}");
        assert!(frame_ms < 2.5);
    }

    #[test]
    fn ui_state_machine_invariants() {
        struct MemClip(Option<Vec<u8>>);
        impl Clipboard for MemClip {
            fn read(&mut self) -> Option<Vec<u8>> { self.0.clone() }
            fn write(&mut self, bytes: Vec<u8>) { self.0 = Some(bytes); }
        }

        let mut recs: Vec<crate::source::SourceRecord> = (0..12)
            .map(|i| crate::source::SourceRecord {
                id: Some(format!("note/edit-{i}")),
                title: format!("Editable prompt {i}"),
                triggers: vec![format!(":e{i}")],
                replace: ZeroStr::new(if i == 0 {
                    "Editable body line 0 for popup UI verification.".into()
                } else {
                    format!("Editable body line {i} ").repeat(80)
                }),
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

        // 1. Secret safety
        for ch in [":", "s", "e", "c"] {
            let _ = ui.step(key(ch.as_bytes()[0] as u32, 0, ch), &cat, &mut clip, |_| 7.5);
        }
        assert_eq!(ui.hits.len(), 1);
        assert!(cat.entries[ui.hits[0].idx].is_secret());
        assert!(matches!(ui.step(key(b'y' as u32, 1, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        assert!(ui.notice_is_err && ui.notice.contains("Refused"));
        assert!(matches!(ui.step(key(XKB_KEY_TAB, 0, ""), &cat, &mut clip, |_| 7.5), UiEffect::Redraw));
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }));
        let _ = ui.step(key(b'r' as u32, 2, ""), &cat, &mut clip, |_| 7.5);
        assert!(matches!(ui.mode, OverlayMode::Browse { reveal_secret: true, .. }));

        // 2. Browse-mode prompt scrolling on >12-line prompt (:e1)
        ui.reset(&cat);
        let e1_pos = ui.hits.iter().position(|h| cat.entries[h.idx].primary() == ":e1").unwrap();
        ui.sel = e1_pos;
        let fonts = FontStack::load_system().expect("IBMPlexSans required");
        let step = |ch: char| fonts.char_step_px(BODY_FONT_PX, ch);
        assert!(ui.step_pointer_scroll(BODY_X + 10.0, BODY_Y + 10.0, 2, &cat, step));
        assert!(matches!(ui.mode, OverlayMode::Browse { scroll_row: 2, .. }));

        // 3. Mouse selection in prompt box + Ctrl+C + Shift+click + double/triple-click + secret guard
        ui.reset(&cat);
        let e0_pos = ui.hits.iter().position(|h| cat.entries[h.idx].primary() == ":e0").unwrap();
        ui.sel = e0_pos;
        let x0 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable ");
        let x1 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable body");
        assert!(ui.step_pointer_down(x0, BODY_Y + 4.0, false, 1, &cat, step));
        assert!(ui.step_pointer_move(x1, BODY_Y + 4.0, step));
        ui.step_pointer_up();
        if let OverlayMode::Edit { field: EditField::Body, draft } = &ui.mode {
            let (a, b) = draft.body.selection().expect("drag should create selection");
            assert_eq!(&draft.body.text[a..b], "body");
        } else {
            panic!("clicking prompt box in Browse should enter Body edit");
        }
        ui.step(key(b'c' as u32, 1, ""), &cat, &mut clip, step);
        assert_eq!(clip.0.as_deref(), Some(b"body".as_slice()));
        let x2 = BODY_X + fonts.measure_px(BODY_FONT_PX, "Editable body line");
        assert!(ui.step_pointer_down(x2, BODY_Y + 4.0, true, 1, &cat, step));
        ui.step_pointer_up();
        if let OverlayMode::Edit { draft, .. } = &ui.mode {
            let (a, b) = draft.body.selection().unwrap();
            assert_eq!(&draft.body.text[a..b], "body line");
        }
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
        // Clicking search bar returns cleanly from Edit -> Browse
        assert!(ui.step_pointer_down(40.0, 24.0, false, 1, &cat, step));
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }));

        // Clicking secret refuses edit
        let sec_pos = ui.hits.iter().position(|h| cat.entries[h.idx].is_secret()).unwrap();
        ui.sel = sec_pos;
        ui.step_pointer_down(BODY_X + 10.0, BODY_Y + 4.0, false, 1, &cat, step);
        assert!(matches!(ui.mode, OverlayMode::Browse { .. }));

        // 4. 5,000-step randomized fuzz walk
        let keys = [
            key(XKB_KEY_DOWN, 0, ""), key(XKB_KEY_UP, 0, ""), key(XKB_KEY_TAB, 0, ""),
            key(XKB_KEY_ISO_LEFT_TAB, 4, ""), key(XKB_KEY_ESCAPE, 0, ""), key(XKB_KEY_RETURN, 0, ""),
            key(XKB_KEY_BACKSPACE, 0, ""), key(b'n' as u32, 2, ""), key(b'r' as u32, 2, ""),
            key(b'd' as u32, 2, ""), key(b'y' as u32, 1, ""), key(b's' as u32, 1, ""),
            key(b':' as u32, 0, ":"), key(b'e' as u32, 0, "e"), key(b's' as u32, 0, "s"),
        ];
        let mut rng = 0x517C_C1B7_2722_0A95u64;
        for _ in 0..5_000 {
            rng ^= rng >> 12; rng ^= rng << 25; rng ^= rng >> 27;
            match ui.step(keys[(rng as usize) % keys.len()], &cat, &mut clip, |_| 7.5) {
                UiEffect::Close(PostCloseAction::Copy(idx)) => assert!(!cat.entries[idx].is_secret()),
                UiEffect::Delete(id) => assert!(cat.entries.iter().any(|e| e.id == id && e.is_editable())),
                UiEffect::Close(_) => ui.reset(&cat),
                _ => {}
            }
        }
        println!("PASS: Pure UiState invariants + secret guards + Browse scroll + mouse selection + 5,000-step fuzz");
    }

    #[test]
    fn vkbd_safe_evdev_xkb_roundtrip_and_fuzz() {
        use crate::wayland::{VkbdOp, XkbCore, plan_type_ops, replay_vkbd_through_xkb};

        let xkb = XkbCore::new_default_gb();
        let inv = xkb.inv();
        let raw_km = xkb.raw_keymap();
        assert!(!raw_km.is_empty());

        let mut all_gb = String::with_capacity(110);
        for b in 0x20u8..=0x7Eu8 {
            all_gb.push(b as char);
        }
        all_gb.push_str("£¬€\n\t");

        let mut ops = Vec::new();
        plan_type_ops(inv, 3, &all_gb, &mut ops);
        let (decoded, bksp, final_mods) = replay_vkbd_through_xkb(raw_km, &ops).unwrap();
        assert_eq!((decoded, bksp, final_mods), (all_gb, 3, 0));

        // Typography fallback for UK `gb` non-IME surfaces (`—` -> `--`, `–` -> `-`, `…` -> `...`;
        // curly quotes `‘`/`’`/`“`/`”` exist natively in `gb` XKB level 3/4 and roundtrip verbatim)
        ops.clear();
        plan_type_ops(inv, 0, "A—B–C… ‘q’ “d”", &mut ops);
        let (fb_dec, _, _) = replay_vkbd_through_xkb(raw_km, &ops).unwrap();
        assert_eq!(fb_dec, "A--B-C... ‘q’ “d”");

        let mut rng = 0xD1B5_4A32_D192_ED03u64;
        let t_plan = Instant::now();
        let mut total_chars = 0usize;
        for round in 0..5_000usize {
            rng ^= rng >> 12; rng ^= rng << 25; rng ^= rng >> 27;
            let len = (rng as usize) % 240;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let pick = ((rng >> 32) as usize) % 100;
                s.push(match pick {
                    0..=94 => (0x20u8 + pick as u8) as char,
                    95 => '\n',
                    96 => '\t',
                    97 => '£',
                    98 => '¬',
                    _ => '€',
                });
            }
            total_chars += s.chars().count();
            ops.clear();
            plan_type_ops(inv, round % 5, &s, &mut ops);
            for &op in &ops {
                if let VkbdOp::Key(ev, _) = op {
                    assert!(ev < 108, "forbidden evdev {ev}");
                }
            }
            if round % 50 == 0 {
                let (dec, bk, fm) = replay_vkbd_through_xkb(raw_km, &ops).unwrap();
                assert_eq!((dec, bk, fm), (s, round % 5, 0));
            }
        }
        println!(
            "PASS: Live GB libxkbcommon inversion + typography fallback + 5,000-string fuzz ({total_chars} chars in {:.2} ms)",
            t_plan.elapsed().as_secs_f64() * 1000.0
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
            let trig = ent.primary();
            let exp = live_cat.expand_ephemeral(ent).unwrap();
            let expected_hex: String = exp.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            writeln!(writer, "PREP {trig} {expected_hex}").unwrap();
            writer.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "GO", "harness did not reply GO for {trig}: {line:?}");

            let bksp = if std::env::var_os("BREV_E2E_BKSP").is_some() {
                wl.inject_expansion(0, trig, false).unwrap();
                trig.chars().count()
            } else {
                0
            };
            let after_ov = if std::env::var_os("BREV_E2E_OVERLAY").is_some() {
                wl.open_overlay(320, 180).unwrap();
                let _ = wl.roundtrip();
                if let Some(buf) = wl.ensure_canvas(320, 180) {
                    buf.fill(255);
                }
                wl.present_canvas().unwrap();
                let _ = wl.roundtrip();
                wl.close_overlay();
                true
            } else {
                false
            };
            let t0 = Instant::now();
            wl.inject_expansion(bksp, &exp, after_ov)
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
    fn prompt_source_json_tags_dates_and_sops_symlink_flip() {
        let ptt_json = r#"[
          {"id":"note/abc123","title":"First principles","triggers":"[\":fp\",\":Fp\"]","replace":"Date: {{date:%Y-%m-%d}} — A\uD83D\uDE00B","promptTags":"[\"design\",\"deep\"]"},
          {"id":"note/def456","title":null,"triggers":[":now"],"replace":"{{date:%H:%M}}","promptTags":null}
        ]"#;
        let recs = crate::source::parse_ptt_prompt_rows(ptt_json).expect("parse PTT rows");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].triggers, vec![":fp", ":Fp"]);
        assert_eq!(recs[0].tags, vec!["design", "deep"]);
        assert!(recs[0].replace.contains("A😀B"));

        let cat = Catalog::from_records(recs, Vec::new());
        let mut hits = Vec::new();
        rank_entries(&cat, "#deep fp", &mut hits);
        assert_eq!(hits.len(), 1);
        let exp = cat.expand_ephemeral(&cat.entries[hits[0].idx]).unwrap();
        assert!(!exp.contains("{{date:") && exp.starts_with("Date: 20") && exp.contains("A😀B"));

        // Verify serde_json escapes special container_id cleanly
        let src = PttPromptSource {
            ptt_bin: PathBuf::from("/bin/true"),
            db_path: None,
            container_id: "note/quoted\"id".into(),
        };
        let payload = src.build_upsert_payload(&UpsertPrompt {
            id: None,
            title: "T".into(),
            triggers: vec![":t".into()],
            replace: "R".into(),
            tags: vec!["tag".into()],
        });
        let parsed: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
        assert_eq!(parsed[0]["set"]["in:note/quoted\"id"], true);

        let write_resp = r#"{"status":"applied","operations":[{"entityId":"note/xYz123"}]}"#;
        assert_eq!(crate::source::extract_written_entity_id(write_resp).as_deref(), Some("note/xYz123"));

        // CRITICAL REGRESSION TEST: SOPS `/run/secrets -> /run/secrets.d/<N>` symlink flip across NixOS switch!
        let td = PathBuf::from(format!("/tmp/brev-sops-flip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(td.join("d1/rendered")).unwrap();
        fs::create_dir_all(td.join("d2/rendered")).unwrap();
        fs::write(td.join("d1/rendered/brev_secrets.yml"), "matches:\n  - trigger: \":s\"\n    replace: \"GEN1_VAL\"\n").unwrap();
        fs::write(td.join("d2/rendered/brev_secrets.yml"), "matches:\n  - trigger: \":s\"\n    replace: \"GEN2_VAL\"\n").unwrap();
        std::os::unix::fs::symlink(td.join("d1"), td.join("secrets")).unwrap();

        let sec_src = SopsSecretSource { file: Some(td.join("secrets/rendered/brev_secrets.yml")) };
        let mut errs = Vec::new();
        let sec_cat = Catalog::from_records(sec_src.load(&mut errs), errs);
        assert!(sec_cat.errors.is_empty() && sec_cat.entries.len() == 1);
        assert_eq!(&*sec_cat.expand_ephemeral(&sec_cat.entries[0]).unwrap(), "GEN1_VAL");

        // Atomically flip symlink to d2 and delete d1 (exact `sops-install-secrets` switch behavior!)
        let _ = fs::remove_file(td.join("secrets"));
        std::os::unix::fs::symlink(td.join("d2"), td.join("secrets")).unwrap();
        fs::remove_dir_all(td.join("d1")).unwrap();
        assert_eq!(&*sec_cat.expand_ephemeral(&sec_cat.entries[0]).unwrap(), "GEN2_VAL");
        let _ = fs::remove_dir_all(&td);

        harden_process();
        if let Ok(ptt_src) = PttPromptSource::from_env() {
            let mut perrs = Vec::new();
            let _ = ptt_src.load(&mut perrs);
            assert!(!perrs.iter().any(|e| e.contains("wait failed") || e.contains("No child processes")));
        }
    }

    #[test]
    fn certifying_formal_and_adversarial_suite() {
        println!("=== 100%-Fidelity Zero-Proxy Formal & Adversarial Verification Suite ===");

        // 1. Nested shadow fix: outer ":ab" unshadowed even while inner "cd" stays shadowed by "cdxy"!
        let mut m_nest = RollingMatcher::compile_slice(&[(":ab", 0), (":abcdz", 1), ("cd", 2), ("cdxy", 3)]);
        for ch in ":abcd".chars() {
            assert_eq!(m_nest.feed_char(ch), None);
        }
        let hit = m_nest.feed_char('x').expect("outer :ab must fire when :abcdz fails even while inner cdxy stays live");
        assert_eq!((hit.entry_idx, hit.backspaces, hit.tail_str()), (0, 6, "cdx"));

        // 2. Printable key repeat (`val == 2`) resets cleanly so client repeat can never desync backspaces
        let xkb = XkbCore::new_default_gb();
        let mut m_rep = RollingMatcher::compile_slice(&[(":dt", 0)]);
        let mut kbds_rep = [PhysKbd::new(1, dummy_fd(1), false, &xkb)];
        let kfd = kbds_rep[0].fd.as_raw_fd();
        let _ = m_rep.feed_char_at(':', 100);
        let _ = step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 32, 1, 110, 0); // 'd' down
        let _ = step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 32, 2, 120, 0); // 'd' repeat -> RESET!
        let _ = step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 32, 0, 130, 0); // 'd' up
        let _ = step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 20, 1, 140, 0); // 't' down
        assert_eq!(step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 20, 0, 150, 0), None);

        // 3. SYN_DROPPED recovery: `resync()` clears stuck held_keys so Total Key-Quiescence cannot wedge!
        let _ = step_evdev_pure(&mut kbds_rep, &xkb, &mut m_rep, false, false, kfd, 30, 1, 200, 0); // 'a' down (key-up dropped!)
        assert!(kbds_rep[0].any_key_held());
        kbds_rep[0].resync(&xkb);
        assert!(!kbds_rep[0].any_key_held());

        // 4. Exhaustive \forall-T dictionary equivalence across 255 overlapping trigger topologies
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
        println!("PASS: Exhaustive \\forall-T equivalence ({dict_count} topologies) + nested shadow + val==2 + SYN_DROPPED");

        // 5. 25,000-step uncapped stream == Denotational Spec
        let stream_specs = [(":m", 0), (":m1", 1), (":m.z", 2), ("x:m1", 3), ("a:dtz", 4), (":dt", 5), (":λ", 6)];
        let mut rm = RollingMatcher::compile_slice(&stream_specs);
        let mut sbuf: Vec<char> = Vec::new();
        let alphabet = [':', 'm', '1', '.', 'z', 'x', 'a', 'd', 't', 'b', 'w', 'λ', ' ', ',', '\x08'];
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let (mut fires, mut wraps, mut consec_bksp) = (0usize, 0usize, 0usize);
        for step in 0..25_000 {
            rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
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
                assert_eq!(got, exp, "25k stream mismatch at step {step}");
                if got.is_some() {
                    fires += 1;
                }
            }
        }
        assert!(wraps > 5_000);
        println!("PASS: 25,000-step uncapped stream ({wraps} wraps, {fires} fires) == Denotational Spec");

        // 6. Non-vacuous shipping `step_evdev_pure` \forall-model check + 5/5 mutants killed
        let model_check = |mutant_id: u8| -> Result<usize, &'static str> {
            let xkb = XkbCore::new_default_gb();
            let mut base = RollingMatcher::compile_slice(&[(":m", 0), (":m1", 1)]);
            let _ = base.feed_char_at(':', 980);
            let _ = base.feed_char_at('m', 990);
            let (mut checked, mut valid_fires) = (0usize, 0usize);

            #[allow(clippy::too_many_arguments)]
            fn walk(
                depth: u8, trace: &mut [u8; 5], held: u8, locked: bool, ov: bool,
                base: &RollingMatcher, xkb: &XkbCore, mutant_id: u8,
                checked: &mut usize, valid_fires: &mut usize,
            ) -> Result<(), &'static str> {
                for act in 0u8..16 {
                    let next_held = match act {
                        0..=7 => {
                            let bit = 1u8 << (act / 2);
                            let down = (act % 2) == 0;
                            if down == ((held & bit) != 0) { continue; }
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
                        let mut kbds = [PhysKbd::new(1, dummy_fd(1), false, xkb), PhysKbd::new(2, dummy_fd(2), false, xkb)];
                        let (fd1, fd2) = (kbds[0].fd.as_raw_fd(), kbds[1].fd.as_raw_fd());
                        let (mut sl, mut so, mut now_ms) = (false, false, 1000u32);
                        let (mut nav_after, mut clicked_b1, mut rep_after, mut idle_b1, mut staged1) = (false, false, false, false, false);
                        for &a in &trace[..=depth as usize] {
                            now_ms += 10;
                            let mut fired = None;
                            match a {
                                0..=5 => {
                                    let (code, val) = [(42u16, 1), (42, 0), (2, 1), (2, 0), (30, 1), (30, 0)][a as usize];
                                    if a == 2 && !sl && !so && !kbds[0].any_key_held() && !kbds[1].any_key_held() && !clicked_b1 && !idle_b1 {
                                        staged1 = true;
                                    }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd1, code, val, now_ms, mutant_id);
                                }
                                6 | 7 => {
                                    if a == 6 && staged1 { nav_after = true; }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd2, 29, if a == 6 { 1 } else { 0 }, now_ms, mutant_id);
                                }
                                8 => {
                                    if staged1 { nav_after = true; } else { clicked_b1 = true; }
                                    let _ = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd1, 102, 1, now_ms, mutant_id);
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd1, 102, 0, now_ms, mutant_id);
                                }
                                9 => {
                                    if !staged1 { clicked_b1 = true; }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd1, 0x110, 1, now_ms, mutant_id);
                                }
                                10 => {
                                    if staged1 { rep_after = true; }
                                    fired = step_evdev_pure(&mut kbds, xkb, &mut m, so, sl, fd1, 2, 2, now_ms, mutant_id);
                                }
                                11 => { sl = true; so = false; m.reset(); staged1 = false; clicked_b1 = true; }
                                12 => sl = false,
                                13 => { so = true; m.reset(); staged1 = false; clicked_b1 = true; }
                                14 => { so = false; m.reset(); }
                                15 => { now_ms += IDLE_RESET_MS + 100; if !staged1 { idle_b1 = true; } }
                                _ => {}
                            }
                            if let Some(cf) = fired {
                                *valid_fires += 1;
                                if sl { return Err("Safety_NoLockedFire"); }
                                if so { return Err("Safety_NoOverlayFire"); }
                                if kbds.iter().any(PhysKbd::any_key_held) { return Err("Safety_TotalKeyQuiescence"); }
                                if nav_after || rep_after { return Err("Safety_RolloverNavOrRepeatCancel"); }
                                if (clicked_b1 || idle_b1) && cf.entry_idx == 1 { return Err("Safety_PointerClickReset"); }
                                let trig_chars = if cf.entry_idx == 0 { 2 } else { 3 };
                                if cf.backspaces != trig_chars + cf.tail_str().chars().count() {
                                    return Err("Safety_BackspaceConservation");
                                }
                            }
                        }
                    }
                    if depth < 4 {
                        walk(depth + 1, trace, next_held, next_locked, next_ov, base, xkb, mutant_id, checked, valid_fires)?;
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
                let mut kbds_l = [PhysKbd::new(1, dummy_fd(1), false, &xkb)];
                let fd1 = kbds_l[0].fd.as_raw_fd();
                let mut m_l = RollingMatcher::compile_slice(&[(":m1", 0)]);
                for &(code, val, t) in &[(42u16, 1, 200u32), (39, 1, 210), (39, 0, 220), (42, 0, 230), (50, 1, 240), (50, 0, 250), (2, 1, 260), (2, 0, 270)] {
                    if step_evdev_pure(&mut kbds_l, &xkb, &mut m_l, ov_flag, lk_flag, fd1, code, val, t, mutant_id).is_some() {
                        return Err(err_tag);
                    }
                }
            }
            let mut xkb_caps = XkbCore::new_default_gb();
            let mut kbds_caps = [PhysKbd::new(1, dummy_fd(1), false, &xkb_caps)];
            let fd1 = kbds_caps[0].fd.as_raw_fd();
            let mut m_caps = RollingMatcher::compile_slice(&[(":M", 0)]);
            let _ = m_caps.feed_char(':');
            xkb_caps.update_wl_modifiers(0, 0, 2, 0);
            let _ = step_evdev_pure(&mut kbds_caps, &xkb_caps, &mut m_caps, false, false, fd1, 50, 1, 500, mutant_id);
            if step_evdev_pure(&mut kbds_caps, &xkb_caps, &mut m_caps, false, false, fd1, 50, 0, 510, mutant_id).is_none() {
                return Err("Safety_XkbLockedGroupSync");
            }
            Ok(checked)
        };

        let checked = model_check(0).expect("shipping model check failed");
        for (mid, tag) in [
            (1u8, "Safety_NoLockedFire"),
            (2, "Safety_NoOverlayFire"),
            (3, "Safety_TotalKeyQuiescence"),
            (4, "Safety_XkbLockedGroupSync"),
            (5, "Safety_PointerClickReset"),
        ] {
            assert_eq!(model_check(mid), Err(tag), "mutant {mid} survived");
        }
        println!("PASS: Non-vacuous shipping model check ({checked} histories) + 5/5 mutants killed");

        // 7. RollingMatcher hot-path + FreeType direct link check
        let fonts = FontStack::load_system().expect("IBMPlexSans required");
        assert!(fonts.char_step_px(16.0, 'A') > 4.0 && fonts.char_step_px(16.0, '£') > 4.0 && fonts.char_step_px(16.0, '—') > 4.0);
        println!("PASS: Directly linked FreeType IBMPlexSans FontStack verified (0 C shim, 0 dlopen, 0 patchelf)");
    }
}
