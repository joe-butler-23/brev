use std::collections::VecDeque;
use std::ffi::CString;
use std::fmt::{self, Write as _};
use std::ptr;

unsafe extern "C" {
    fn br_wayland_connect(path: *const i8) -> i32;
    fn br_wl_send(fd: i32, buf: *const u8, len: usize, fds: *const i32, nfds: usize) -> isize;
    fn br_wl_recv(
        fd: i32,
        buf: *mut u8,
        cap: usize,
        fds_out: *mut i32,
        max_fds: usize,
        nfds_out: *mut usize,
        nonblock: i32,
    ) -> isize;
    fn br_memfd_create(name: *const i8, size: usize) -> i32;
    fn br_mmap_ro_fd(fd: i32, len: usize) -> *const u8;
    fn br_mmap_rw_fd(fd: i32, len: usize) -> *mut u8;
    fn br_munmap(ptr: *mut u8, len: usize);
    fn br_close(fd: i32);
    fn br_write_all(fd: i32, buf: *const u8, len: usize) -> isize;
    fn br_read_pipe_timeout(fd: i32, buf: *mut u8, cap: usize, timeout_ms: i32) -> isize;
    fn br_pipe_cloexec(out_fds: *mut i32) -> i32;
    fn br_poll_readable(fd: i32, timeout_ms: i32) -> i32;
    fn br_monotonic_ms() -> u32;
    fn br_bzero(ptr: *mut u8, len: usize);

    // libxkbcommon.so.0 FFI
    fn xkb_context_new(flags: u32) -> *mut XkbContext;
    fn xkb_context_unref(ctx: *mut XkbContext);
    fn xkb_keymap_new_from_names(ctx: *mut XkbContext, names: *const XkbRuleNames, flags: u32) -> *mut XkbKeymap;
    fn xkb_keymap_new_from_buffer(ctx: *mut XkbContext, buf: *const i8, len: usize, format: u32, flags: u32) -> *mut XkbKeymap;
    fn xkb_keymap_unref(km: *mut XkbKeymap);
    fn xkb_state_new(km: *mut XkbKeymap) -> *mut XkbState;
    fn xkb_state_unref(st: *mut XkbState);
    fn xkb_state_update_key(st: *mut XkbState, key: u32, direction: u32) -> u32;
    fn xkb_state_update_mask(
        st: *mut XkbState,
        depressed: u32,
        latched: u32,
        locked: u32,
        dep_layout: u32,
        lat_layout: u32,
        lock_layout: u32,
    ) -> u32;
    fn xkb_state_serialize_mods(st: *mut XkbState, components: u32) -> u32;
    fn xkb_state_key_get_one_sym(st: *mut XkbState, key: u32) -> u32;
    fn xkb_state_key_get_utf8(st: *mut XkbState, key: u32, buf: *mut i8, size: usize) -> i32;
    fn xkb_keymap_mod_get_index(km: *mut XkbKeymap, name: *const i8) -> u32;
}

#[repr(C)]
pub struct XkbContext([u8; 0]);
#[repr(C)]
pub struct XkbKeymap([u8; 0]);
#[repr(C)]
pub struct XkbState([u8; 0]);

#[repr(C)]
struct XkbRuleNames {
    rules: *const i8,
    model: *const i8,
    layout: *const i8,
    variant: *const i8,
    options: *const i8,
}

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
pub const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;

const XKB_STATE_MODS_DEPRESSED: u32 = 1;
const XKB_STATE_MODS_LATCHED: u32 = 2;
const XKB_STATE_MODS_EFFECTIVE: u32 = 8;

const MOD_CTRL: u8 = 1;
const MOD_ALT: u8 = 2;
const MOD_SHIFT: u8 = 4;
const MOD_LOGO: u8 = 8;

/// 28-byte `Copy` keystroke token (`0` heap allocations per keystroke across both `evdev` and `wl_keyboard`).
#[derive(Clone, Copy)]
pub struct KeyPress {
    pub raw_code: u32,
    pub sym: u32,
    pub mods: u8,
    utf8_len: u8,
    utf8: [u8; 16],
}

impl KeyPress {
    #[cfg(test)]
    pub fn synth_key(sym: u32, mods: u8, text: &str) -> Self {
        let mut utf8 = [0u8; 16];
        let b = text.as_bytes();
        let len = b.len().min(15);
        utf8[..len].copy_from_slice(&b[..len]);
        Self { raw_code: 0, sym, mods, utf8_len: len as u8, utf8 }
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
        ((0xffe3..=0xffee).contains(&self.sym)) || ((0xfe01..=0xfe1f).contains(&self.sym))
    }
    #[inline]
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.utf8[..self.utf8_len as usize]).unwrap_or("")
    }
}

#[derive(Clone, Copy, Default)]
struct ModMasks {
    ctrl: u32,
    alt: u32,
    shift: u32,
    logo: u32,
    chord: u32,
}

impl ModMasks {
    fn from_keymap(km: *mut XkbKeymap) -> Self {
        let bit = |name: &std::ffi::CStr| {
            let idx = unsafe { xkb_keymap_mod_get_index(km, name.as_ptr()) };
            if idx < 32 { 1u32 << idx } else { 0 }
        };
        let (ctrl, alt, shift, logo) = (bit(c"Control"), bit(c"Mod1"), bit(c"Shift"), bit(c"Mod4"));
        Self { ctrl, alt, shift, logo, chord: ctrl | alt | logo }
    }
}

pub struct XkbCore {
    ctx: *mut XkbContext,
    km: *mut XkbKeymap,
    wl_st: *mut XkbState,
    mod_masks: ModMasks,
    pub keymap_gen: u64,
    pub wl_locked_mods: u32,
    pub wl_group: u32,
    pub mod_gen: u64,
}

impl XkbCore {
    pub fn new_lazy() -> Result<Self, String> {
        let ctx = unsafe { xkb_context_new(0) };
        if ctx.is_null() {
            return Err("xkb_context_new failed".into());
        }
        Ok(Self {
            ctx,
            km: ptr::null_mut(),
            wl_st: ptr::null_mut(),
            mod_masks: ModMasks::default(),
            keymap_gen: 0,
            wl_locked_mods: 0,
            wl_group: 0,
            mod_gen: 0,
        })
    }

    pub fn ensure_fallback_gb(&mut self) {
        if !self.km.is_null() {
            return;
        }
        let names = XkbRuleNames {
            rules: ptr::null(),
            model: ptr::null(),
            layout: c"gb".as_ptr(),
            variant: ptr::null(),
            options: c"caps:escape".as_ptr(),
        };
        let km = unsafe { xkb_keymap_new_from_names(self.ctx, &names, 0) };
        if !km.is_null() {
            self.wl_st = unsafe { xkb_state_new(km) };
            self.mod_masks = ModMasks::from_keymap(km);
            self.km = km;
            self.keymap_gen = 1;
        }
    }

    #[cfg(test)]
    pub fn new_default_gb() -> Self {
        let mut s = Self::new_lazy().expect("xkb_context_new failed");
        s.ensure_fallback_gb();
        s
    }

    pub fn load_keymap_fd(&mut self, fd: i32, size: usize) {
        let p = unsafe { br_mmap_ro_fd(fd, size) };
        unsafe { br_close(fd) };
        if p.is_null() {
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts(p, size) };
        // Hard firewall against self-poisoning (`C2`): ignore our own ephemeral `xkb_keycodes "brev"` virtual keymap echo!
        if slice.windows(19).any(|w| w == b"xkb_keycodes \"brev\"") {
            unsafe { br_munmap(p as *mut u8, size) };
            return;
        }
        let trimmed = slice.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        let km = if trimmed > 0 {
            unsafe { xkb_keymap_new_from_buffer(self.ctx, p as *const i8, trimmed, 1, 0) }
        } else {
            ptr::null_mut()
        };
        unsafe { br_munmap(p as *mut u8, size) };
        if !km.is_null() {
            let st = unsafe { xkb_state_new(km) };
            if !st.is_null() {
                unsafe {
                    xkb_state_update_mask(st, 0, 0, self.wl_locked_mods, 0, 0, self.wl_group);
                    if !self.wl_st.is_null() {
                        xkb_state_unref(self.wl_st);
                    }
                    if !self.km.is_null() {
                        xkb_keymap_unref(self.km);
                    }
                }
                self.km = km;
                self.wl_st = st;
                self.mod_masks = ModMasks::from_keymap(km);
                self.keymap_gen += 1;
            } else {
                unsafe { xkb_keymap_unref(km) };
            }
        }
    }

    pub fn update_wl_modifiers(&mut self, dep: u32, lat: u32, lock: u32, group: u32) {
        if !self.wl_st.is_null() {
            unsafe { xkb_state_update_mask(self.wl_st, dep, lat, lock, 0, 0, group) };
        }
        if self.wl_locked_mods != lock || self.wl_group != group {
            self.wl_locked_mods = lock;
            self.wl_group = group;
            self.mod_gen += 1;
        }
    }

    pub fn translate_wl_key(&self, evdev_code: u32) -> Option<KeyPress> {
        (!self.wl_st.is_null()).then(|| Self::translate(self.wl_st, self.mod_masks, evdev_code))
    }

    pub fn new_device_state(&self) -> *mut XkbState {
        if self.km.is_null() {
            ptr::null_mut()
        } else {
            let st = unsafe { xkb_state_new(self.km) };
            if !st.is_null() {
                unsafe { xkb_state_update_mask(st, 0, 0, self.wl_locked_mods, 0, 0, self.wl_group) };
            }
            st
        }
    }

    fn translate(st: *mut XkbState, mm: ModMasks, evdev_code: u32) -> KeyPress {
        let xkb_kc = evdev_code + 8;
        let sym = unsafe { xkb_state_key_get_one_sym(st, xkb_kc) };
        let mut raw = [0i8; 16];
        let n = unsafe { xkb_state_key_get_utf8(st, xkb_kc, raw.as_mut_ptr(), raw.len()) };
        let mut utf8 = [0u8; 16];
        let len = n.clamp(0, 15) as usize;
        for i in 0..len {
            utf8[i] = raw[i] as u8;
        }
        let eff = unsafe { xkb_state_serialize_mods(st, XKB_STATE_MODS_EFFECTIVE) };
        let mods = (if (eff & mm.ctrl) != 0 { MOD_CTRL } else { 0 })
            | (if (eff & mm.alt) != 0 { MOD_ALT } else { 0 })
            | (if (eff & mm.shift) != 0 { MOD_SHIFT } else { 0 })
            | (if (eff & mm.logo) != 0 { MOD_LOGO } else { 0 });
        KeyPress {
            raw_code: evdev_code,
            sym,
            mods,
            utf8_len: len as u8,
            utf8,
        }
    }
}

impl Drop for XkbCore {
    fn drop(&mut self) {
        unsafe {
            if !self.wl_st.is_null() {
                xkb_state_unref(self.wl_st);
            }
            if !self.km.is_null() {
                xkb_keymap_unref(self.km);
            }
            if !self.ctx.is_null() {
                xkb_context_unref(self.ctx);
            }
        }
    }
}

/// Unified physical input slot (`kind == 1` keyboard with `XkbState` + 256-bit depressed keyset; `kind == 2` pointer-button device).
pub struct PhysKbd {
    pub rdev: u64,
    pub fd: i32,
    pub pointer_only: bool,
    st: *mut XkbState,
    mod_masks: ModMasks,
    keymap_gen: u64,
    mod_gen: u64,
    held_keys: [u64; 4],
}

impl PhysKbd {
    pub fn new(rdev: u64, fd: i32, pointer_only: bool, core: &XkbCore) -> Self {
        Self {
            rdev,
            fd,
            pointer_only,
            st: if pointer_only { ptr::null_mut() } else { core.new_device_state() },
            mod_masks: core.mod_masks,
            keymap_gen: core.keymap_gen,
            mod_gen: core.mod_gen,
            held_keys: [0; 4],
        }
    }

    pub fn sync_keymap(&mut self, core: &XkbCore) {
        if self.pointer_only {
            return;
        }
        if self.keymap_gen != core.keymap_gen {
            if !self.st.is_null() {
                unsafe { xkb_state_unref(self.st) };
            }
            self.st = core.new_device_state();
            self.mod_masks = core.mod_masks;
            self.keymap_gen = core.keymap_gen;
            self.mod_gen = core.mod_gen;
            // Replay any physically depressed keys onto the newly compiled XkbState so held Shift/Ctrl survive reload!
            if !self.st.is_null() {
                for (wi, &word) in self.held_keys.iter().enumerate() {
                    let mut m = word;
                    while m != 0 {
                        let bit = m.trailing_zeros() as usize;
                        let code = (wi * 64 + bit) as u32;
                        unsafe { xkb_state_update_key(self.st, code + 8, 1) };
                        m &= m - 1;
                    }
                }
            }
        } else if self.mod_gen != core.mod_gen && !self.st.is_null() {
            unsafe {
                let dep = xkb_state_serialize_mods(self.st, XKB_STATE_MODS_DEPRESSED);
                let lat = xkb_state_serialize_mods(self.st, XKB_STATE_MODS_LATCHED);
                xkb_state_update_mask(self.st, dep, lat, core.wl_locked_mods, 0, 0, core.wl_group);
            }
            self.mod_gen = core.mod_gen;
        }
    }

    #[inline]
    pub fn any_key_held(&self) -> bool {
        (self.held_keys[0] | self.held_keys[1] | self.held_keys[2] | self.held_keys[3]) != 0
    }

    #[inline]
    pub fn any_chord_mod_active(&self) -> bool {
        !self.st.is_null()
            && (unsafe { xkb_state_serialize_mods(self.st, XKB_STATE_MODS_EFFECTIVE) } & self.mod_masks.chord) != 0
    }

    #[inline]
    pub fn is_pointer_button(code: u16) -> bool {
        (0x110..=0x117).contains(&code)
    }

    pub fn process_evdev(&mut self, code: u16, val: i32) -> Option<KeyPress> {
        if self.pointer_only || Self::is_pointer_button(code) {
            return None;
        }
        if (code as usize) < 256 {
            let (wi, bi) = ((code as usize) / 64, (code as usize) % 64);
            if val == 1 {
                self.held_keys[wi] |= 1u64 << bi;
            } else if val == 0 {
                self.held_keys[wi] &= !(1u64 << bi);
            }
        }
        if self.st.is_null() {
            return None;
        }
        let xkb_kc = code as u32 + 8;
        match val {
            1 => {
                let kp = XkbCore::translate(self.st, self.mod_masks, code as u32);
                unsafe { xkb_state_update_key(self.st, xkb_kc, 1) };
                Some(kp)
            }
            0 => {
                unsafe { xkb_state_update_key(self.st, xkb_kc, 0) };
                None
            }
            2 => Some(XkbCore::translate(self.st, self.mod_masks, code as u32)),
            _ => None,
        }
    }
}

impl Drop for PhysKbd {
    fn drop(&mut self) {
        if !self.st.is_null() {
            unsafe { xkb_state_unref(self.st) };
        }
        if self.fd >= 0 {
            unsafe { br_close(self.fd) };
        }
    }
}

// --- Zero-Copy Binary Wayland Wire-Protocol Engine with Dense `ObjKind` Lifecycle & FD Table ---

struct OwnedFd(i32);

impl OwnedFd {
    #[inline]
    fn take(mut self) -> i32 {
        let fd = self.0;
        self.0 = -1;
        fd
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { br_close(self.0) };
        }
    }
}

struct ZeroBytes(Vec<u8>);

impl Drop for ZeroBytes {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        if cap > 0 {
            unsafe { br_bzero(self.0.as_mut_ptr(), cap) };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjKind {
    None,
    Display,
    Registry,
    Callback,
    Compositor,
    Shm,
    ShmPool,
    ShmBuffer,
    Surface,
    Seat,
    Keyboard,
    LayerShell,
    LayerSurface,
    VirtualKeyboardMgr,
    VirtualKeyboard,
    DataControlMgr,
    DataControlDevice,
    DataControlSource,
    LockMgr,
    LockNotif,
    ToplevelMgr,
    FocusGrabMgr,
    FocusGrab,
}

enum Arg<'a> {
    U(u32),
    I(i32),
    S(&'a str),
    Fd(i32),
}

struct MsgBuilder {
    buf: Vec<u8>,
    fds: Vec<i32>,
}

impl MsgBuilder {
    fn new() -> Self {
        Self { buf: Vec::with_capacity(256), fds: Vec::new() }
    }
    fn req(&mut self, obj_id: u32, opcode: u16, args: &[Arg<'_>]) {
        let pos = self.buf.len();
        self.buf.extend_from_slice(&obj_id.to_le_bytes());
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        for a in args {
            match *a {
                Arg::U(v) => self.buf.extend_from_slice(&v.to_le_bytes()),
                Arg::I(v) => self.buf.extend_from_slice(&v.to_le_bytes()),
                Arg::S(s) => {
                    self.buf.extend_from_slice(&((s.len() + 1) as u32).to_le_bytes());
                    self.buf.extend_from_slice(s.as_bytes());
                    self.buf.push(0);
                    while !self.buf.len().is_multiple_of(4) {
                        self.buf.push(0);
                    }
                }
                Arg::Fd(fd) => self.fds.push(fd),
            }
        }
        let sz = (self.buf.len() - pos) as u32;
        self.buf[pos + 4..pos + 8].copy_from_slice(&((sz << 16) | opcode as u32).to_le_bytes());
    }
    fn clear_fds(&mut self) {
        for &cfd in &self.fds {
            unsafe { br_close(cfd) };
        }
        self.fds.clear();
    }
}

#[derive(Clone, Copy)]
pub enum WlEvent {
    Configured,
    Closed,
    Key(KeyPress),
    KeyRelease(u32),
    Leave,
    SessionLocked,
    FocusChanged,
    ClipboardCancelled,
}

const MIME_UTF8_CHARSET: u8 = 1;
const MIME_UTF8_STRING: u8 = 2;
const MIME_TEXT_PLAIN: u8 = 4;

struct ShmCanvas {
    pool_id: u32,
    buf_id: u32,
    ptr: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    busy: bool,
}

impl Drop for ShmCanvas {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                br_bzero(self.ptr, self.len);
                br_munmap(self.ptr, self.len);
            }
        }
    }
}

struct OverlaySurface {
    surface_id: u32,
    layer_id: u32,
    grab_id: Option<u32>,
    configured: bool,
    slots: [Option<ShmCanvas>; 2],
    active_slot: usize,
}

struct WlCore {
    fd: i32,
    objs: Vec<ObjKind>,
    free_ids: Vec<u32>,
    rx_fds: VecDeque<i32>,
    tx: MsgBuilder,
    events: VecDeque<WlEvent>,

    registry_id: u32,
    compositor_id: u32,
    shm_id: u32,
    seat_id: u32,
    kbd_id: u32,
    layer_shell_id: u32,
    vkbd_mgr_id: u32,
    vkbd_id: u32,
    vkbd_km_us: bool,
    dc_mgr_id: u32,
    dc_dev_id: u32,
    lock_mgr_id: u32,
    lock_notif_id: u32,
    toplevel_mgr_id: u32,
    focus_grab_mgr_id: u32,

    // Server-created foreign toplevel handles (`oid >= 0xFF00_0000`): (oid, pending_activated, committed_activated, is_terminal)
    toplevels: Vec<(u32, bool, bool, bool)>,
    focused_toplevel: u32,
    focused_is_terminal: bool,

    xkb: XkbCore,
    repeat_rate_hz: u32,
    repeat_delay_ms: u32,
    session_locked: bool,

    pending_offer: (u32, u8),
    sel_offer: (u32, u8),
    own_clipboard: Option<(u32, ZeroBytes)>,
    clipboard_sends: u64,

    scale: u32,
    overlay: Option<OverlaySurface>,
}

pub struct WaylandEngine {
    rx_buf: Box<[u8; 32768]>,
    rx_len: usize,
    c: WlCore,
}

impl WlCore {
    fn alloc_id(&mut self, kind: ObjKind) -> u32 {
        if let Some(id) = self.free_ids.pop() {
            self.objs[id as usize] = kind;
            id
        } else {
            let id = self.objs.len() as u32;
            self.objs.push(kind);
            id
        }
    }

    fn bind_global(&mut self, name: u32, iface: &str, ver: u32, kind: ObjKind) -> u32 {
        let id = self.alloc_id(kind);
        self.tx.req(self.registry_id, 0, &[Arg::U(name), Arg::S(iface), Arg::U(ver), Arg::U(id)]);
        id
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.tx.buf.is_empty() && self.tx.fds.is_empty() {
            return Ok(());
        }
        let mut off = 0usize;
        let mut fds_sent = false;
        while off < self.tx.buf.len() {
            let (fp, fn_) = if !fds_sent && !self.tx.fds.is_empty() {
                (self.tx.fds.as_ptr(), self.tx.fds.len())
            } else {
                (ptr::null(), 0)
            };
            let w = unsafe { br_wl_send(self.fd, self.tx.buf[off..].as_ptr(), self.tx.buf.len() - off, fp, fn_) };
            if w <= 0 {
                if !fds_sent {
                    self.tx.clear_fds();
                }
                self.tx.buf.clear();
                return Err("Wayland socket send failed".into());
            }
            if !fds_sent {
                self.tx.clear_fds();
                fds_sent = true;
            }
            off += w as usize;
        }
        self.tx.buf.clear();
        Ok(())
    }

    #[inline(always)]
    fn le_u32(b: &[u8], off: usize) -> u32 {
        if off + 4 <= b.len() {
            u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
        } else {
            0
        }
    }

    fn read_wire_str<'a>(pl: &'a [u8], off: &mut usize) -> &'a str {
        if *off + 4 > pl.len() {
            return "";
        }
        let slen = Self::le_u32(pl, *off) as usize;
        *off += 4;
        if slen == 0 || *off > pl.len() || slen > pl.len() - *off {
            return "";
        }
        let s = std::str::from_utf8(&pl[*off..*off + slen - 1]).unwrap_or("");
        *off = off.saturating_add(slen.saturating_add(3) & !3).min(pl.len());
        s
    }

    fn dispatch(&mut self, oid: u32, op: u16, pl: &[u8], wait_cb: Option<u32>, cb_done: &mut bool) {
        let u32_at = |o: usize| Self::le_u32(pl, o);

        let kind = self.objs.get(oid as usize).copied().unwrap_or(ObjKind::None);

        // Algebraic FD-Signature Law (`C1`): pop every FD-carrying Wayland event into an RAII `OwnedFd`
        // unconditionally by `(ObjKind, opcode)` BEFORE any branch — retired objects auto-close FDs on drop!
        let mut ev_fd: Option<OwnedFd> = match (kind, op) {
            (ObjKind::Keyboard, 0) | (ObjKind::DataControlSource, 0) => self.rx_fds.pop_front().map(OwnedFd),
            _ => None,
        };

        if kind == ObjKind::Display {
            if op == 0 {
                let mut off = 8;
                eprintln!(
                    "brev: Wayland protocol error on obj {}: {} ({})",
                    u32_at(0),
                    u32_at(4),
                    Self::read_wire_str(pl, &mut off)
                );
            } else if op == 1 {
                // `wl_display.delete_id(dead_id)`: sole point where client IDs may be recycled (`M3`)!
                let dead = u32_at(0) as usize;
                if dead >= 2 && dead < self.objs.len() && self.objs[dead] != ObjKind::None {
                    self.objs[dead] = ObjKind::None;
                    self.free_ids.push(dead as u32);
                }
            }
            return;
        }

        if kind == ObjKind::Callback {
            if Some(oid) == wait_cb && op == 0 {
                *cb_done = true;
            }
            return;
        }

        if kind == ObjKind::Registry && op == 0 {
            let name = u32_at(0);
            let mut off = 4;
            let iface = Self::read_wire_str(pl, &mut off);
            let ver = u32_at(off);
            match iface {
                "wl_compositor" if self.compositor_id == 0 => {
                    self.compositor_id = self.bind_global(name, iface, ver.min(6), ObjKind::Compositor);
                }
                "wl_shm" if self.shm_id == 0 => {
                    self.shm_id = self.bind_global(name, iface, ver.min(2), ObjKind::Shm);
                }
                "wl_seat" if self.seat_id == 0 => {
                    self.seat_id = self.bind_global(name, iface, ver.min(8), ObjKind::Seat);
                }
                "zwlr_layer_shell_v1" if self.layer_shell_id == 0 => {
                    self.layer_shell_id = self.bind_global(name, iface, ver.min(4), ObjKind::LayerShell);
                }
                "zwp_virtual_keyboard_manager_v1" if self.vkbd_mgr_id == 0 => {
                    self.vkbd_mgr_id = self.bind_global(name, iface, 1, ObjKind::VirtualKeyboardMgr);
                }
                "ext_data_control_manager_v1" if self.dc_mgr_id == 0 => {
                    self.dc_mgr_id = self.bind_global(name, iface, 1, ObjKind::DataControlMgr);
                }
                "hyprland_lock_notifier_v1" if self.lock_mgr_id == 0 => {
                    self.lock_mgr_id = self.bind_global(name, iface, 1, ObjKind::LockMgr);
                }
                "zwlr_foreign_toplevel_manager_v1" if self.toplevel_mgr_id == 0 => {
                    self.toplevel_mgr_id = self.bind_global(name, iface, ver.min(3), ObjKind::ToplevelMgr);
                }
                "hyprland_focus_grab_manager_v1" if self.focus_grab_mgr_id == 0 => {
                    self.focus_grab_mgr_id = self.bind_global(name, iface, 1, ObjKind::FocusGrabMgr);
                }
                _ => {}
            }
            return;
        }

        if kind == ObjKind::ToplevelMgr && op == 0 {
            let tid = u32_at(0);
            if tid != 0 && !self.toplevels.iter().any(|&(id, _, _, _)| id == tid) {
                self.toplevels.push((tid, false, false, false));
            }
            return;
        }

        // Server-allocated `zwlr_foreign_toplevel_handle_v1` events (`app_id=1, state=4, done=5, closed=6`; `destroy` req=7)
        if let Some(tpos) = self.toplevels.iter().position(|&(id, _, _, _)| id == oid) {
            match op {
                1 => {
                    let mut off = 0;
                    let app_id = Self::read_wire_str(pl, &mut off);
                    let is_term = is_terminal_app_id(app_id);
                    self.toplevels[tpos].3 = is_term;
                    if self.focused_toplevel == oid {
                        self.focused_is_terminal = is_term;
                    }
                }
                4 => {
                    let arr_bytes = u32_at(0) as usize;
                    let mut active = false;
                    if 4 + arr_bytes <= pl.len() {
                        for &chunk in pl[4..4 + arr_bytes].as_chunks::<4>().0 {
                            if u32::from_le_bytes(chunk) == 2 {
                                active = true;
                                break;
                            }
                        }
                    }
                    self.toplevels[tpos].1 = active;
                }
                5 => {
                    let pend = self.toplevels[tpos].1;
                    self.toplevels[tpos].2 = pend;
                    let (new_focus, is_term) = self
                        .toplevels
                        .iter()
                        .find(|&&(_, _, act, _)| act)
                        .map_or((0, false), |&(id, _, _, term)| (id, term));
                    self.focused_is_terminal = is_term;
                    if new_focus != self.focused_toplevel {
                        let had_prev = self.focused_toplevel != 0;
                        self.focused_toplevel = new_focus;
                        if had_prev || new_focus != 0 {
                            self.events.push_back(WlEvent::FocusChanged);
                        }
                    }
                }
                6 => {
                    let was_focused = self.focused_toplevel == oid;
                    self.toplevels.swap_remove(tpos);
                    self.tx.req(oid, 7, &[]);
                    if was_focused {
                        self.focused_toplevel = 0;
                        self.focused_is_terminal = false;
                        self.events.push_back(WlEvent::FocusChanged);
                    }
                }
                _ => {}
            }
            return;
        }

        if kind == ObjKind::FocusGrab {
            if op == 0 {
                // `hyprland_focus_grab_v1.cleared`: user clicked outside or another grab superseded us.
                if let Some(ref mut ov) = self.overlay
                    && ov.grab_id == Some(oid)
                {
                    ov.grab_id = None;
                    self.tx.req(oid, 3, &[]);
                    self.events.push_back(WlEvent::Closed);
                }
            }
            return;
        }

        if kind == ObjKind::LockNotif {
            if op == 0 {
                self.session_locked = true;
                self.events.push_back(WlEvent::SessionLocked);
            } else if op == 1 {
                self.session_locked = false;
            }
            return;
        }

        if kind == ObjKind::Seat && op == 0 {
            if (u32_at(0) & 2) != 0 && self.kbd_id == 0 {
                self.kbd_id = self.alloc_id(ObjKind::Keyboard);
                self.tx.req(self.seat_id, 1, &[Arg::U(self.kbd_id)]);
            }
            return;
        }

        if kind == ObjKind::Keyboard && oid == self.kbd_id {
            match op {
                0 => {
                    if let Some(ofd) = ev_fd.take() {
                        let (fmt, sz) = (u32_at(0), u32_at(4) as usize);
                        if fmt == 1 && sz > 0 {
                            self.xkb.load_keymap_fd(ofd.take(), sz);
                        }
                    }
                }
                2 => self.events.push_back(WlEvent::Leave),
                3 if self.overlay.is_some() => {
                    let (key, state) = (u32_at(8), u32_at(12));
                    if state == 1 {
                        if let Some(kp) = self.xkb.translate_wl_key(key) {
                            self.events.push_back(WlEvent::Key(kp));
                        }
                    } else if state == 0 {
                        self.events.push_back(WlEvent::KeyRelease(key));
                    }
                }
                4 => self.xkb.update_wl_modifiers(u32_at(4), u32_at(8), u32_at(12), u32_at(16)),
                5 => {
                    self.repeat_rate_hz = (u32_at(0) as i32).max(0) as u32;
                    self.repeat_delay_ms = (u32_at(4) as i32).max(1) as u32;
                }
                _ => {}
            }
            return;
        }

        if kind == ObjKind::ShmBuffer && op == 0 {
            if let Some(ref mut ov) = self.overlay {
                for slot in &mut ov.slots {
                    if let Some(s) = slot
                        && s.buf_id == oid
                    {
                        s.busy = false;
                    }
                }
            }
            return;
        }

        if let Some(ref mut ov) = self.overlay {
            if oid == ov.surface_id && op == 2 {
                let sc = (u32_at(0) as i32).max(1) as u32;
                if self.scale != sc {
                    self.scale = sc;
                    if ov.configured {
                        self.events.push_back(WlEvent::Configured);
                    }
                }
                return;
            }
            if oid == ov.layer_id {
                if op == 0 {
                    self.tx.req(ov.layer_id, 6, &[Arg::U(u32_at(0))]);
                    ov.configured = true;
                    self.events.push_back(WlEvent::Configured);
                } else if op == 1 {
                    self.events.push_back(WlEvent::Closed);
                }
                return;
            }
        }

        if kind == ObjKind::DataControlDevice && oid == self.dc_dev_id {
            match op {
                0 => {
                    let prev_pending = self.pending_offer.0;
                    if prev_pending != 0 && prev_pending != self.sel_offer.0 {
                        self.tx.req(prev_pending, 1, &[]);
                    }
                    self.pending_offer = (u32_at(0), 0);
                }
                1 => {
                    let offer_id = u32_at(0);
                    if self.sel_offer.0 != 0 && self.sel_offer.0 != offer_id {
                        self.tx.req(self.sel_offer.0, 1, &[]);
                    }
                    if offer_id == 0 {
                        self.sel_offer = (0, 0);
                        if let Some((old_src, _)) = self.own_clipboard.take() {
                            self.tx.req(old_src, 1, &[]);
                            self.events.push_back(WlEvent::ClipboardCancelled);
                        }
                    } else if offer_id == self.pending_offer.0 {
                        self.sel_offer = self.pending_offer;
                        self.pending_offer = (0, 0);
                    } else {
                        self.sel_offer = (offer_id, 0);
                    }
                }
                3 => {
                    // `primary_selection(offer_id)` (`M3`): immediately destroy unused primary-selection offers!
                    let offer_id = u32_at(0);
                    if offer_id != 0 {
                        if self.pending_offer.0 == offer_id {
                            self.pending_offer = (0, 0);
                        }
                        if self.sel_offer.0 != offer_id {
                            self.tx.req(offer_id, 1, &[]);
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if oid != 0 && (oid == self.pending_offer.0 || oid == self.sel_offer.0) && op == 0 {
            let mut off = 0;
            let bit = match Self::read_wire_str(pl, &mut off) {
                "text/plain;charset=utf-8" => MIME_UTF8_CHARSET,
                "UTF8_STRING" => MIME_UTF8_STRING,
                "text/plain" => MIME_TEXT_PLAIN,
                _ => 0,
            };
            if oid == self.pending_offer.0 {
                self.pending_offer.1 |= bit;
            }
            if oid == self.sel_offer.0 {
                self.sel_offer.1 |= bit;
            }
            return;
        }

        if kind == ObjKind::DataControlSource {
            if op == 0 {
                // Only write clipboard bytes if `oid` is still the active source; otherwise `ev_fd` auto-closes on drop!
                if let Some((src_id, ref data)) = self.own_clipboard
                    && oid == src_id
                    && let Some(ofd) = ev_fd.take()
                {
                    let wfd = ofd.take();
                    unsafe {
                        br_write_all(wfd, data.0.as_ptr(), data.0.len());
                        br_close(wfd);
                    }
                    self.clipboard_sends = self.clipboard_sends.wrapping_add(1);
                }
            } else if op == 1 {
                let was_active = self.own_clipboard.as_ref().is_some_and(|&(src_id, _)| src_id == oid);
                if was_active {
                    self.own_clipboard = None;
                    self.tx.req(oid, 1, &[]);
                    self.events.push_back(WlEvent::ClipboardCancelled);
                }
            }
        }
    }
}

struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> fmt::Write for SliceWriter<'a> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let b = s.as_bytes();
        if self.pos + b.len() > self.buf.len() {
            return Err(fmt::Error);
        }
        self.buf[self.pos..self.pos + b.len()].copy_from_slice(b);
        self.pos += b.len();
        Ok(())
    }
}

impl WaylandEngine {
    pub fn connect() -> Result<Self, String> {
        let rt = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR unset")?;
        let disp = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let sock = if disp.starts_with('/') { disp } else { format!("{rt}/{disp}") };
        let cs = CString::new(sock.as_str()).map_err(|_| "invalid socket path")?;
        let fd = unsafe { br_wayland_connect(cs.as_ptr()) };
        if fd < 0 {
            return Err(format!("failed to connect to Wayland socket {sock}"));
        }

        let xkb = match XkbCore::new_lazy() {
            Ok(x) => x,
            Err(e) => {
                unsafe { br_close(fd) };
                return Err(e);
            }
        };

        let mut eng = Self {
            rx_buf: Box::new([0u8; 32768]),
            rx_len: 0,
            c: WlCore {
                fd,
                objs: vec![ObjKind::None, ObjKind::Display, ObjKind::Registry],
                free_ids: Vec::new(),
                rx_fds: VecDeque::new(),
                tx: MsgBuilder::new(),
                events: VecDeque::with_capacity(32),
                registry_id: 2,
                compositor_id: 0,
                shm_id: 0,
                seat_id: 0,
                kbd_id: 0,
                layer_shell_id: 0,
                vkbd_mgr_id: 0,
                vkbd_id: 0,
                vkbd_km_us: false,
                dc_mgr_id: 0,
                dc_dev_id: 0,
                lock_mgr_id: 0,
                lock_notif_id: 0,
                toplevel_mgr_id: 0,
                focus_grab_mgr_id: 0,
                toplevels: Vec::new(),
                focused_toplevel: 0,
                focused_is_terminal: false,
                xkb,
                repeat_rate_hz: 30,
                repeat_delay_ms: 250,
                session_locked: false,
                pending_offer: (0, 0),
                sel_offer: (0, 0),
                own_clipboard: None,
                clipboard_sends: 0,
                scale: 1,
                overlay: None,
            },
        };

        eng.c.tx.req(1, 1, &[Arg::U(eng.c.registry_id)]);
        eng.roundtrip()?;

        if eng.c.vkbd_mgr_id != 0 && eng.c.seat_id != 0 {
            eng.c.vkbd_id = eng.c.alloc_id(ObjKind::VirtualKeyboard);
            eng.c.tx.req(eng.c.vkbd_mgr_id, 0, &[Arg::U(eng.c.seat_id), Arg::U(eng.c.vkbd_id)]);
        }
        if eng.c.lock_mgr_id != 0 {
            eng.c.lock_notif_id = eng.c.alloc_id(ObjKind::LockNotif);
            eng.c.tx.req(eng.c.lock_mgr_id, 1, &[Arg::U(eng.c.lock_notif_id)]);
        }
        if eng.c.dc_mgr_id != 0 && eng.c.seat_id != 0 {
            eng.c.dc_dev_id = eng.c.alloc_id(ObjKind::DataControlDevice);
            eng.c.tx.req(eng.c.dc_mgr_id, 1, &[Arg::U(eng.c.dc_dev_id), Arg::U(eng.c.seat_id)]);
        }
        eng.roundtrip()?;
        if eng.c.kbd_id != 0 && eng.c.xkb.km.is_null() {
            eng.roundtrip()?;
        }
        eng.c.xkb.ensure_fallback_gb();
        Ok(eng)
    }

    #[inline]
    pub fn fd(&self) -> i32 {
        self.c.fd
    }
    #[inline]
    pub fn xkb(&self) -> &XkbCore {
        &self.c.xkb
    }
    #[inline]
    pub fn scale(&self) -> u32 {
        self.c.scale
    }
    #[inline]
    pub fn repeat_info(&self) -> (u32, u32) {
        (self.c.repeat_rate_hz, self.c.repeat_delay_ms)
    }
    #[inline]
    pub fn session_locked(&self) -> bool {
        self.c.session_locked
    }
    #[inline]
    pub fn overlay_open(&self) -> bool {
        self.c.overlay.is_some()
    }
    #[inline]
    pub fn overlay_configured(&self) -> bool {
        self.c.overlay.as_ref().is_some_and(|o| o.configured)
    }
    #[inline]
    pub fn owns_clipboard(&self) -> bool {
        self.c.own_clipboard.is_some()
    }
    #[inline]
    pub fn pop_event(&mut self) -> Option<WlEvent> {
        self.c.events.pop_front()
    }

    fn recv_once(&mut self, nonblock: bool) -> Result<bool, String> {
        if self.rx_len >= self.rx_buf.len() {
            return Err("Wayland wire frame exceeded 32 KiB buffer".into());
        }
        let mut fds = [0i32; 16];
        let mut nfds = 0usize;
        let r = unsafe {
            br_wl_recv(
                self.c.fd,
                self.rx_buf[self.rx_len..].as_mut_ptr(),
                self.rx_buf.len() - self.rx_len,
                fds.as_mut_ptr(),
                fds.len(),
                &mut nfds,
                i32::from(nonblock),
            )
        };
        if r == -2 {
            return Ok(false);
        }
        if r <= 0 {
            return Err("Wayland compositor closed connection".into());
        }
        self.rx_len += r as usize;
        for &f in &fds[..nfds] {
            self.c.rx_fds.push_back(f);
        }
        Ok(true)
    }

    fn parse_in_place(&mut self, wait_cb: Option<u32>, cb_done: &mut bool) -> Result<(), String> {
        let mut pos = 0usize;
        while pos + 8 <= self.rx_len {
            let oid = WlCore::le_u32(&self.rx_buf[..], pos);
            let w1 = WlCore::le_u32(&self.rx_buf[..], pos + 4);
            let size = (w1 >> 16) as usize;
            let op = (w1 & 0xFFFF) as u16;
            if size < 8 || !size.is_multiple_of(4) {
                return Err(format!("Malformed Wayland wire frame header (oid={oid}, size={size})"));
            }
            if pos + size > self.rx_len {
                break;
            }
            self.c.dispatch(oid, op, &self.rx_buf[pos + 8..pos + size], wait_cb, cb_done);
            pos += size;
        }
        if pos > 0 {
            self.rx_buf.copy_within(pos..self.rx_len, 0);
            self.rx_len -= pos;
        }
        Ok(())
    }

    pub fn roundtrip(&mut self) -> Result<(), String> {
        let cb = self.c.alloc_id(ObjKind::Callback);
        self.c.tx.req(1, 0, &[Arg::U(cb)]);
        self.c.flush()?;

        let mut done = false;
        while !done {
            self.recv_once(false)?;
            self.parse_in_place(Some(cb), &mut done)?;
            self.c.flush()?;
        }
        Ok(())
    }

    pub fn pump_nonblocking(&mut self) -> Result<(), String> {
        while self.recv_once(true)? {
            let mut dummy = false;
            self.parse_in_place(None, &mut dummy)?;
        }
        self.c.flush()
    }

    // --- Dynamic Zero-Idle-RAM Double-Buffered Overlay Layer Surface ---

    pub fn open_overlay(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.c.overlay.is_some() || self.c.session_locked {
            return Ok(());
        }
        if self.c.compositor_id == 0 || self.c.layer_shell_id == 0 || self.c.shm_id == 0 {
            return Err("Wayland compositor missing layer-shell or shm".into());
        }
        let surface_id = self.c.alloc_id(ObjKind::Surface);
        let layer_id = self.c.alloc_id(ObjKind::LayerSurface);
        self.c.tx.req(self.c.compositor_id, 0, &[Arg::U(surface_id)]);
        self.c.tx.req(
            self.c.layer_shell_id,
            0,
            &[Arg::U(layer_id), Arg::U(surface_id), Arg::U(0), Arg::U(3), Arg::S("brev")],
        );
        self.c.tx.req(layer_id, 0, &[Arg::U(w), Arg::U(h)]);
        self.c.tx.req(layer_id, 4, &[Arg::U(1)]);
        self.c.tx.req(surface_id, 6, &[]);
        self.c.overlay = Some(OverlaySurface {
            surface_id,
            layer_id,
            grab_id: None,
            configured: false,
            slots: [None, None],
            active_slot: 0,
        });
        self.c.flush()
    }

    pub fn close_overlay(&mut self) {
        let Some(ov) = self.c.overlay.take() else { return };
        if let Some(gid) = ov.grab_id {
            self.c.tx.req(gid, 3, &[]);
        }
        for shm in ov.slots.into_iter().flatten() {
            self.c.tx.req(shm.buf_id, 0, &[]);
            self.c.tx.req(shm.pool_id, 1, &[]);
        }
        self.c.tx.req(ov.layer_id, 7, &[]);
        self.c.tx.req(ov.surface_id, 0, &[]);
        let _ = self.c.flush();
    }

    pub fn ensure_canvas(&mut self, pw: u32, ph: u32) -> Option<&mut [u8]> {
        let need = (pw as usize).checked_mul(ph as usize)?.checked_mul(4)?;
        let ov = self.c.overlay.as_ref()?;
        // Choose a released (`!busy`) slot first (`M5` tear-free swapchain); only fall back if both are busy.
        let chosen = if ov.slots[0].as_ref().is_none_or(|s| !s.busy) {
            0
        } else if ov.slots[1].as_ref().is_none_or(|s| !s.busy) {
            1
        } else {
            1 - ov.active_slot
        };

        let needs_alloc = ov.slots[chosen].as_ref().is_none_or(|s| s.w != pw || s.h != ph);

        if needs_alloc {
            let old = self.c.overlay.as_mut()?.slots[chosen].take();
            if let Some(old) = old {
                self.c.tx.req(old.buf_id, 0, &[]);
                self.c.tx.req(old.pool_id, 1, &[]);
            }
            let mfd = unsafe { br_memfd_create(c"brev-shm".as_ptr(), need) };
            if mfd < 0 {
                return None;
            }
            let ptr = unsafe { br_mmap_rw_fd(mfd, need) };
            if ptr.is_null() {
                unsafe { br_close(mfd) };
                return None;
            }

            let pool_id = self.c.alloc_id(ObjKind::ShmPool);
            let buf_id = self.c.alloc_id(ObjKind::ShmBuffer);
            self.c.tx.req(self.c.shm_id, 0, &[Arg::U(pool_id), Arg::Fd(mfd), Arg::I(need as i32)]);
            self.c.tx.req(
                pool_id,
                0,
                &[Arg::U(buf_id), Arg::I(0), Arg::I(pw as i32), Arg::I(ph as i32), Arg::I((pw * 4) as i32), Arg::U(0)],
            );
            self.c.overlay.as_mut()?.slots[chosen] = Some(ShmCanvas {
                pool_id,
                buf_id,
                ptr,
                len: need,
                w: pw,
                h: ph,
                busy: false,
            });
        }

        let ov_mut = self.c.overlay.as_mut()?;
        ov_mut.active_slot = chosen;
        let shm = ov_mut.slots[chosen].as_ref()?;
        Some(unsafe { std::slice::from_raw_parts_mut(shm.ptr, shm.len) })
    }

    pub fn present_canvas(&mut self) -> Result<(), String> {
        let Some(ref mut ov) = self.c.overlay else { return Ok(()) };
        let slot = ov.active_slot;
        let Some(ref mut shm) = ov.slots[slot] else { return Ok(()) };
        shm.busy = true;
        let (surf_id, buf_id, w, h, need_grab) = (
            ov.surface_id,
            shm.buf_id,
            shm.w as i32,
            shm.h as i32,
            ov.grab_id.is_none() && self.c.focus_grab_mgr_id != 0,
        );
        self.c.tx.req(surf_id, 8, &[Arg::I(self.c.scale as i32)]);
        self.c.tx.req(surf_id, 1, &[Arg::U(buf_id), Arg::I(0), Arg::I(0)]);
        self.c.tx.req(surf_id, 9, &[Arg::I(0), Arg::I(0), Arg::I(w), Arg::I(h)]);
        self.c.tx.req(surf_id, 6, &[]);
        if need_grab {
            let gid = self.c.alloc_id(ObjKind::FocusGrab);
            self.c.tx.req(self.c.focus_grab_mgr_id, 0, &[Arg::U(gid)]);
            self.c.tx.req(gid, 0, &[Arg::U(surf_id)]);
            self.c.tx.req(gid, 2, &[]);
            if let Some(ref mut ov2) = self.c.overlay {
                ov2.grab_id = Some(gid);
            }
        }
        self.c.flush()
    }

    // --- Bounded, Non-Deadlocking Clipboard Read/Write (Explicit Non-Secret Ctrl+Y / Ctrl+V Only) ---

    pub fn read_clipboard(&mut self) -> Option<Vec<u8>> {
        if let Some((_, ref bytes)) = self.c.own_clipboard {
            return Some(bytes.0.clone());
        }
        let (offer_id, mask) = self.c.sel_offer;
        if offer_id == 0 || mask == 0 {
            return None;
        }
        let chosen = if (mask & MIME_UTF8_CHARSET) != 0 {
            "text/plain;charset=utf-8"
        } else if (mask & MIME_UTF8_STRING) != 0 {
            "UTF8_STRING"
        } else {
            "text/plain"
        };

        let mut fds = [0i32; 2];
        if unsafe { br_pipe_cloexec(fds.as_mut_ptr()) } < 0 {
            return None;
        }
        self.c.tx.req(offer_id, 0, &[Arg::S(chosen), Arg::Fd(fds[1])]);
        if self.c.flush().is_err() {
            unsafe { br_close(fds[0]) };
            return None;
        }

        let mut out = vec![0u8; 256 * 1024];
        let r = unsafe { br_read_pipe_timeout(fds[0], out.as_mut_ptr(), out.len(), 150) };
        unsafe { br_close(fds[0]) };
        (r > 0).then(|| {
            out.truncate(r as usize);
            out
        })
    }

    pub fn set_clipboard(&mut self, bytes: Vec<u8>) {
        if self.c.dc_mgr_id == 0 || self.c.dc_dev_id == 0 {
            return;
        }
        if let Some((old_src, _)) = self.c.own_clipboard.take() {
            self.c.tx.req(old_src, 1, &[]);
        }
        let src = self.c.alloc_id(ObjKind::DataControlSource);
        self.c.tx.req(self.c.dc_mgr_id, 0, &[Arg::U(src)]);
        for mime in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
            self.c.tx.req(src, 0, &[Arg::S(mime)]);
        }
        self.c.tx.req(self.c.dc_dev_id, 0, &[Arg::U(src)]);
        self.c.own_clipboard = Some((src, ZeroBytes(bytes)));
        let _ = self.c.flush();
    }
}

impl crate::textarea::Clipboard for WaylandEngine {
    fn read(&mut self) -> Option<Vec<u8>> {
        self.read_clipboard()
    }
    fn write(&mut self, bytes: Vec<u8>) {
        self.set_clipboard(bytes);
    }
}

// --- Single-Source-of-Truth Real PC105 Physical Evdev Keymap & Injection Planner ---

/// All 48 real physical printable ASCII keys (`evdev`, unshifted, shifted, XKB unshifted sym, XKB shifted sym).
/// Every keycode maps to a guaranteed valid printable `DomCode` in Chromium/Brave/Electron/Firefox/Kitty/XWayland
/// with zero collisions against navigation (`108..111`), media (`113..115`), Super (`125..126`), or `DomCode::NONE`.
pub const US_KEYS: &[(u32, char, char, &str, &str)] = &[
    (2, '1', '!', "1", "exclam"),
    (3, '2', '@', "2", "at"),
    (4, '3', '#', "3", "numbersign"),
    (5, '4', '$', "4", "dollar"),
    (6, '5', '%', "5", "percent"),
    (7, '6', '^', "6", "asciicircum"),
    (8, '7', '&', "7", "ampersand"),
    (9, '8', '*', "8", "asterisk"),
    (10, '9', '(', "9", "parenleft"),
    (11, '0', ')', "0", "parenright"),
    (12, '-', '_', "minus", "underscore"),
    (13, '=', '+', "equal", "plus"),
    (16, 'q', 'Q', "q", "Q"),
    (17, 'w', 'W', "w", "W"),
    (18, 'e', 'E', "e", "E"),
    (19, 'r', 'R', "r", "R"),
    (20, 't', 'T', "t", "T"),
    (21, 'y', 'Y', "y", "Y"),
    (22, 'u', 'U', "u", "U"),
    (23, 'i', 'I', "i", "I"),
    (24, 'o', 'O', "o", "O"),
    (25, 'p', 'P', "p", "P"),
    (26, '[', '{', "bracketleft", "braceleft"),
    (27, ']', '}', "bracketright", "braceright"),
    (30, 'a', 'A', "a", "A"),
    (31, 's', 'S', "s", "S"),
    (32, 'd', 'D', "d", "D"),
    (33, 'f', 'F', "f", "F"),
    (34, 'g', 'G', "g", "G"),
    (35, 'h', 'H', "h", "H"),
    (36, 'j', 'J', "j", "J"),
    (37, 'k', 'K', "k", "K"),
    (38, 'l', 'L', "l", "L"),
    (39, ';', ':', "semicolon", "colon"),
    (40, '\'', '"', "apostrophe", "quotedbl"),
    (41, '`', '~', "grave", "asciitilde"),
    (43, '\\', '|', "backslash", "bar"),
    (44, 'z', 'Z', "z", "Z"),
    (45, 'x', 'X', "x", "X"),
    (46, 'c', 'C', "c", "C"),
    (47, 'v', 'V', "v", "V"),
    (48, 'b', 'B', "b", "B"),
    (49, 'n', 'N', "n", "N"),
    (50, 'm', 'M', "m", "M"),
    (51, ',', '<', "comma", "less"),
    (52, '.', '>', "period", "greater"),
    (53, '/', '?', "slash", "question"),
    (57, ' ', ' ', "space", "space"),
];

pub const EV_BACKSPACE: u32 = 14;
pub const EV_TAB: u32 = 15;
pub const EV_ENTER: u32 = 28;
pub const EV_LCTRL: u32 = 29;
pub const EV_LSHIFT: u32 = 42;
pub const EV_V: u32 = 47;
pub const EV_102ND: u32 = 86; // DomCode::INTL_BACKSLASH — safe printable slot for 1 non-ASCII char (e.g. '—')
pub const EV_LEFT: u32 = 105;

pub const XKB_MOD_SHIFT: u32 = 1 << 0;
pub const XKB_MOD_CTRL: u32 = 1 << 2;

/// Non-secret expansions at or above this character count use instant clipboard paste; shorter snippets, secrets,
/// and expansions while a non-text clipboard (e.g. PNG screenshot) is active type directly via safe PC105 US-QWERTY.
pub const PASTE_MIN_CHARS: usize = 24;

#[inline]
pub const fn should_use_paste(char_count: usize, is_secret: bool, has_dc: bool, has_nontext_clip: bool) -> bool {
    !is_secret && has_dc && !has_nontext_clip && char_count >= PASTE_MIN_CHARS
}

pub fn is_terminal_app_id(app_id: &str) -> bool {
    let lc = app_id.trim().to_ascii_lowercase();
    if lc.is_empty() {
        return false;
    }
    if lc.contains("kitty") || lc.contains("term") {
        return true;
    }
    matches!(
        lc.as_str(),
        "alacritty"
            | "foot"
            | "footclient"
            | "wezterm"
            | "org.wezfurlong.wezterm"
            | "com.mitchellh.ghostty"
            | "ghostty"
            | "konsole"
            | "urxvt"
            | "st"
            | "rio"
            | "contour"
            | "zutty"
            | "tilix"
            | "gatekeeper"
            | "mw"
            | "screenshot-ask"
            | "filepicker"
            | "study_maintenance"
    )
}

#[inline]
pub fn ascii_to_evdev(ch: char) -> Option<(u32, bool)> {
    for &(ev, lo, hi, _, _) in US_KEYS {
        if ch == lo {
            return Some((ev, false));
        }
        if ch == hi {
            return Some((ev, true));
        }
    }
    None
}

/// Writes the canonical US-QWERTY keymap (plus optional single Unicode char on `KEY_102ND`) into `dst`.
pub fn write_us_keymap(dst: &mut [u8], extra_u: Option<char>) -> usize {
    let mut w = SliceWriter { buf: dst, pos: 0 };
    let _ = w.write_str(
        "xkb_keymap {\n  xkb_keycodes \"brev\" {\n    minimum = 8;\n    maximum = 120;\n    <BKSP> = 22;\n    <TAB> = 23;\n    <RTRN> = 36;\n    <LCTL> = 37;\n    <LFSH> = 50;\n    <LEFT> = 113;\n",
    );
    for (i, &(ev, _, _, _, _)) in US_KEYS.iter().enumerate() {
        let _ = writeln!(w, "    <K{i:02}> = {};", ev + 8);
    }
    if extra_u.is_some() {
        let _ = writeln!(w, "    <LSGT> = {};", EV_102ND + 8);
    }
    let _ = w.write_str(
        "  };\n  xkb_types \"brev\" {\n    type \"ONE_LEVEL\" { modifiers = none; map[none] = Level1; };\n    type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; };\n  };\n  xkb_compatibility \"brev\" { };\n  xkb_symbols \"brev\" {\n    key <BKSP> { [ BackSpace ] };\n    key <TAB> { [ Tab ] };\n    key <RTRN> { [ Return ] };\n    key <LCTL> { [ Control_L ] };\n    key <LFSH> { [ Shift_L ] };\n    key <LEFT> { [ Left ] };\n    modifier_map Shift { <LFSH> };\n    modifier_map Control { <LCTL> };\n",
    );
    for (i, &(_, _, _, s0, s1)) in US_KEYS.iter().enumerate() {
        if s0 == s1 {
            let _ = writeln!(w, "    key <K{i:02}> {{ [ {s0} ] }};");
        } else {
            let _ = writeln!(w, "    key <K{i:02}> {{ type = \"TWO_LEVEL\", [ {s0}, {s1} ] }};");
        }
    }
    if let Some(ch) = extra_u {
        let _ = writeln!(w, "    key <LSGT> {{ [ U{:04X} ] }};", ch as u32);
    }
    let _ = w.write_str("  };\n};\n\0");
    w.pos
}

/// Writes a Level-1 Unicode keymap reusing the first `uniq.len()` (<= 47) safe printable PC105 `evdev` keycodes.
pub fn write_unicode_keymap(dst: &mut [u8], uniq: &[char]) -> usize {
    let mut w = SliceWriter { buf: dst, pos: 0 };
    let _ = w.write_str(
        "xkb_keymap {\n  xkb_keycodes \"brev\" {\n    minimum = 8;\n    maximum = 120;\n    <BKSP> = 22;\n    <TAB> = 23;\n    <RTRN> = 36;\n    <LEFT> = 113;\n",
    );
    for (i, &(ev, _, _, _, _)) in US_KEYS.iter().take(uniq.len()).enumerate() {
        let _ = writeln!(w, "    <U{i:02}> = {};", ev + 8);
    }
    let _ = w.write_str(
        "  };\n  xkb_types \"brev\" {\n    type \"ONE_LEVEL\" { modifiers = none; map[none] = Level1; };\n  };\n  xkb_compatibility \"brev\" { };\n  xkb_symbols \"brev\" {\n    key <BKSP> { [ BackSpace ] };\n    key <TAB> { [ Tab ] };\n    key <RTRN> { [ Return ] };\n    key <LEFT> { [ Left ] };\n",
    );
    for (i, &ch) in uniq.iter().take(US_KEYS.len()).enumerate() {
        let _ = writeln!(w, "    key <U{i:02}> {{ [ U{:04X} ] }};", ch as u32);
    }
    let _ = w.write_str("  };\n};\n\0");
    w.pos
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VkbdOp {
    Key(u32, u32), // (evdev_code, state: 1=down, 0=up)
    Mods(u32),     // mods_depressed bitmask
}

/// Pure, testable typing-event planner for the US-QWERTY + optional single non-ASCII keymap.
pub fn plan_us_ops(backspaces: usize, text: &str, extra_u: Option<char>, cursor_lefts: usize, out: &mut Vec<VkbdOp>) {
    out.clear();
    let mut shift_on = false;
    let set_shift = |want: bool, shift_on: &mut bool, out: &mut Vec<VkbdOp>| {
        if *shift_on != want {
            *shift_on = want;
            if want {
                out.push(VkbdOp::Key(EV_LSHIFT, 1));
                out.push(VkbdOp::Mods(XKB_MOD_SHIFT));
            } else {
                out.push(VkbdOp::Key(EV_LSHIFT, 0));
                out.push(VkbdOp::Mods(0));
            }
        }
    };
    for _ in 0..backspaces {
        out.push(VkbdOp::Key(EV_BACKSPACE, 1));
        out.push(VkbdOp::Key(EV_BACKSPACE, 0));
    }
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                set_shift(false, &mut shift_on, out);
                out.push(VkbdOp::Key(EV_ENTER, 1));
                out.push(VkbdOp::Key(EV_ENTER, 0));
            }
            '\t' => {
                set_shift(false, &mut shift_on, out);
                out.push(VkbdOp::Key(EV_TAB, 1));
                out.push(VkbdOp::Key(EV_TAB, 0));
            }
            c if Some(c) == extra_u => {
                set_shift(false, &mut shift_on, out);
                out.push(VkbdOp::Key(EV_102ND, 1));
                out.push(VkbdOp::Key(EV_102ND, 0));
            }
            c => {
                if let Some((ev, need_shift)) = ascii_to_evdev(c) {
                    set_shift(need_shift, &mut shift_on, out);
                    out.push(VkbdOp::Key(ev, 1));
                    out.push(VkbdOp::Key(ev, 0));
                }
            }
        }
    }
    set_shift(false, &mut shift_on, out);
    for _ in 0..cursor_lefts {
        out.push(VkbdOp::Key(EV_LEFT, 1));
        out.push(VkbdOp::Key(EV_LEFT, 0));
    }
}

pub fn plan_paste_ops(backspaces: usize, is_terminal: bool, out: &mut Vec<VkbdOp>) {
    out.clear();
    for _ in 0..backspaces {
        out.push(VkbdOp::Key(EV_BACKSPACE, 1));
        out.push(VkbdOp::Key(EV_BACKSPACE, 0));
    }
    if is_terminal {
        out.push(VkbdOp::Key(EV_LCTRL, 1));
        out.push(VkbdOp::Key(EV_LSHIFT, 1));
        out.push(VkbdOp::Mods(XKB_MOD_CTRL | XKB_MOD_SHIFT));
        out.push(VkbdOp::Key(EV_V, 1));
        out.push(VkbdOp::Key(EV_V, 0));
        out.push(VkbdOp::Key(EV_LSHIFT, 0));
        out.push(VkbdOp::Key(EV_LCTRL, 0));
        out.push(VkbdOp::Mods(0));
    } else {
        out.push(VkbdOp::Key(EV_LCTRL, 1));
        out.push(VkbdOp::Mods(XKB_MOD_CTRL));
        out.push(VkbdOp::Key(EV_V, 1));
        out.push(VkbdOp::Key(EV_V, 0));
        out.push(VkbdOp::Key(EV_LCTRL, 0));
        out.push(VkbdOp::Mods(0));
    }
}

/// Replays a compiled XKB keymap + `VkbdOp` stream through real `libxkbcommon` (zero-proxy verification helper).
/// Returns `(typed_utf8, ctrl_chords[(sym, mods)], backspaces, left_arrows, final_mods)`.
#[cfg(test)]
#[allow(clippy::type_complexity)]
pub fn replay_vkbd_through_xkb(
    keymap_nul: &[u8],
    ops: &[VkbdOp],
) -> Result<(String, Vec<(u32, u32)>, usize, usize, u32), String> {
    let ctx = unsafe { xkb_context_new(0) };
    if ctx.is_null() {
        return Err("xkb_context_new failed".into());
    }
    let len = keymap_nul.iter().position(|&b| b == 0).unwrap_or(keymap_nul.len());
    let km = unsafe { xkb_keymap_new_from_buffer(ctx, keymap_nul.as_ptr() as *const i8, len, 1, 0) };
    if km.is_null() {
        unsafe { xkb_context_unref(ctx) };
        return Err("xkb_keymap_new_from_buffer rejected generated keymap".into());
    }
    let st = unsafe { xkb_state_new(km) };
    if st.is_null() {
        unsafe {
            xkb_keymap_unref(km);
            xkb_context_unref(ctx);
        }
        return Err("xkb_state_new failed".into());
    }
    let mut out = String::new();
    let mut chords = Vec::new();
    let mut bksp = 0usize;
    let mut lefts = 0usize;
    let mut cur_mods = 0u32;
    for &op in ops {
        match op {
            VkbdOp::Mods(m) => {
                unsafe { xkb_state_update_mask(st, m, 0, 0, 0, 0, 0) };
                cur_mods = m;
            }
            VkbdOp::Key(ev, 1) => {
                let sym = unsafe { xkb_state_key_get_one_sym(st, ev + 8) };
                match sym {
                    XKB_KEY_BACKSPACE => bksp += 1,
                    XKB_KEY_LEFT => lefts += 1,
                    XKB_KEY_RETURN => out.push('\n'),
                    XKB_KEY_TAB => out.push('\t'),
                    0xffe1..=0xffe4 => {}
                    _ if (cur_mods & XKB_MOD_CTRL) != 0 => chords.push((sym, cur_mods)),
                    _ => {
                        let mut raw = [0i8; 16];
                        let n = unsafe { xkb_state_key_get_utf8(st, ev + 8, raw.as_mut_ptr(), raw.len()) };
                        if n > 0 {
                            let bytes = unsafe { std::slice::from_raw_parts(raw.as_ptr() as *const u8, n as usize) };
                            out.push_str(std::str::from_utf8(bytes).unwrap_or(""));
                        }
                    }
                }
            }
            VkbdOp::Key(_, _) => {}
        }
    }
    unsafe {
        xkb_state_unref(st);
        xkb_keymap_unref(km);
        xkb_context_unref(ctx);
    }
    Ok((out, chords, bksp, lefts, cur_mods))
}

impl WaylandEngine {
    // --- Safe Real-PC105 Virtual Keyboard + Instant Clipboard-Paste Injector ---

    fn upload_vkbd_keymap(&mut self, km_writer: impl FnOnce(&mut [u8]) -> usize) -> Result<(*mut u8, usize), String> {
        let map_cap = 8192usize;
        let mfd = unsafe { br_memfd_create(c"brev-xkb".as_ptr(), map_cap) };
        if mfd < 0 {
            return Err("memfd_create failed".into());
        }
        let ptr = unsafe { br_mmap_rw_fd(mfd, map_cap) };
        if ptr.is_null() {
            unsafe { br_close(mfd) };
            return Err("mmap failed".into());
        }
        let km_len = km_writer(unsafe { std::slice::from_raw_parts_mut(ptr, map_cap) });
        self.c.tx.req(self.c.vkbd_id, 0, &[Arg::U(1), Arg::Fd(mfd), Arg::U(km_len as u32)]);
        Ok((ptr, map_cap))
    }

    fn send_vkbd_ops(&mut self, us_ascii: bool, km_writer: impl FnOnce(&mut [u8]) -> usize, ops: &[VkbdOp]) -> Result<(), String> {
        let uploaded = if us_ascii && self.c.vkbd_km_us {
            None
        } else {
            let u = self.upload_vkbd_keymap(km_writer)?;
            self.c.vkbd_km_us = us_ascii;
            Some(u)
        };

        let vkbd = self.c.vkbd_id;
        self.c.tx.req(vkbd, 2, &[Arg::U(0), Arg::U(0), Arg::U(0), Arg::U(0)]);

        let mut ts = unsafe { br_monotonic_ms() };
        for &op in ops {
            match op {
                VkbdOp::Key(kc, st) => {
                    self.c.tx.req(vkbd, 1, &[Arg::U(ts), Arg::U(kc), Arg::U(st)]);
                    ts = ts.wrapping_add(1);
                }
                VkbdOp::Mods(mask) => {
                    self.c.tx.req(vkbd, 2, &[Arg::U(mask), Arg::U(0), Arg::U(0), Arg::U(0)]);
                }
            }
        }
        let res = self.roundtrip();
        if let Some((ptr, map_cap)) = uploaded {
            unsafe {
                br_bzero(ptr, map_cap);
                br_munmap(ptr, map_cap);
            }
        }
        res
    }

    fn wait_clipboard_send(&mut self, sends_before: u64, timeout_ms: u32) {
        let deadline = unsafe { br_monotonic_ms() }.wrapping_add(timeout_ms);
        loop {
            if self.c.clipboard_sends != sends_before || self.c.own_clipboard.is_none() {
                break;
            }
            let now = unsafe { br_monotonic_ms() };
            let rem = deadline.wrapping_sub(now);
            if rem == 0 || rem > timeout_ms {
                break;
            }
            let r = unsafe { br_poll_readable(self.c.fd, rem as i32) };
            if r <= 0 {
                break;
            }
            if self.pump_nonblocking().is_err() {
                break;
            }
        }
    }

    fn inject_paste(
        &mut self,
        backspaces: usize,
        text: &str,
        cursor_back_chars: usize,
    ) -> Result<(), String> {
        let prev_clip = self.read_clipboard();
        self.set_clipboard(text.as_bytes().to_vec());
        let _ = self.roundtrip();
        let sends_before = self.c.clipboard_sends;

        let mut ops = Vec::with_capacity(backspaces * 2 + 12);
        plan_paste_ops(backspaces, self.c.focused_is_terminal, &mut ops);
        self.send_vkbd_ops(true, |dst| write_us_keymap(dst, None), &ops)?;
        self.wait_clipboard_send(sends_before, 250);

        if cursor_back_chars > 0 {
            ops.clear();
            for _ in 0..cursor_back_chars {
                ops.push(VkbdOp::Key(EV_LEFT, 1));
                ops.push(VkbdOp::Key(EV_LEFT, 0));
            }
            self.send_vkbd_ops(true, |dst| write_us_keymap(dst, None), &ops)?;
        }

        if let Some(old) = prev_clip {
            self.set_clipboard(old);
        }
        Ok(())
    }

    fn inject_type(
        &mut self,
        mut backspaces: usize,
        text: &str,
        mut cursor_back_chars: usize,
    ) -> Result<(), String> {
        let mut extra_u: Option<char> = None;
        let mut multi_unicode = false;
        for ch in text.chars() {
            if !matches!(ch, '\n' | '\r' | '\t') && ascii_to_evdev(ch).is_none() {
                match extra_u {
                    None => extra_u = Some(ch),
                    Some(prev) if prev == ch => {}
                    Some(_) => {
                        multi_unicode = true;
                        break;
                    }
                }
            }
        }

        if !multi_unicode {
            let mut ops = Vec::with_capacity(backspaces * 2 + text.len() * 3 + cursor_back_chars * 2);
            plan_us_ops(backspaces, text, extra_u, cursor_back_chars, &mut ops);
            return self.send_vkbd_ops(extra_u.is_none(), |dst| write_us_keymap(dst, extra_u), &ops);
        }

        // Multi-Unicode fallback: chunk into <= 47 unique chars per burst on the same 47 safe PC105 evdev keycodes.
        let max_u = US_KEYS.len() - 1;
        let mut iter = text.chars().peekable();
        let mut chunk = ['\0'; 256];
        let mut uniq = ['\0'; 48];
        let mut ops = Vec::with_capacity(600);
        let mut res = Ok(());
        while iter.peek().is_some() {
            let (mut clen, mut ulen) = (0usize, 0usize);
            while clen < chunk.len()
                && let Some(&ch) = iter.peek()
            {
                let special = matches!(ch, '\n' | '\r' | '\t');
                if !special && !uniq[..ulen].contains(&ch) {
                    if ulen >= max_u {
                        break;
                    }
                    uniq[ulen] = ch;
                    ulen += 1;
                }
                chunk[clen] = ch;
                clen += 1;
                iter.next();
            }
            let lefts = if iter.peek().is_none() {
                std::mem::take(&mut cursor_back_chars)
            } else {
                0
            };
            ops.clear();
            for _ in 0..backspaces {
                ops.push(VkbdOp::Key(EV_BACKSPACE, 1));
                ops.push(VkbdOp::Key(EV_BACKSPACE, 0));
            }
            for &ch in &chunk[..clen] {
                match ch {
                    '\r' => {}
                    '\n' => {
                        ops.push(VkbdOp::Key(EV_ENTER, 1));
                        ops.push(VkbdOp::Key(EV_ENTER, 0));
                    }
                    '\t' => {
                        ops.push(VkbdOp::Key(EV_TAB, 1));
                        ops.push(VkbdOp::Key(EV_TAB, 0));
                    }
                    c => {
                        if let Some(pos) = uniq[..ulen].iter().position(|&x| x == c) {
                            let ev = US_KEYS[pos].0;
                            ops.push(VkbdOp::Key(ev, 1));
                            ops.push(VkbdOp::Key(ev, 0));
                        }
                    }
                }
            }
            for _ in 0..lefts {
                ops.push(VkbdOp::Key(EV_LEFT, 1));
                ops.push(VkbdOp::Key(EV_LEFT, 0));
            }
            if let Err(e) = self.send_vkbd_ops(false, |dst| write_unicode_keymap(dst, &uniq[..ulen]), &ops) {
                res = Err(e);
                break;
            }
            backspaces = 0;
        }
        unsafe {
            br_bzero(chunk.as_mut_ptr() as *mut u8, std::mem::size_of_val(&chunk));
            br_bzero(uniq.as_mut_ptr() as *mut u8, std::mem::size_of_val(&uniq));
        }
        res
    }

    pub fn inject_expansion(
        &mut self,
        backspaces: usize,
        text: &str,
        replay_delim: Option<char>,
        cursor_back_chars: usize,
        is_secret: bool,
    ) -> Result<(), String> {
        let _ = self.pump_nonblocking();
        if self.c.session_locked {
            return Ok(());
        }
        if self.c.vkbd_id == 0 {
            return Err("Compositor did not bind zwp_virtual_keyboard_v1".into());
        }
        let mut owned = String::new();
        let full: &str = if let Some(d) = replay_delim {
            owned.reserve(text.len() + d.len_utf8());
            owned.push_str(text);
            owned.push(d);
            &owned
        } else {
            text
        };
        let char_count = full.chars().count();
        let has_dc = self.c.dc_mgr_id != 0 && self.c.dc_dev_id != 0;
        let has_nontext_clip = self.c.own_clipboard.is_none() && self.c.sel_offer.0 != 0 && self.c.sel_offer.1 == 0;
        let res = if should_use_paste(char_count, is_secret, has_dc, has_nontext_clip) {
            self.inject_paste(backspaces, full, cursor_back_chars)
        } else {
            self.inject_type(backspaces, full, cursor_back_chars)
        };
        if !owned.is_empty() {
            unsafe {
                let v = owned.as_mut_vec();
                br_bzero(v.as_mut_ptr(), v.capacity());
            }
        }
        res
    }
}

impl Drop for WaylandEngine {
    fn drop(&mut self) {
        self.close_overlay();
        if self.c.vkbd_id != 0 {
            self.c.tx.req(self.c.vkbd_id, 3, &[]);
        }
        for &(tid, _, _, _) in &self.c.toplevels {
            self.c.tx.req(tid, 7, &[]);
        }
        let _ = self.c.flush();
        self.c.tx.clear_fds();
        for fd in self.c.rx_fds.drain(..) {
            unsafe { br_close(fd) };
        }
        unsafe { br_close(self.c.fd) };
    }
}
