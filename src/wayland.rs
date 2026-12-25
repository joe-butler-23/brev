use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::ptr;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, OFlags, fcntl_getfl, fcntl_setfl, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::pipe::{PipeFlags, pipe_with};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum::Value, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as dc_dev, ext_data_control_manager_v1 as dc_mgr,
    ext_data_control_offer_v1 as dc_offer, ext_data_control_source_v1 as dc_src,
};
use wayland_protocols_hyprland::focus_grab::v1::client::{
    hyprland_focus_grab_manager_v1 as fg_mgr, hyprland_focus_grab_v1 as fg,
};
use wayland_protocols_hyprland::lock_notify::v1::client::{
    hyprland_lock_notification_v1 as lock_notif, hyprland_lock_notifier_v1 as lock_mgr,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2 as im_mgr, zwp_input_method_v2 as im,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as vkbd_mgr, zwp_virtual_keyboard_v1 as vkbd,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1 as ft_handle, zwlr_foreign_toplevel_manager_v1 as ft_mgr,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer};
use xkbcommon::xkb;
use zeroize::Zeroize;

use crate::textarea::Clipboard;

pub const XKB_KEY_BACKSPACE: u32 = 0xff08;
pub const XKB_KEY_TAB: u32 = 0xff09;
pub const XKB_KEY_RETURN: u32 = 0xff0d;
pub const XKB_KEY_ESCAPE: u32 = 0xff1b;
pub const XKB_KEY_DELETE: u32 = 0xffff;
pub const XKB_KEY_HOME: u32 = 0xff50;
pub const XKB_KEY_LEFT: u32 = 0xff51;
pub const XKB_KEY_UP: u32 = 0xff52;
pub const XKB_KEY_RIGHT: u32 = 0xff53;
pub const XKB_KEY_DOWN: u32 = 0xff54;
pub const XKB_KEY_PAGE_UP: u32 = 0xff55;
pub const XKB_KEY_PAGE_DOWN: u32 = 0xff56;
pub const XKB_KEY_END: u32 = 0xff57;
pub const XKB_KEY_KP_ENTER: u32 = 0xff8d;
pub const XKB_KEY_SHIFT_L: u32 = 0xffe1;
pub const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;
pub const XKB_KEY_ISO_LEVEL3_SHIFT: u32 = 0xfe03;

const MOD_CTRL: u8 = 1;
const MOD_ALT: u8 = 2;
const MOD_SHIFT: u8 = 4;
const MOD_LOGO: u8 = 8;

const WHEEL_STEP: f64 = 15.0;

#[derive(Clone, Copy)]
pub struct KeyPress {
    pub raw_code: u32,
    pub sym: u32,
    mods: u8,
    utf8_len: u8,
    utf8: [u8; 16],
}

impl KeyPress {
    #[cfg(test)]
    pub fn synth_key(sym: u32, mods: u8, text: &str) -> Self {
        let mut utf8 = [0u8; 16];
        let b = text.as_bytes();
        let n = b.len().min(16);
        utf8[..n].copy_from_slice(&b[..n]);
        Self { raw_code: 0, sym, mods, utf8_len: n as u8, utf8 }
    }
    #[inline]
    pub fn ctrl(&self) -> bool {
        (self.mods & MOD_CTRL) != 0
    }
    #[inline]
    pub fn alt(&self) -> bool {
        (self.mods & MOD_ALT) != 0
    }
    #[inline]
    pub fn shift(&self) -> bool {
        (self.mods & MOD_SHIFT) != 0
    }
    #[inline]
    pub fn logo(&self) -> bool {
        (self.mods & MOD_LOGO) != 0
    }
    #[inline]
    pub fn is_shift_sym(&self) -> bool {
        matches!(self.sym, 0xffe1 | 0xffe2)
    }
    #[inline]
    pub fn is_non_shift_mod_sym(&self) -> bool {
        matches!(self.sym, 0xffe3..=0xffee | 0xfe03)
    }
    #[inline]
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.utf8[..self.utf8_len as usize]).unwrap_or("")
    }
}

#[derive(Clone, Copy, Default)]
struct ModMasks {
    shift: u32,
    ctrl: u32,
    alt: u32,
    logo: u32,
    level3: u32,
    chord: u32,
}

impl ModMasks {
    fn from_keymap(km: &xkb::Keymap) -> Self {
        let bit = |name: &str| {
            let i = km.mod_get_index(name);
            if i == xkb::MOD_INVALID || i >= 32 { 0 } else { 1u32 << i }
        };
        let (shift, ctrl, alt, logo, level3) = (
            bit("Shift"),
            bit("Control"),
            bit("Mod1"),
            bit("Mod4"),
            bit("Mod5"),
        );
        Self { shift, ctrl, alt, logo, level3, chord: ctrl | alt | logo }
    }
}

/// Live inversion of the compositor's XKB keymap (`evdev < 108` safe typing codes only) for `BackSpace` and fallback.
#[derive(Default)]
pub struct KeyMapInv {
    pub chars: HashMap<char, (u32, u32)>,
    pub bksp: u32,
    pub tab: u32,
    pub ret: u32,
    pub shift_key: u32,
    pub shift_mask: u32,
    pub level3_key: u32,
    pub level3_mask: u32,
}

impl KeyMapInv {
    fn from_keymap(km: &xkb::Keymap, mm: ModMasks) -> Self {
        let mut inv = Self {
            chars: HashMap::with_capacity(128),
            shift_mask: mm.shift,
            level3_mask: mm.level3,
            ..Self::default()
        };
        let level_masks = [0u32, mm.shift, mm.level3, mm.shift | mm.level3];
        for ev in 1u32..108 {
            if ev == 15 || ev == 28 || ev == 14 || (71..=83).contains(&ev) || ev == 96 || ev == 98 {
                let syms = km.key_get_syms_by_level(xkb::Keycode::from(ev + 8), 0, 0);
                if syms.len() == 1 {
                    match syms[0].raw() {
                        XKB_KEY_BACKSPACE if inv.bksp == 0 => inv.bksp = ev,
                        XKB_KEY_TAB if inv.tab == 0 => inv.tab = ev,
                        XKB_KEY_RETURN if inv.ret == 0 => inv.ret = ev,
                        _ => {}
                    }
                }
                continue;
            }
            for (lvl, &mod_mask) in level_masks.iter().enumerate() {
                if lvl >= 2 && mm.level3 == 0 {
                    continue;
                }
                let syms = km.key_get_syms_by_level(xkb::Keycode::from(ev + 8), 0, lvl as u32);
                if syms.len() != 1 {
                    continue;
                }
                let sym = syms[0];
                if lvl == 0 {
                    match sym.raw() {
                        XKB_KEY_BACKSPACE if inv.bksp == 0 => inv.bksp = ev,
                        XKB_KEY_TAB if inv.tab == 0 => inv.tab = ev,
                        XKB_KEY_RETURN if inv.ret == 0 => inv.ret = ev,
                        XKB_KEY_SHIFT_L if inv.shift_key == 0 => inv.shift_key = ev,
                        XKB_KEY_ISO_LEVEL3_SHIFT if inv.level3_key == 0 => inv.level3_key = ev,
                        _ => {}
                    }
                }
                let cp = sym.key_char();
                if let Some(ch) = cp
                    && !ch.is_control()
                {
                    inv.chars.entry(ch).or_insert((ev, mod_mask));
                }
            }
        }
        inv
    }
}

pub struct XkbCore {
    ctx: xkb::Context,
    km: Option<xkb::Keymap>,
    wl_st: Option<xkb::State>,
    mod_masks: ModMasks,
    raw_keymap: Vec<u8>,
    inv: KeyMapInv,
    pub keymap_gen: u64,
    wl_locked_mods: u32,
    wl_group: u32,
    pub mod_gen: u64,
}

impl XkbCore {
    pub fn new_lazy() -> Result<Self, String> {
        Ok(Self {
            ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            km: None,
            wl_st: None,
            mod_masks: ModMasks::default(),
            raw_keymap: Vec::new(),
            inv: KeyMapInv::default(),
            keymap_gen: 0,
            wl_locked_mods: 0,
            wl_group: 0,
            mod_gen: 0,
        })
    }

    #[inline]
    pub fn inv(&self) -> &KeyMapInv {
        &self.inv
    }

    #[inline]
    pub fn raw_keymap(&self) -> &[u8] {
        &self.raw_keymap
    }

    pub fn ensure_fallback_gb(&mut self) {
        if self.km.is_some() {
            return;
        }
        if let Some(km) = xkb::Keymap::new_from_names(
            &self.ctx,
            "",
            "",
            "gb",
            "",
            Some("caps:escape".to_owned()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) {
            let mut raw = km.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).into_bytes();
            raw.push(0);
            self.mod_masks = ModMasks::from_keymap(&km);
            self.inv = KeyMapInv::from_keymap(&km, self.mod_masks);
            self.wl_st = Some(xkb::State::new(&km));
            self.raw_keymap = raw;
            self.km = Some(km);
            self.keymap_gen = 1;
        }
    }

    #[cfg(test)]
    pub fn new_default_gb() -> Self {
        let mut s = Self::new_lazy().unwrap();
        s.ensure_fallback_gb();
        s
    }

    pub fn load_keymap_fd(&mut self, fd: OwnedFd, size: usize) {
        if size == 0 {
            return;
        }
        let mut buf = vec![0u8; size];
        if File::from(fd).read_exact_at(&mut buf, 0).is_err() {
            return;
        }
        let trimmed = buf.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        if trimmed == 0 {
            return;
        }
        if self.raw_keymap.len() == trimmed + 1 && self.raw_keymap[..trimmed] == buf[..trimmed] {
            return;
        }
        let Ok(s) = std::str::from_utf8(&buf[..trimmed]) else { return };
        if let Some(km) = xkb::Keymap::new_from_string(&self.ctx, s.to_owned(), xkb::KEYMAP_FORMAT_TEXT_V1, 0) {
            let mut raw = Vec::with_capacity(trimmed + 1);
            raw.extend_from_slice(&buf[..trimmed]);
            raw.push(0);
            self.mod_masks = ModMasks::from_keymap(&km);
            self.inv = KeyMapInv::from_keymap(&km, self.mod_masks);
            self.wl_st = Some(xkb::State::new(&km));
            self.raw_keymap = raw;
            self.km = Some(km);
            self.keymap_gen += 1;
        }
    }

    pub fn update_wl_modifiers(&mut self, dep: u32, lat: u32, lock: u32, group: u32) {
        if let Some(st) = &mut self.wl_st {
            st.update_mask(dep, lat, lock, 0, 0, group);
        }
        if self.wl_locked_mods != lock || self.wl_group != group {
            self.wl_locked_mods = lock;
            self.wl_group = group;
            self.mod_gen += 1;
        }
    }

    pub fn translate_wl_key(&self, evdev_code: u32) -> Option<KeyPress> {
        self.wl_st.as_ref().map(|st| Self::translate(st, self.mod_masks, evdev_code))
    }

    pub fn shift_held(&self) -> bool {
        self.wl_st
            .as_ref()
            .is_some_and(|st| (st.serialize_mods(xkb::STATE_MODS_EFFECTIVE) & self.mod_masks.shift) != 0)
    }

    pub fn new_device_state(&self) -> Option<xkb::State> {
        let km = self.km.as_ref()?;
        let mut st = xkb::State::new(km);
        st.update_mask(0, 0, self.wl_locked_mods, 0, 0, self.wl_group);
        Some(st)
    }

    fn translate(st: &xkb::State, mm: ModMasks, evdev_code: u32) -> KeyPress {
        let kc = xkb::Keycode::from(evdev_code + 8);
        let sym = st.key_get_one_sym(kc).raw();
        let s = st.key_get_utf8(kc);
        let b = s.as_bytes();
        let len = b.len().min(16);
        let mut utf8 = [0u8; 16];
        utf8[..len].copy_from_slice(&b[..len]);
        let eff = st.serialize_mods(xkb::STATE_MODS_EFFECTIVE);
        let mods = (if (eff & mm.ctrl) != 0 { MOD_CTRL } else { 0 })
            | (if (eff & mm.alt) != 0 { MOD_ALT } else { 0 })
            | (if (eff & mm.shift) != 0 { MOD_SHIFT } else { 0 })
            | (if (eff & mm.logo) != 0 { MOD_LOGO } else { 0 });
        KeyPress { raw_code: evdev_code, sym, mods, utf8_len: len as u8, utf8 }
    }
}

pub struct PhysKbd {
    pub rdev: u64,
    pub fd: OwnedFd,
    pub pointer_only: bool,
    st: Option<xkb::State>,
    mod_masks: ModMasks,
    keymap_gen: u64,
    mod_gen: u64,
    held_keys: [u64; 12],
}

impl PhysKbd {
    pub fn new(rdev: u64, fd: OwnedFd, pointer_only: bool, core: &XkbCore) -> Self {
        Self {
            rdev,
            fd,
            pointer_only,
            st: if pointer_only { None } else { core.new_device_state() },
            mod_masks: core.mod_masks,
            keymap_gen: core.keymap_gen,
            mod_gen: core.mod_gen,
            held_keys: [0; 12],
        }
    }

    /// Resets held keys and XKB state on `EV_SYN`/`SYN_DROPPED` so a dropped key-up can never wedge Total Key-Quiescence.
    pub fn resync(&mut self, core: &XkbCore) {
        self.held_keys = [0; 12];
        if !self.pointer_only {
            self.st = core.new_device_state();
            self.mod_masks = core.mod_masks;
            self.keymap_gen = core.keymap_gen;
            self.mod_gen = core.mod_gen;
        }
    }

    pub fn sync_keymap(&mut self, core: &XkbCore) {
        if self.pointer_only {
            return;
        }
        if self.keymap_gen != core.keymap_gen {
            self.st = core.new_device_state();
            self.mod_masks = core.mod_masks;
            self.keymap_gen = core.keymap_gen;
            self.mod_gen = core.mod_gen;
            self.held_keys = [0; 12];
        } else if self.mod_gen != core.mod_gen {
            if let Some(st) = &mut self.st {
                let dep = st.serialize_mods(xkb::STATE_MODS_DEPRESSED);
                let lat = st.serialize_mods(xkb::STATE_MODS_LATCHED);
                st.update_mask(dep, lat, core.wl_locked_mods, 0, 0, core.wl_group);
            }
            self.mod_gen = core.mod_gen;
        }
    }

    #[inline]
    pub fn any_key_held(&self) -> bool {
        !self.pointer_only && self.held_keys.iter().any(|&w| w != 0)
    }

    #[inline]
    pub fn any_chord_mod_active(&self) -> bool {
        if self.pointer_only {
            return false;
        }
        let Some(st) = &self.st else { return false };
        let active = st.serialize_mods(xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED);
        (active & self.mod_masks.chord) != 0
    }

    #[inline]
    pub fn is_pointer_button(code: u16) -> bool {
        (0x110..=0x117).contains(&code)
    }

    pub fn process_evdev(&mut self, code: u16, val: i32) -> Option<KeyPress> {
        if self.pointer_only || Self::is_pointer_button(code) {
            return None;
        }
        let c = code as usize;
        if c < 768 {
            if val == 1 {
                self.held_keys[c / 64] |= 1u64 << (c % 64);
            } else if val == 0 {
                self.held_keys[c / 64] &= !(1u64 << (c % 64));
            }
        }
        let st = self.st.as_mut()?;
        let kc = xkb::Keycode::from(code as u32 + 8);
        match val {
            1 => {
                let kp = XkbCore::translate(st, self.mod_masks, code as u32);
                st.update_key(kc, xkb::KeyDirection::Down);
                Some(kp)
            }
            2 => Some(XkbCore::translate(st, self.mod_masks, code as u32)),
            0 => {
                st.update_key(kc, xkb::KeyDirection::Up);
                None
            }
            _ => None,
        }
    }
}

/// Opens `/dev/input/event*` directly via `libc` and installs `EVIOCSMASK` on pointer-only devices so cursor movement
/// (`EV_REL`/`EV_ABS`/`BTN_TOUCH`) wakes `brev` 0 times/sec instead of 125–1000 Hz.
pub fn open_evdev_input(path: &std::path::Path) -> Option<(OwnedFd, u64, bool)> {
    const EV_SYN: u32 = 0x00;
    const EV_KEY: u32 = 0x01;
    const KEY_MAX: usize = 0x2ff;
    const EVIOCSMASK: libc::c_ulong = 0x4010_4593;
    #[repr(C)]
    struct InputMask {
        type_: u32,
        codes_size: u32,
        codes_ptr: u64,
    }
    let cs = CString::new(path.to_str()?).ok()?;
    let raw = unsafe { libc::open(cs.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
        return None;
    }
    let mut ev_bits = [0usize; 2];
    let mut key_bits = [0usize; (KEY_MAX + 64) / (usize::BITS as usize)];
    let eviocgbit = |ev: u32, len: usize| -> libc::c_ulong {
        (2u64 << 30) | ((len as u64) << 16) | ((b'E' as u64) << 8) | (0x20 + ev as u64)
    };
    let has_bit = |bits: &[usize], bit: usize| -> bool {
        let w = usize::BITS as usize;
        (bits[bit / w] >> (bit % w)) & 1 != 0
    };
    if unsafe { libc::ioctl(fd.as_raw_fd(), eviocgbit(0, std::mem::size_of_val(&ev_bits)), ev_bits.as_mut_ptr()) } < 0
        || !has_bit(&ev_bits, EV_KEY as usize)
        || unsafe {
            libc::ioctl(fd.as_raw_fd(), eviocgbit(EV_KEY, std::mem::size_of_val(&key_bits)), key_bits.as_mut_ptr())
        } < 0
    {
        return None;
    }
    // Typing keyboard heuristic: Q W E R T Y A S D SPACE ENTER BACKSPACE
    const REQ_KBD: [usize; 12] = [16, 17, 18, 19, 20, 21, 30, 31, 32, 57, 28, 14];
    let is_kbd = REQ_KBD.iter().all(|&k| has_bit(&key_bits, k));
    if is_kbd {
        return Some((fd, st.st_rdev, false));
    }
    if has_bit(&key_bits, 0x110) || has_bit(&key_bits, 0x111) {
        // Mask pointer-only FDs to ONLY `EV_KEY` (`BTN_LEFT..=BTN_TASK`) + `EV_SYN` (`SYN_DROPPED`).
        let mut ev_mask = [0u8; 4];
        ev_mask[0] = (1 << EV_SYN) | (1 << EV_KEY);
        let mut key_mask = [0u8; 64];
        for btn in 0x110usize..=0x117 {
            key_mask[btn / 8] |= 1 << (btn % 8);
        }
        let m_ev = InputMask { type_: 0, codes_size: ev_mask.len() as u32, codes_ptr: ev_mask.as_ptr() as u64 };
        let m_key = InputMask { type_: EV_KEY, codes_size: key_mask.len() as u32, codes_ptr: key_mask.as_ptr() as u64 };
        unsafe {
            let _ = libc::ioctl(fd.as_raw_fd(), EVIOCSMASK, &m_ev);
            let _ = libc::ioctl(fd.as_raw_fd(), EVIOCSMASK, &m_key);
        }
        return Some((fd, st.st_rdev, true));
    }
    None
}

// --- Typed Wayland Client Engine (`wayland-client` + `wayland-protocols*`) ---

struct ZeroBytes(Vec<u8>);
impl Drop for ZeroBytes {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Copy)]
pub enum WlEvent {
    Configured,
    BufferReleased,
    Closed,
    Key(KeyPress),
    KeyRelease(u32),
    PointerDown { x: f32, y: f32, shift: bool, clicks: u8 },
    PointerMove { x: f32, y: f32 },
    PointerUp,
    PointerScroll { x: f32, y: f32, delta: i32 },
    Leave,
    SessionLocked,
    FocusChanged,
}

const MIME_UTF8_CHARSET: u8 = 1;
const MIME_UTF8_STRING: u8 = 2;
const MIME_TEXT_PLAIN: u8 = 4;

struct ShmCanvas {
    pool: wl_shm_pool::WlShmPool,
    buf: wl_buffer::WlBuffer,
    ptr: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    busy: bool,
}

impl Drop for ShmCanvas {
    fn drop(&mut self) {
        self.buf.destroy();
        self.pool.destroy();
        if !self.ptr.is_null() {
            unsafe {
                std::slice::from_raw_parts_mut(self.ptr, self.len).zeroize();
                let _ = munmap(self.ptr.cast(), self.len);
            }
        }
    }
}

struct OverlaySurface {
    surface: wl_surface::WlSurface,
    layer: layer::ZwlrLayerSurfaceV1,
    grab: Option<fg::HyprlandFocusGrabV1>,
    configured: bool,
    slots: [Option<ShmCanvas>; 2],
    active_slot: usize,
}

#[derive(Default)]
struct WlState {
    globals: Vec<(u32, String, u32)>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    kbd: Option<wl_keyboard::WlKeyboard>,
    ptr: Option<wl_pointer::WlPointer>,
    layer_shell: Option<shell::ZwlrLayerShellV1>,
    vkbd_mgr: Option<vkbd_mgr::ZwpVirtualKeyboardManagerV1>,
    vkbd: Option<vkbd::ZwpVirtualKeyboardV1>,
    vkbd_km_gen: u64,
    im_mgr: Option<im_mgr::ZwpInputMethodManagerV2>,
    im_cur: Option<im::ZwpInputMethodV2>,
    im_pend_active: bool,
    im_active: bool,
    im_unavail: bool,
    im_serial: u32,
    dc_mgr: Option<dc_mgr::ExtDataControlManagerV1>,
    dc_dev: Option<dc_dev::ExtDataControlDeviceV1>,
    lock_mgr: Option<lock_mgr::HyprlandLockNotifierV1>,
    lock_notif: Option<lock_notif::HyprlandLockNotificationV1>,
    ft_mgr: Option<ft_mgr::ZwlrForeignToplevelManagerV1>,
    fg_mgr: Option<fg_mgr::HyprlandFocusGrabManagerV1>,

    toplevels: Vec<(ft_handle::ZwlrForeignToplevelHandleV1, bool, bool)>,
    focused_toplevel: Option<ft_handle::ZwlrForeignToplevelHandleV1>,

    xkb: Option<XkbCore>,
    repeat_rate_hz: u32,
    repeat_delay_ms: u32,
    session_locked: bool,

    pending_offer: Option<(dc_offer::ExtDataControlOfferV1, u8)>,
    sel_offer: Option<(dc_offer::ExtDataControlOfferV1, u8)>,
    own_clipboard: Option<(dc_src::ExtDataControlSourceV1, ZeroBytes)>,

    scale: u32,
    ptr_on_overlay: bool,
    ptr_down: bool,
    ptr_x: f32,
    ptr_y: f32,
    ptr_wheel: f64,
    ptr_last_click_ms: u32,
    ptr_last_click_xy: (f32, f32),
    ptr_clicks: u8,
    overlay: Option<OverlaySurface>,
    events: VecDeque<WlEvent>,
}

macro_rules! on {
    ($proxy:ty, $s:ident, $($pat:pat $(if $guard:expr)? => $body:expr),+ $(,)?) => {
        impl Dispatch<$proxy, ()> for WlState {
            fn event($s: &mut Self, _: &$proxy, e: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                #[allow(unreachable_patterns)]
                match e {
                    $($pat $(if $guard)? => $body,)+
                    _ => {}
                }
            }
        }
    };
}

on!(wl_registry::WlRegistry, s,
    wl_registry::Event::Global { name, interface, version } => s.globals.push((name, interface, version))
);
on!(layer::ZwlrLayerSurfaceV1, s,
    layer::Event::Configure { serial, .. } => {
        if let Some(ov) = &mut s.overlay {
            ov.layer.ack_configure(serial);
            ov.configured = true;
            s.events.push_back(WlEvent::Configured);
        }
    },
    layer::Event::Closed => s.events.push_back(WlEvent::Closed)
);
on!(fg::HyprlandFocusGrabV1, s,
    fg::Event::Cleared => {
        if let Some(ov) = &mut s.overlay
            && let Some(g) = ov.grab.take()
        {
            g.destroy();
            s.events.push_back(WlEvent::Closed);
        }
    }
);
on!(lock_notif::HyprlandLockNotificationV1, s,
    lock_notif::Event::Locked => {
        s.session_locked = true;
        s.events.push_back(WlEvent::SessionLocked);
    },
    lock_notif::Event::Unlocked => s.session_locked = false
);
on!(im::ZwpInputMethodV2, s,
    im::Event::Activate => s.im_pend_active = true,
    im::Event::Deactivate => s.im_pend_active = false,
    im::Event::Done => {
        s.im_active = s.im_pend_active;
        s.im_serial = s.im_serial.wrapping_add(1);
    },
    im::Event::Unavailable => {
        s.im_active = false;
        s.im_unavail = true;
    }
);
on!(wl_keyboard::WlKeyboard, s,
    wl_keyboard::Event::Keymap { format: Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
        if let Some(xkb) = &mut s.xkb {
            xkb.load_keymap_fd(fd, size as usize);
        }
    },
    wl_keyboard::Event::Leave { .. } => s.events.push_back(WlEvent::Leave),
    wl_keyboard::Event::Key { key, state, .. } if s.overlay.is_some() => {
        match state {
            Value(wl_keyboard::KeyState::Pressed) => {
                if let Some(kp) = s.xkb.as_ref().and_then(|x| x.translate_wl_key(key)) {
                    s.events.push_back(WlEvent::Key(kp));
                }
            }
            Value(wl_keyboard::KeyState::Released) => s.events.push_back(WlEvent::KeyRelease(key)),
            _ => {}
        }
    },
    wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
        if let Some(xkb) = &mut s.xkb {
            xkb.update_wl_modifiers(mods_depressed, mods_latched, mods_locked, group);
        }
    },
    wl_keyboard::Event::RepeatInfo { rate, delay } => {
        s.repeat_rate_hz = rate.max(0) as u32;
        s.repeat_delay_ms = delay.max(1) as u32;
    }
);
on!(wl_pointer::WlPointer, s,
    wl_pointer::Event::Enter { surface, surface_x, surface_y, .. } => {
        let on_ov = s.overlay.as_ref().is_some_and(|o| o.surface == surface);
        s.ptr_on_overlay = on_ov;
        if on_ov {
            s.ptr_x = surface_x as f32;
            s.ptr_y = surface_y as f32;
        }
    },
    wl_pointer::Event::Leave { .. } => s.ptr_on_overlay = false,
    wl_pointer::Event::Motion { surface_x, surface_y, .. } if s.ptr_on_overlay || s.ptr_down => {
        s.ptr_x = surface_x as f32;
        s.ptr_y = surface_y as f32;
        if s.ptr_down {
            s.events.push_back(WlEvent::PointerMove { x: s.ptr_x, y: s.ptr_y });
        }
    },
    wl_pointer::Event::Button { time, button: 0x110, state, .. } => {
        match state {
            Value(wl_pointer::ButtonState::Pressed) if s.ptr_on_overlay => {
                let near = (s.ptr_x - s.ptr_last_click_xy.0).abs() <= 6.0
                    && (s.ptr_y - s.ptr_last_click_xy.1).abs() <= 6.0;
                s.ptr_clicks = if time.wrapping_sub(s.ptr_last_click_ms) <= 400 && near {
                    (s.ptr_clicks % 3) + 1
                } else {
                    1
                };
                s.ptr_last_click_ms = time;
                s.ptr_last_click_xy = (s.ptr_x, s.ptr_y);
                s.ptr_down = true;
                let shift = s.xkb.as_ref().is_some_and(XkbCore::shift_held);
                s.events.push_back(WlEvent::PointerDown { x: s.ptr_x, y: s.ptr_y, shift, clicks: s.ptr_clicks });
            }
            Value(wl_pointer::ButtonState::Released) if s.ptr_down => {
                s.ptr_down = false;
                s.events.push_back(WlEvent::PointerUp);
            }
            _ => {}
        }
    },
    wl_pointer::Event::Axis { axis: Value(wl_pointer::Axis::VerticalScroll), value, .. } if s.ptr_on_overlay => {
        s.ptr_wheel += value;
        let steps = (s.ptr_wheel / WHEEL_STEP).trunc();
        s.ptr_wheel -= steps * WHEEL_STEP;
        if steps != 0.0 {
            s.events.push_back(WlEvent::PointerScroll { x: s.ptr_x, y: s.ptr_y, delta: steps as i32 });
        }
    }
);

impl Dispatch<wl_seat::WlSeat, ()> for WlState {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities { capabilities: Value(caps) } = e else { return };
        if caps.contains(wl_seat::Capability::Pointer) && s.ptr.is_none() {
            s.ptr = Some(seat.get_pointer(qh, ()));
        }
        if caps.contains(wl_seat::Capability::Keyboard) && s.kbd.is_none() {
            s.kbd = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for WlState {
    fn event(s: &mut Self, surf: &wl_surface::WlSurface, e: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_surface::Event::PreferredBufferScale { factor } = e
            && s.overlay.as_ref().is_some_and(|o| o.surface == *surf)
        {
            let sc = factor.max(1) as u32;
            if s.scale != sc {
                s.scale = sc;
                if s.overlay.as_ref().is_some_and(|o| o.configured) {
                    s.events.push_back(WlEvent::Configured);
                }
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WlState {
    fn event(s: &mut Self, buf: &wl_buffer::WlBuffer, e: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e
            && let Some(ov) = &mut s.overlay
        {
            for slot in ov.slots.iter_mut().flatten() {
                if slot.buf == *buf {
                    slot.busy = false;
                    s.events.push_back(WlEvent::BufferReleased);
                }
            }
        }
    }
}

impl Dispatch<ft_mgr::ZwlrForeignToplevelManagerV1, ()> for WlState {
    fn event(s: &mut Self, _: &ft_mgr::ZwlrForeignToplevelManagerV1, e: ft_mgr::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let ft_mgr::Event::Toplevel { toplevel } = e {
            s.toplevels.push((toplevel, false, false));
        }
    }
    wayland_client::event_created_child!(WlState, ft_mgr::ZwlrForeignToplevelManagerV1, [
        ft_mgr::EVT_TOPLEVEL_OPCODE => (ft_handle::ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ft_handle::ZwlrForeignToplevelHandleV1, ()> for WlState {
    fn event(s: &mut Self, h: &ft_handle::ZwlrForeignToplevelHandleV1, e: ft_handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let Some(pos) = s.toplevels.iter().position(|(x, _, _)| x == h) else { return };
        match e {
            ft_handle::Event::State { state } => {
                let active = state.as_chunks::<4>().0.iter().any(|&c| u32::from_ne_bytes(c) == 2);
                s.toplevels[pos].1 = active;
            }
            ft_handle::Event::Done => {
                let pend = s.toplevels[pos].1;
                s.toplevels[pos].2 = pend;
                let new_focus = s.toplevels.iter().find(|(_, _, act)| *act).map(|(x, _, _)| x.clone());
                if new_focus != s.focused_toplevel {
                    let had_prev = s.focused_toplevel.is_some();
                    s.focused_toplevel = new_focus;
                    if had_prev || s.focused_toplevel.is_some() {
                        s.events.push_back(WlEvent::FocusChanged);
                    }
                }
            }
            ft_handle::Event::Closed => {
                let was_focused = s.focused_toplevel.as_ref() == Some(h);
                let (dead, _, _) = s.toplevels.swap_remove(pos);
                dead.destroy();
                if was_focused {
                    s.focused_toplevel = None;
                    s.events.push_back(WlEvent::FocusChanged);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<dc_dev::ExtDataControlDeviceV1, ()> for WlState {
    fn event(s: &mut Self, _: &dc_dev::ExtDataControlDeviceV1, e: dc_dev::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            dc_dev::Event::DataOffer { id } => {
                if let Some((old, _)) = s.pending_offer.take()
                    && s.sel_offer.as_ref().is_none_or(|(sel, _)| *sel != old)
                {
                    old.destroy();
                }
                s.pending_offer = Some((id, 0));
            }
            dc_dev::Event::Selection { id } => {
                let old_sel = s.sel_offer.take();
                s.sel_offer = id.map(|offer| {
                    let mask = if let Some((p, m)) = &s.pending_offer
                        && *p == offer
                    {
                        let m = *m;
                        s.pending_offer = None;
                        m
                    } else {
                        0
                    };
                    (offer, mask)
                });
                if let Some((old, _)) = old_sel
                    && s.sel_offer.as_ref().is_none_or(|(cur, _)| *cur != old)
                {
                    old.destroy();
                }
            }
            dc_dev::Event::PrimarySelection { id: Some(offer) } => {
                if s.pending_offer.as_ref().is_some_and(|(p, _)| *p == offer) {
                    s.pending_offer = None;
                }
                if s.sel_offer.as_ref().is_none_or(|(cur, _)| *cur != offer) {
                    offer.destroy();
                }
            }
            _ => {}
        }
    }
    wayland_client::event_created_child!(WlState, dc_dev::ExtDataControlDeviceV1, [
        dc_dev::EVT_DATA_OFFER_OPCODE => (dc_offer::ExtDataControlOfferV1, ())
    ]);
}

impl Dispatch<dc_offer::ExtDataControlOfferV1, ()> for WlState {
    fn event(s: &mut Self, offer: &dc_offer::ExtDataControlOfferV1, e: dc_offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let dc_offer::Event::Offer { mime_type } = e else { return };
        let bit = match mime_type.as_str() {
            "text/plain;charset=utf-8" => MIME_UTF8_CHARSET,
            "UTF8_STRING" => MIME_UTF8_STRING,
            "text/plain" => MIME_TEXT_PLAIN,
            _ => 0,
        };
        if bit == 0 {
            return;
        }
        if let Some((p, m)) = &mut s.pending_offer
            && *p == *offer
        {
            *m |= bit;
        }
        if let Some((sel, m)) = &mut s.sel_offer
            && *sel == *offer
        {
            *m |= bit;
        }
    }
}

/// Non-blocking bounded write to a clipboard peer pipe (never stalls the main reactor on a hung peer and handles >64 KiB).
fn write_pipe_bounded(fd: OwnedFd, bytes: &[u8], timeout_ms: u64) {
    if let Ok(fl) = fcntl_getfl(&fd) {
        let _ = fcntl_setfl(&fd, fl | OFlags::NONBLOCK);
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut off = 0usize;
    let mut file = File::from(fd);
    while off < bytes.len() {
        match file.write(&bytes[off..]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ts = Timespec::try_from(rem).ok();
                if !poll(&mut [PollFd::new(&file, PollFlags::OUT)], ts.as_ref()).is_ok_and(|n| n > 0) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

impl Dispatch<dc_src::ExtDataControlSourceV1, ()> for WlState {
    fn event(s: &mut Self, src: &dc_src::ExtDataControlSourceV1, e: dc_src::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            dc_src::Event::Send { fd, .. } => {
                if let Some((own, zb)) = &s.own_clipboard
                    && *own == *src
                {
                    write_pipe_bounded(fd, &zb.0, 50);
                }
            }
            dc_src::Event::Cancelled => {
                if s.own_clipboard.as_ref().is_some_and(|(own, _)| *own == *src)
                    && let Some((old, _)) = s.own_clipboard.take()
                {
                    old.destroy();
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WlState: ignore wl_compositor::WlCompositor);
delegate_noop!(WlState: ignore wl_shm::WlShm);
delegate_noop!(WlState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WlState: ignore shell::ZwlrLayerShellV1);
delegate_noop!(WlState: ignore vkbd_mgr::ZwpVirtualKeyboardManagerV1);
delegate_noop!(WlState: ignore vkbd::ZwpVirtualKeyboardV1);
delegate_noop!(WlState: ignore im_mgr::ZwpInputMethodManagerV2);
delegate_noop!(WlState: ignore dc_mgr::ExtDataControlManagerV1);
delegate_noop!(WlState: ignore lock_mgr::HyprlandLockNotifierV1);
delegate_noop!(WlState: ignore fg_mgr::HyprlandFocusGrabManagerV1);

pub struct WaylandEngine {
    conn: Connection,
    queue: EventQueue<WlState>,
    st: WlState,
}

impl WaylandEngine {
    pub fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
        let mut queue = conn.new_event_queue::<WlState>();
        let qh = queue.handle();
        let mut st = WlState {
            xkb: Some(XkbCore::new_lazy()?),
            repeat_rate_hz: 30,
            repeat_delay_ms: 250,
            scale: 1,
            ..WlState::default()
        };

        let registry = conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut st).map_err(|e| format!("Wayland registry roundtrip failed: {e}"))?;

        let find = |iface: &str| st.globals.iter().find(|(_, i, _)| i == iface).map(|&(n, _, v)| (n, v));
        if let Some((n, v)) = find("wl_compositor") {
            st.compositor = Some(registry.bind(n, v.min(6), &qh, ()));
        }
        if let Some((n, v)) = find("wl_shm") {
            st.shm = Some(registry.bind(n, v.min(2), &qh, ()));
        }
        if let Some((n, v)) = find("wl_seat") {
            st.seat = Some(registry.bind(n, v.min(8), &qh, ()));
        }
        if let Some((n, v)) = find("zwlr_layer_shell_v1") {
            st.layer_shell = Some(registry.bind(n, v.min(4), &qh, ()));
        }
        if let Some((n, _)) = find("zwp_virtual_keyboard_manager_v1") {
            st.vkbd_mgr = Some(registry.bind(n, 1, &qh, ()));
        }
        if let Some((n, _)) = find("zwp_input_method_manager_v2") {
            st.im_mgr = Some(registry.bind(n, 1, &qh, ()));
        }
        if let Some((n, _)) = find("ext_data_control_manager_v1") {
            st.dc_mgr = Some(registry.bind(n, 1, &qh, ()));
        }
        if let Some((n, _)) = find("hyprland_lock_notifier_v1") {
            st.lock_mgr = Some(registry.bind(n, 1, &qh, ()));
        }
        if let Some((n, v)) = find("zwlr_foreign_toplevel_manager_v1") {
            st.ft_mgr = Some(registry.bind(n, v.min(3), &qh, ()));
        }
        if let Some((n, _)) = find("hyprland_focus_grab_manager_v1") {
            st.fg_mgr = Some(registry.bind(n, 1, &qh, ()));
        }

        if let (Some(mgr), Some(seat)) = (&st.vkbd_mgr, &st.seat) {
            st.vkbd = Some(mgr.create_virtual_keyboard(seat, &qh, ()));
        }
        if let Some(mgr) = &st.lock_mgr {
            st.lock_notif = Some(mgr.get_lock_notification(&qh, ()));
        }
        if let (Some(mgr), Some(seat)) = (&st.dc_mgr, &st.seat) {
            st.dc_dev = Some(mgr.get_data_device(seat, &qh, ()));
        }

        queue.roundtrip(&mut st).map_err(|e| format!("Wayland init roundtrip failed: {e}"))?;
        if st.kbd.is_some() && st.xkb.as_ref().is_some_and(|x| x.km.is_none()) {
            let _ = queue.roundtrip(&mut st);
        }
        if let Some(xkb) = &mut st.xkb {
            xkb.ensure_fallback_gb();
        }
        let mut eng = Self { conn, queue, st };
        let _ = eng.sync_vkbd_keymap();
        Ok(eng)
    }

    #[inline]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.conn.as_fd()
    }
    #[inline]
    pub fn xkb(&self) -> &XkbCore {
        self.st.xkb.as_ref().unwrap()
    }
    #[inline]
    pub fn scale(&self) -> u32 {
        self.st.scale
    }
    #[inline]
    pub fn repeat_info(&self) -> (u32, u32) {
        (self.st.repeat_rate_hz, self.st.repeat_delay_ms)
    }
    #[inline]
    pub fn session_locked(&self) -> bool {
        self.st.session_locked
    }
    #[inline]
    pub fn overlay_open(&self) -> bool {
        self.st.overlay.is_some()
    }
    #[inline]
    pub fn overlay_configured(&self) -> bool {
        self.st.overlay.as_ref().is_some_and(|o| o.configured)
    }
    #[inline]
    pub fn pop_event(&mut self) -> Option<WlEvent> {
        self.st.events.pop_front()
    }

    pub fn roundtrip(&mut self) -> Result<(), String> {
        self.queue.roundtrip(&mut self.st).map(|_| ()).map_err(|e| format!("Wayland roundtrip failed: {e}"))
    }

    pub fn pump_nonblocking(&mut self) -> Result<(), String> {
        let _ = self.conn.flush();
        self.queue.dispatch_pending(&mut self.st).map_err(|e| format!("Wayland dispatch: {e}"))?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("Wayland read: {e}")),
            }
            self.queue.dispatch_pending(&mut self.st).map_err(|e| format!("Wayland dispatch: {e}"))?;
        }
        Ok(())
    }

    pub fn open_overlay(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.st.overlay.is_some() {
            return Ok(());
        }
        let (Some(comp), Some(ls)) = (&self.st.compositor, &self.st.layer_shell) else {
            return Err("Compositor lacks wl_compositor or zwlr_layer_shell_v1".into());
        };
        let qh = self.queue.handle();
        let surface = comp.create_surface(&qh, ());
        let layer = ls.get_layer_surface(&surface, None, shell::Layer::Overlay, "brev".into(), &qh, ());
        layer.set_size(w, h);
        layer.set_keyboard_interactivity(layer::KeyboardInteractivity::Exclusive);
        surface.commit();
        self.st.overlay = Some(OverlaySurface {
            surface,
            layer,
            grab: None,
            configured: false,
            slots: [None, None],
            active_slot: 0,
        });
        self.conn.flush().map_err(|e| format!("Wayland flush: {e}"))
    }

    pub fn close_overlay(&mut self) {
        self.st.ptr_on_overlay = false;
        self.st.ptr_down = false;
        self.st.ptr_wheel = 0.0;
        let Some(ov) = self.st.overlay.take() else { return };
        if let Some(g) = ov.grab {
            g.destroy();
        }
        drop(ov.slots);
        ov.layer.destroy();
        ov.surface.destroy();
        let _ = self.conn.flush();
    }

    /// Returns a writable SHM canvas only when a non-busy buffer slot is available (never overwrites a busy buffer!).
    pub fn ensure_canvas(&mut self, pw: u32, ph: u32) -> Option<&mut [u8]> {
        let need = (pw as usize).checked_mul(ph as usize)?.checked_mul(4)?;
        let shm = self.st.shm.as_ref()?.clone();
        let ov = self.st.overlay.as_ref()?;
        let chosen = if ov.slots[0].as_ref().is_none_or(|s| !s.busy) {
            0
        } else if ov.slots[1].as_ref().is_none_or(|s| !s.busy) {
            1
        } else {
            return None;
        };
        let needs_alloc = ov.slots[chosen].as_ref().is_none_or(|s| s.w != pw || s.h != ph);
        if needs_alloc {
            let mfd = memfd_create(c"brev-shm", MemfdFlags::CLOEXEC).ok()?;
            ftruncate(&mfd, need as u64).ok()?;
            let ptr = unsafe {
                mmap(ptr::null_mut(), need, ProtFlags::READ | ProtFlags::WRITE, MapFlags::SHARED, &mfd, 0).ok()?
            };
            let qh = self.queue.handle();
            let pool = shm.create_pool(mfd.as_fd(), need as i32, &qh, ());
            let buf = pool.create_buffer(0, pw as i32, ph as i32, (pw * 4) as i32, wl_shm::Format::Argb8888, &qh, ());
            self.st.overlay.as_mut()?.slots[chosen] = Some(ShmCanvas {
                pool,
                buf,
                ptr: ptr.cast::<u8>(),
                len: need,
                w: pw,
                h: ph,
                busy: false,
            });
        }
        let ov_mut = self.st.overlay.as_mut()?;
        ov_mut.active_slot = chosen;
        let s = ov_mut.slots[chosen].as_ref()?;
        Some(unsafe { std::slice::from_raw_parts_mut(s.ptr, s.len) })
    }

    pub fn present_canvas(&mut self) -> Result<(), String> {
        let Some(ov) = &mut self.st.overlay else { return Ok(()) };
        let Some(slot) = &mut ov.slots[ov.active_slot] else { return Ok(()) };
        slot.busy = true;
        let scale = self.st.scale as i32;
        ov.surface.set_buffer_scale(scale);
        ov.surface.attach(Some(&slot.buf), 0, 0);
        ov.surface.damage_buffer(0, 0, slot.w as i32, slot.h as i32);
        ov.surface.commit();
        if ov.grab.is_none()
            && let Some(mgr) = &self.st.fg_mgr
        {
            let qh = self.queue.handle();
            let grab = mgr.create_grab(&qh, ());
            grab.add_surface(&ov.surface);
            grab.commit();
            ov.grab = Some(grab);
        }
        self.conn.flush().map_err(|e| format!("Wayland flush: {e}"))
    }

    pub fn read_clipboard(&mut self) -> Option<Vec<u8>> {
        if let Some((_, zb)) = &self.st.own_clipboard {
            return Some(zb.0.clone());
        }
        let (offer, mask) = self.st.sel_offer.as_ref()?;
        let mime = if (mask & MIME_UTF8_CHARSET) != 0 {
            "text/plain;charset=utf-8"
        } else if (mask & MIME_UTF8_STRING) != 0 {
            "UTF8_STRING"
        } else if (mask & MIME_TEXT_PLAIN) != 0 {
            "text/plain"
        } else {
            return None;
        };
        let (rfd, wfd) = pipe_with(PipeFlags::CLOEXEC).ok()?;
        offer.receive(mime.into(), wfd.as_fd());
        drop(wfd);
        if self.conn.flush().is_err() {
            return None;
        }
        if let Ok(fl) = fcntl_getfl(&rfd) {
            let _ = fcntl_setfl(&rfd, fl | OFlags::NONBLOCK);
        }
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_millis(150);
        while out.len() < 65536 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let ts = Timespec::try_from(rem).ok();
            if !poll(&mut [PollFd::new(&rfd, PollFlags::IN)], ts.as_ref()).is_ok_and(|n| n > 0) {
                break;
            }
            match rustix::io::read(&rfd, &mut chunk) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&chunk[..n]),
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                Err(_) => break,
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub fn set_clipboard(&mut self, bytes: Vec<u8>) {
        let (Some(mgr), Some(dev)) = (&self.st.dc_mgr, &self.st.dc_dev) else { return };
        let qh = self.queue.handle();
        let src = mgr.create_data_source(&qh, ());
        for mime in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
            src.offer(mime.into());
        }
        let old = self.st.own_clipboard.take();
        dev.set_selection(Some(&src));
        if let Some((old_src, _)) = old {
            old_src.destroy();
        }
        self.st.own_clipboard = Some((src, ZeroBytes(bytes)));
        let _ = self.conn.flush();
    }
}

impl Clipboard for WaylandEngine {
    fn read(&mut self) -> Option<Vec<u8>> {
        self.read_clipboard()
    }
    fn write(&mut self, bytes: Vec<u8>) {
        self.set_clipboard(bytes);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VkbdOp {
    Key(u32, u32),
    Mods(u32),
}

fn transition_mods(inv: &KeyMapInv, cur: &mut u32, want: u32, out: &mut Vec<VkbdOp>) {
    if *cur == want {
        return;
    }
    if (*cur & inv.shift_mask) != 0 && (want & inv.shift_mask) == 0 && inv.shift_key != 0 {
        out.push(VkbdOp::Key(inv.shift_key, 0));
    }
    if (*cur & inv.level3_mask) != 0 && (want & inv.level3_mask) == 0 && inv.level3_key != 0 {
        out.push(VkbdOp::Key(inv.level3_key, 0));
    }
    if (*cur & inv.shift_mask) == 0 && (want & inv.shift_mask) != 0 && inv.shift_key != 0 {
        out.push(VkbdOp::Key(inv.shift_key, 1));
    }
    if (*cur & inv.level3_mask) == 0 && (want & inv.level3_mask) != 0 && inv.level3_key != 0 {
        out.push(VkbdOp::Key(inv.level3_key, 1));
    }
    out.push(VkbdOp::Mods(want));
    *cur = want;
}

/// Plans live-keymap `vkbd` ops with clean ASCII fallback for common typography absent from UK `gb` (`—`, `–`, `…`).
pub fn plan_type_ops(inv: &KeyMapInv, backspaces: usize, text: &str, out: &mut Vec<VkbdOp>) {
    let mut cur_mods = 0u32;
    if inv.bksp != 0 {
        for _ in 0..backspaces {
            out.push(VkbdOp::Key(inv.bksp, 1));
            out.push(VkbdOp::Key(inv.bksp, 0));
        }
    }
    let emit_ch = |ch: char, cur_mods: &mut u32, out: &mut Vec<VkbdOp>| {
        if ch == '\n' {
            if inv.ret != 0 {
                transition_mods(inv, cur_mods, 0, out);
                out.push(VkbdOp::Key(inv.ret, 1));
                out.push(VkbdOp::Key(inv.ret, 0));
            }
        } else if ch == '\t' {
            if inv.tab != 0 {
                transition_mods(inv, cur_mods, 0, out);
                out.push(VkbdOp::Key(inv.tab, 1));
                out.push(VkbdOp::Key(inv.tab, 0));
            }
        } else if let Some(&(kc, want_mods)) = inv.chars.get(&ch) {
            transition_mods(inv, cur_mods, want_mods, out);
            out.push(VkbdOp::Key(kc, 1));
            out.push(VkbdOp::Key(kc, 0));
        }
    };
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if matches!(ch, '\n' | '\t') || inv.chars.contains_key(&ch) {
            emit_ch(ch, &mut cur_mods, out);
        } else {
            let fallback = match ch {
                '—' => "--",
                '–' => "-",
                '…' => "...",
                '\u{2018}' | '\u{2019}' => "'",
                '\u{201C}' | '\u{201D}' => "\"",
                '\u{00A0}' => " ",
                _ => "",
            };
            for fc in fallback.chars() {
                emit_ch(fc, &mut cur_mods, out);
            }
        }
    }
    transition_mods(inv, &mut cur_mods, 0, out);
}

#[cfg(test)]
pub fn replay_vkbd_through_xkb(keymap_nul: &[u8], ops: &[VkbdOp]) -> Result<(String, usize, u32), String> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let len = keymap_nul.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let s = std::str::from_utf8(&keymap_nul[..len]).map_err(|e| e.to_string())?;
    let km = xkb::Keymap::new_from_string(&ctx, s.to_owned(), xkb::KEYMAP_FORMAT_TEXT_V1, 0)
        .ok_or_else(|| "xkb_keymap_new_from_string failed".to_owned())?;
    let mut st = xkb::State::new(&km);
    let mut out = String::new();
    let mut bksp = 0usize;
    let mut cur_mods = 0u32;
    for &op in ops {
        match op {
            VkbdOp::Mods(m) => {
                cur_mods = m;
                st.update_mask(m, 0, 0, 0, 0, 0);
            }
            VkbdOp::Key(kc, 1) => {
                let xk = xkb::Keycode::from(kc + 8);
                match st.key_get_one_sym(xk).raw() {
                    XKB_KEY_BACKSPACE => bksp += 1,
                    XKB_KEY_RETURN => out.push('\n'),
                    XKB_KEY_TAB => out.push('\t'),
                    _ => {
                        let txt = st.key_get_utf8(xk);
                        if !txt.is_empty() && !txt.chars().all(char::is_control) {
                            out.push_str(&txt);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok((out, bksp, cur_mods))
}

impl WaylandEngine {
    fn sync_vkbd_keymap(&mut self) -> Result<(), String> {
        let xkb = self.st.xkb.as_ref().unwrap();
        let Some(vkbd) = self.st.vkbd.as_ref() else { return Ok(()) };
        if self.st.vkbd_km_gen == xkb.keymap_gen {
            return Ok(());
        }
        let raw = xkb.raw_keymap();
        if raw.is_empty() {
            return Err("live XKB keymap unavailable".into());
        }
        let mfd = memfd_create(c"brev-xkb", MemfdFlags::CLOEXEC).map_err(|e| format!("memfd_create: {e}"))?;
        ftruncate(&mfd, raw.len() as u64).map_err(|e| format!("ftruncate: {e}"))?;
        rustix::io::write(&mfd, raw).map_err(|e| format!("keymap write: {e}"))?;
        vkbd.keymap(1, mfd.as_fd(), raw.len() as u32);
        self.st.vkbd_km_gen = xkb.keymap_gen;
        self.roundtrip()
    }

    fn send_vkbd_ops(&mut self, ops: &[VkbdOp]) -> Result<(), String> {
        self.sync_vkbd_keymap()?;
        let Some(vkbd) = self.st.vkbd.as_ref() else {
            return Err("Compositor did not bind zwp_virtual_keyboard_v1".into());
        };
        vkbd.modifiers(0, 0, 0, 0);
        let mut ts = monotonic_ms();
        for &op in ops {
            match op {
                VkbdOp::Key(kc, state) => {
                    vkbd.key(ts, kc, state);
                    ts = ts.wrapping_add(1);
                }
                VkbdOp::Mods(mask) => vkbd.modifiers(mask, 0, 0, 0),
            }
        }
        self.roundtrip()
    }

    /// Ephemerally binds `zwp_input_method_v2` (zero idle hold, coexists with `hyprwhspr-rs`, zero clipboard touch),
    /// waits event-driven for `activate+done` (`5 ms` inline / `30 ms` post-overlay), commits UTF-8 atomically via
    /// `commit_string`, and cleanly falls back to live-`gb` `vkbd` if `!im_active` or if `im_active` drops mid-commit.
    pub fn inject_expansion(&mut self, backspaces: usize, text: &str, after_overlay_close: bool) -> Result<(), String> {
        let _ = self.pump_nonblocking();
        if self.st.session_locked {
            return Ok(());
        }
        if self.st.vkbd.is_none() {
            return Err("Compositor did not bind zwp_virtual_keyboard_v1".into());
        }
        let mut remaining = text;
        let mut bksp_left = backspaces;

        if let (Some(mgr), Some(seat)) = (self.st.im_mgr.clone(), self.st.seat.clone()) {
            let qh = self.queue.handle();
            self.st.im_pend_active = false;
            self.st.im_active = false;
            self.st.im_unavail = false;
            self.st.im_serial = 0;
            let im = mgr.get_input_method(&seat, &qh, ());
            self.st.im_cur = Some(im.clone());
            self.roundtrip()?;

            let wait_ms = if after_overlay_close { 30 } else { 5 };
            if !self.st.im_active && !self.st.im_unavail {
                let deadline = Instant::now() + Duration::from_millis(wait_ms);
                while !self.st.im_active && !self.st.im_unavail {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let ts = Timespec::try_from(rem).ok();
                    if !poll(&mut [PollFd::new(&self.conn, PollFlags::IN)], ts.as_ref()).is_ok_and(|n| n > 0) {
                        break;
                    }
                    if self.pump_nonblocking().is_err() {
                        break;
                    }
                }
            }

            if self.st.im_active {
                if bksp_left > 0 {
                    let mut ops = Vec::with_capacity(bksp_left * 2);
                    plan_type_ops(self.xkb().inv(), bksp_left, "", &mut ops);
                    let bksp_res = self.send_vkbd_ops(&ops);
                    let _ = self.pump_nonblocking();
                    if let Err(e) = bksp_res {
                        im.destroy();
                        self.st.im_cur = None;
                        let _ = self.conn.flush();
                        return Err(e);
                    }
                    bksp_left = 0;
                }
                // `libwayland` single-message wire limit is 4096 bytes; chunk on UTF-8 boundaries at <= 3800 bytes.
                while !remaining.is_empty() && self.st.im_active {
                    let mut n = remaining.len().min(3800);
                    while !remaining.is_char_boundary(n) {
                        n -= 1;
                    }
                    let (chunk, tail) = remaining.split_at(n);
                    im.commit_string(chunk.to_owned());
                    im.commit(self.st.im_serial);
                    self.roundtrip()?;
                    remaining = tail;
                }
            }

            im.destroy();
            self.st.im_cur = None;
            self.st.im_active = false;
            let _ = self.roundtrip();
            if remaining.is_empty() && bksp_left == 0 {
                return Ok(());
            }
        }

        let mut ops = Vec::with_capacity(bksp_left * 2 + remaining.len() * 3);
        plan_type_ops(self.xkb().inv(), bksp_left, remaining, &mut ops);
        self.send_vkbd_ops(&ops)
    }
}

impl Drop for WaylandEngine {
    fn drop(&mut self) {
        self.close_overlay();
        if let Some(vkbd) = self.st.vkbd.take() {
            vkbd.destroy();
        }
        for (h, _, _) in self.st.toplevels.drain(..) {
            h.destroy();
        }
        let _ = self.conn.flush();
    }
}

#[inline]
pub fn monotonic_ms() -> u32 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    ((ts.tv_sec as u64).wrapping_mul(1000).wrapping_add((ts.tv_nsec as u64) / 1_000_000)) as u32
}
