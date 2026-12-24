use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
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
    fn xkb_keymap_get_as_string(km: *mut XkbKeymap, format: u32) -> *mut i8;
    fn xkb_keymap_min_keycode(km: *mut XkbKeymap) -> u32;
    fn xkb_keymap_max_keycode(km: *mut XkbKeymap) -> u32;
    fn xkb_keymap_num_levels_for_key(km: *mut XkbKeymap, key: u32, layout: u32) -> u32;
    fn xkb_keymap_key_get_syms_by_level(
        km: *mut XkbKeymap,
        key: u32,
        layout: u32,
        level: u32,
        syms_out: *mut *const u32,
    ) -> i32;
    fn xkb_keymap_key_get_mods_for_level(
        km: *mut XkbKeymap,
        key: u32,
        layout: u32,
        level: u32,
        masks_out: *mut u32,
        masks_size: usize,
    ) -> usize;
    fn xkb_keysym_to_utf32(keysym: u32) -> u32;
    fn free(ptr: *mut std::ffi::c_void);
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
pub const XKB_KEY_SHIFT_L: u32 = 0xffe1;
pub const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;
pub const XKB_KEY_ISO_LEVEL3_SHIFT: u32 = 0xfe03;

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
    level3: u32,
    chord: u32,
}

impl ModMasks {
    fn from_keymap(km: *mut XkbKeymap) -> Self {
        let bit = |name: &std::ffi::CStr| {
            let idx = unsafe { xkb_keymap_mod_get_index(km, name.as_ptr()) };
            if idx < 32 { 1u32 << idx } else { 0 }
        };
        let (ctrl, alt, shift, logo, level3) = (
            bit(c"Control"),
            bit(c"Mod1"),
            bit(c"Shift"),
            bit(c"Mod4"),
            bit(c"Mod5"),
        );
        Self { ctrl, alt, shift, logo, level3, chord: ctrl | alt | logo }
    }
}

/// Inverted lookup table derived directly from the live `libxkbcommon` keymap (zero hardcoded layouts).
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
    fn from_keymap(km: *mut XkbKeymap, mm: ModMasks) -> Self {
        let mut inv = Self {
            chars: HashMap::with_capacity(128),
            shift_mask: mm.shift,
            level3_mask: mm.level3,
            ..Self::default()
        };
        if km.is_null() {
            return inv;
        }
        let min_kc = unsafe { xkb_keymap_min_keycode(km) }.max(8);
        let max_kc = unsafe { xkb_keymap_max_keycode(km) };
        let allowed_mods = mm.shift | mm.level3;
        let mut masks = [0u32; 8];

        for kc in min_kc..=max_kc {
            let ev = kc - 8;
            let nlev = unsafe { xkb_keymap_num_levels_for_key(km, kc, 0) };
            for lev in 0..nlev {
                let mut syms: *const u32 = ptr::null();
                let nsyms = unsafe { xkb_keymap_key_get_syms_by_level(km, kc, 0, lev, &mut syms) };
                if nsyms != 1 || syms.is_null() {
                    continue;
                }
                let sym = unsafe { *syms };
                if lev == 0 {
                    match sym {
                        XKB_KEY_BACKSPACE if inv.bksp == 0 => inv.bksp = ev,
                        XKB_KEY_TAB if inv.tab == 0 => inv.tab = ev,
                        XKB_KEY_RETURN if inv.ret == 0 => inv.ret = ev,
                        XKB_KEY_SHIFT_L if inv.shift_key == 0 => inv.shift_key = ev,
                        XKB_KEY_ISO_LEVEL3_SHIFT if inv.level3_key == 0 => inv.level3_key = ev,
                        _ => {}
                    }
                }
                // Printable chars come strictly from safe physical PC105 evdev keys (`< 108`), excluding numpad keysyms.
                if ev >= 108 || (0xff80..=0xffbd).contains(&sym) {
                    continue;
                }
                let cp = unsafe { xkb_keysym_to_utf32(sym) };
                let Some(ch) = char::from_u32(cp) else { continue };
                if ch < ' ' || ch == '\x7f' {
                    continue;
                }
                let nm = unsafe { xkb_keymap_key_get_mods_for_level(km, kc, 0, lev, masks.as_mut_ptr(), masks.len()) };
                let Some(best_mask) = masks[..nm]
                    .iter()
                    .copied()
                    .filter(|&m| (m & !allowed_mods) == 0)
                    .min_by_key(|m| m.count_ones())
                else {
                    continue;
                };
                match inv.chars.get(&ch) {
                    Some(&(_, old_m)) if old_m.count_ones() <= best_mask.count_ones() => {}
                    _ => {
                        inv.chars.insert(ch, (ev, best_mask));
                    }
                }
            }
        }
        inv
    }
}

pub struct XkbCore {
    ctx: *mut XkbContext,
    km: *mut XkbKeymap,
    wl_st: *mut XkbState,
    mod_masks: ModMasks,
    raw_keymap: Vec<u8>,
    inv: KeyMapInv,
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

    fn serialize_keymap(km: *mut XkbKeymap) -> Vec<u8> {
        let p = unsafe { xkb_keymap_get_as_string(km, 1) };
        if p.is_null() {
            return Vec::new();
        }
        let bytes = unsafe { std::ffi::CStr::from_ptr(p).to_bytes_with_nul().to_vec() };
        unsafe { free(p as *mut std::ffi::c_void) };
        bytes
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
            self.raw_keymap = Self::serialize_keymap(km);
            self.inv = KeyMapInv::from_keymap(km, self.mod_masks);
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
        let trimmed = slice.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        if trimmed > 0 && self.raw_keymap.len() == trimmed + 1 && self.raw_keymap[..trimmed] == slice[..trimmed] {
            unsafe { br_munmap(p as *mut u8, size) };
            return;
        }
        let km = if trimmed > 0 {
            unsafe { xkb_keymap_new_from_buffer(self.ctx, p as *const i8, trimmed, 1, 0) }
        } else {
            ptr::null_mut()
        };
        let mut raw = Vec::new();
        if !km.is_null() {
            raw.reserve_exact(trimmed + 1);
            raw.extend_from_slice(&slice[..trimmed]);
            raw.push(0);
        }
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
                self.raw_keymap = raw;
                self.inv = KeyMapInv::from_keymap(km, self.mod_masks);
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

    pub fn shift_held(&self) -> bool {
        !self.wl_st.is_null()
            && (unsafe { xkb_state_serialize_mods(self.wl_st, XKB_STATE_MODS_EFFECTIVE) } & self.mod_masks.shift) != 0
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
    Pointer,
    Keyboard,
    LayerShell,
    LayerSurface,
    VirtualKeyboardMgr,
    VirtualKeyboard,
    InputMethodMgr,
    InputMethod,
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
    ptr_id: u32,
    kbd_id: u32,
    layer_shell_id: u32,
    vkbd_mgr_id: u32,
    vkbd_id: u32,
    vkbd_km_gen: u64,
    im_mgr_id: u32,
    im_id: u32,
    im_pend_active: bool,
    im_active: bool,
    im_unavail: bool,
    im_serial: u32,
    dc_mgr_id: u32,
    dc_dev_id: u32,
    lock_mgr_id: u32,
    lock_notif_id: u32,
    toplevel_mgr_id: u32,
    focus_grab_mgr_id: u32,

    // Server-created foreign toplevel handles (`oid >= 0xFF00_0000`): (oid, pending_activated, committed_activated)
    toplevels: Vec<(u32, bool, bool)>,
    focused_toplevel: u32,

    xkb: XkbCore,
    repeat_rate_hz: u32,
    repeat_delay_ms: u32,
    session_locked: bool,

    pending_offer: (u32, u8),
    sel_offer: (u32, u8),
    own_clipboard: Option<(u32, ZeroBytes)>,

    scale: u32,
    ptr_on_overlay: bool,
    ptr_down: bool,
    ptr_x: f32,
    ptr_y: f32,
    ptr_last_click_ms: u32,
    ptr_last_click_xy: (f32, f32),
    ptr_clicks: u8,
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
                "zwp_input_method_manager_v2" if self.im_mgr_id == 0 => {
                    self.im_mgr_id = self.bind_global(name, iface, 1, ObjKind::InputMethodMgr);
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
            if tid != 0 && !self.toplevels.iter().any(|&(id, _, _)| id == tid) {
                self.toplevels.push((tid, false, false));
            }
            return;
        }

        // Server-allocated `zwlr_foreign_toplevel_handle_v1` events (`state=4, done=5, closed=6`; `destroy` req=7)
        if let Some(tpos) = self.toplevels.iter().position(|&(id, _, _)| id == oid) {
            match op {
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
                    let new_focus = self.toplevels.iter().find(|&&(_, _, act)| act).map_or(0, |&(id, _, _)| id);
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

        if kind == ObjKind::InputMethod && oid == self.im_id {
            match op {
                0 => self.im_pend_active = true,
                1 => self.im_pend_active = false,
                5 => {
                    self.im_active = self.im_pend_active;
                    self.im_serial = self.im_serial.wrapping_add(1);
                }
                6 => {
                    self.im_active = false;
                    self.im_unavail = true;
                }
                _ => {}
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
            let caps = u32_at(0);
            if (caps & 1) != 0 && self.ptr_id == 0 {
                self.ptr_id = self.alloc_id(ObjKind::Pointer);
                self.tx.req(self.seat_id, 0, &[Arg::U(self.ptr_id)]);
            }
            if (caps & 2) != 0 && self.kbd_id == 0 {
                self.kbd_id = self.alloc_id(ObjKind::Keyboard);
                self.tx.req(self.seat_id, 1, &[Arg::U(self.kbd_id)]);
            }
            return;
        }

        if kind == ObjKind::Pointer && oid == self.ptr_id {
            match op {
                0 => {
                    let on_ov = self.overlay.as_ref().is_some_and(|o| o.surface_id == u32_at(4));
                    self.ptr_on_overlay = on_ov;
                    if on_ov {
                        self.ptr_x = u32_at(8) as i32 as f32 / 256.0;
                        self.ptr_y = u32_at(12) as i32 as f32 / 256.0;
                    }
                }
                1 => self.ptr_on_overlay = false,
                2 if self.ptr_on_overlay || self.ptr_down => {
                    self.ptr_x = u32_at(4) as i32 as f32 / 256.0;
                    self.ptr_y = u32_at(8) as i32 as f32 / 256.0;
                    if self.ptr_down {
                        self.events.push_back(WlEvent::PointerMove { x: self.ptr_x, y: self.ptr_y });
                    }
                }
                3 if u32_at(8) == 0x110 => {
                    let (t, state) = (u32_at(4), u32_at(12));
                    if state == 1 && self.ptr_on_overlay {
                        let near = (self.ptr_x - self.ptr_last_click_xy.0).abs() <= 6.0
                            && (self.ptr_y - self.ptr_last_click_xy.1).abs() <= 6.0;
                        self.ptr_clicks = if t.wrapping_sub(self.ptr_last_click_ms) <= 400 && near {
                            (self.ptr_clicks % 3) + 1
                        } else {
                            1
                        };
                        self.ptr_last_click_ms = t;
                        self.ptr_last_click_xy = (self.ptr_x, self.ptr_y);
                        self.ptr_down = true;
                        self.events.push_back(WlEvent::PointerDown {
                            x: self.ptr_x,
                            y: self.ptr_y,
                            shift: self.xkb.shift_held(),
                            clicks: self.ptr_clicks,
                        });
                    } else if state == 0 && self.ptr_down {
                        self.ptr_down = false;
                        self.events.push_back(WlEvent::PointerUp);
                    }
                }
                4 if self.ptr_on_overlay && u32_at(4) == 0 => {
                    let v = u32_at(8) as i32;
                    if v != 0 {
                        self.events.push_back(WlEvent::PointerScroll {
                            x: self.ptr_x,
                            y: self.ptr_y,
                            delta: if v > 0 { 1 } else { -1 },
                        });
                    }
                }
                _ => {}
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
                if let Some((src_id, ref data)) = self.own_clipboard
                    && oid == src_id
                    && let Some(ofd) = ev_fd.take()
                {
                    let wfd = ofd.take();
                    unsafe {
                        br_write_all(wfd, data.0.as_ptr(), data.0.len());
                        br_close(wfd);
                    }
                }
            } else if op == 1
                && self.own_clipboard.as_ref().is_some_and(|&(id, _)| id == oid)
            {
                self.own_clipboard = None;
                self.tx.req(oid, 1, &[]);
            }
        }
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
                ptr_id: 0,
                kbd_id: 0,
                layer_shell_id: 0,
                vkbd_mgr_id: 0,
                vkbd_id: 0,
                vkbd_km_gen: 0,
                im_mgr_id: 0,
                im_id: 0,
                im_pend_active: false,
                im_active: false,
                im_unavail: false,
                im_serial: 0,
                dc_mgr_id: 0,
                dc_dev_id: 0,
                lock_mgr_id: 0,
                lock_notif_id: 0,
                toplevel_mgr_id: 0,
                focus_grab_mgr_id: 0,
                toplevels: Vec::new(),
                focused_toplevel: 0,
                xkb,
                repeat_rate_hz: 30,
                repeat_delay_ms: 250,
                session_locked: false,
                pending_offer: (0, 0),
                sel_offer: (0, 0),
                own_clipboard: None,
                scale: 1,
                ptr_on_overlay: false,
                ptr_down: false,
                ptr_x: 0.0,
                ptr_y: 0.0,
                ptr_last_click_ms: 0,
                ptr_last_click_xy: (0.0, 0.0),
                ptr_clicks: 0,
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
        if eng.c.vkbd_id != 0 {
            let _ = eng.sync_vkbd_keymap();
        }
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
        self.c.ptr_on_overlay = false;
        self.c.ptr_down = false;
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
        let old = self.c.own_clipboard.take();
        let src = self.c.alloc_id(ObjKind::DataControlSource);
        self.c.tx.req(self.c.dc_mgr_id, 0, &[Arg::U(src)]);
        for mime in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
            self.c.tx.req(src, 0, &[Arg::S(mime)]);
        }
        self.c.tx.req(self.c.dc_dev_id, 0, &[Arg::U(src)]);
        if let Some((old_src, _)) = old {
            self.c.tx.req(old_src, 1, &[]);
        }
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

// --- Unified Wayland Text Injector (`zwp_input_method_v2::commit_string` + Live-`gb` `vkbd` Fallback) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VkbdOp {
    Key(u32, u32), // (evdev_code, state: 1=down, 0=up)
    Mods(u32),     // mods_depressed bitmask
}

fn transition_mods(inv: &KeyMapInv, cur: &mut u32, want: u32, out: &mut Vec<VkbdOp>) {
    if *cur == want {
        return;
    }
    for (mask, key) in [(inv.shift_mask, inv.shift_key), (inv.level3_mask, inv.level3_key)] {
        if mask != 0 && key != 0 {
            let had = (*cur & mask) != 0;
            let need = (want & mask) != 0;
            if had && !need {
                out.push(VkbdOp::Key(key, 0));
            } else if !had && need {
                out.push(VkbdOp::Key(key, 1));
            }
        }
    }
    *cur = want;
    out.push(VkbdOp::Mods(want));
}

/// Pure, layout-agnostic typing planner driven directly by the live `KeyMapInv` (native `gb`).
pub fn plan_type_ops(inv: &KeyMapInv, backspaces: usize, text: &str, out: &mut Vec<VkbdOp>) {
    out.clear();
    let mut mods = 0u32;
    for _ in 0..backspaces {
        out.push(VkbdOp::Key(inv.bksp, 1));
        out.push(VkbdOp::Key(inv.bksp, 0));
    }
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                transition_mods(inv, &mut mods, 0, out);
                out.push(VkbdOp::Key(inv.ret, 1));
                out.push(VkbdOp::Key(inv.ret, 0));
            }
            '\t' => {
                transition_mods(inv, &mut mods, 0, out);
                out.push(VkbdOp::Key(inv.tab, 1));
                out.push(VkbdOp::Key(inv.tab, 0));
            }
            c => {
                if let Some(&(ev, need_mods)) = inv.chars.get(&c) {
                    transition_mods(inv, &mut mods, need_mods, out);
                    out.push(VkbdOp::Key(ev, 1));
                    out.push(VkbdOp::Key(ev, 0));
                }
            }
        }
    }
    transition_mods(inv, &mut mods, 0, out);
}

/// Replays a compiled XKB keymap + `VkbdOp` stream through real `libxkbcommon` (zero-proxy verification helper).
#[cfg(test)]
pub fn replay_vkbd_through_xkb(keymap_nul: &[u8], ops: &[VkbdOp]) -> Result<(String, usize, u32), String> {
    let ctx = unsafe { xkb_context_new(0) };
    if ctx.is_null() {
        return Err("xkb_context_new failed".into());
    }
    let len = keymap_nul.iter().position(|&b| b == 0).unwrap_or(keymap_nul.len());
    let km = unsafe { xkb_keymap_new_from_buffer(ctx, keymap_nul.as_ptr() as *const i8, len, 1, 0) };
    if km.is_null() {
        unsafe { xkb_context_unref(ctx) };
        return Err("xkb_keymap_new_from_buffer rejected keymap".into());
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
    let mut bksp = 0usize;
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
                    XKB_KEY_RETURN => out.push('\n'),
                    XKB_KEY_TAB => out.push('\t'),
                    0xfe03 | 0xffe1..=0xffee => {}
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
    Ok((out, bksp, cur_mods))
}

impl WaylandEngine {
    fn sync_vkbd_keymap(&mut self) -> Result<(), String> {
        if self.c.vkbd_id == 0 || self.c.vkbd_km_gen == self.c.xkb.keymap_gen {
            return Ok(());
        }
        let raw = self.c.xkb.raw_keymap();
        let raw_len = raw.len();
        if raw_len == 0 {
            return Err("live XKB keymap unavailable".into());
        }
        let mfd = unsafe { br_memfd_create(c"brev-xkb".as_ptr(), raw_len) };
        if mfd < 0 {
            return Err("memfd_create failed".into());
        }
        let ptr = unsafe { br_mmap_rw_fd(mfd, raw_len) };
        if ptr.is_null() {
            unsafe { br_close(mfd) };
            return Err("mmap failed".into());
        }
        unsafe { ptr::copy_nonoverlapping(raw.as_ptr(), ptr, raw_len) };
        self.c.tx.req(self.c.vkbd_id, 0, &[Arg::U(1), Arg::Fd(mfd), Arg::U(raw_len as u32)]);
        self.c.vkbd_km_gen = self.c.xkb.keymap_gen;
        let res = self.roundtrip();
        unsafe { br_munmap(ptr, raw_len) };
        res
    }

    fn send_vkbd_ops(&mut self, ops: &[VkbdOp]) -> Result<(), String> {
        self.sync_vkbd_keymap()?;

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
        self.roundtrip()
    }

    /// Ephemerally binds `zwp_input_method_v2` for the ~0.3–4 ms of an expansion (zero idle hold, zero conflict with
    /// `hyprwhspr-rs`, zero clipboard touch), waits event-driven for `activate+done` (handling both inline triggers and
    /// post-overlay focus return cleanly), and commits arbitrary UTF-8 atomically via `commit_string`, falling back to
    /// live-`gb` `vkbd` only for non-IME surfaces.
    pub fn inject_expansion(&mut self, backspaces: usize, text: &str) -> Result<(), String> {
        const IM_WAIT_MS: u32 = 30;
        let _ = self.pump_nonblocking();
        if self.c.session_locked {
            return Ok(());
        }
        if self.c.vkbd_id == 0 {
            return Err("Compositor did not bind zwp_virtual_keyboard_v1".into());
        }
        if self.c.im_mgr_id != 0 && self.c.seat_id != 0 {
            let im_id = self.c.alloc_id(ObjKind::InputMethod);
            self.c.im_id = im_id;
            self.c.im_pend_active = false;
            self.c.im_active = false;
            self.c.im_unavail = false;
            self.c.im_serial = 0;
            self.c.tx.req(self.c.im_mgr_id, 0, &[Arg::U(self.c.seat_id), Arg::U(im_id)]);
            self.roundtrip()?;

            if !self.c.im_active && !self.c.im_unavail {
                let deadline = unsafe { br_monotonic_ms() }.wrapping_add(IM_WAIT_MS);
                while !self.c.im_active && !self.c.im_unavail {
                    let rem = deadline.wrapping_sub(unsafe { br_monotonic_ms() });
                    if rem == 0 || rem > IM_WAIT_MS {
                        break;
                    }
                    if unsafe { br_poll_readable(self.c.fd, rem as i32) } <= 0 {
                        break;
                    }
                    if self.pump_nonblocking().is_err() {
                        break;
                    }
                }
            }

            if self.c.im_active {
                if backspaces > 0 {
                    let mut ops = Vec::with_capacity(backspaces * 2);
                    plan_type_ops(self.c.xkb.inv(), backspaces, "", &mut ops);
                    let bksp_res = self.send_vkbd_ops(&ops);
                    let _ = self.pump_nonblocking();
                    if let Err(e) = bksp_res {
                        self.c.tx.req(im_id, 6, &[]);
                        self.c.im_id = 0;
                        let _ = self.c.flush();
                        return Err(e);
                    }
                }
                // `libwayland` single-message wire limit is 4096 bytes; chunk on UTF-8 boundaries at <= 3800 bytes.
                let mut rest = text;
                let mut commit_res = Ok(());
                while !rest.is_empty() && self.c.im_active {
                    let mut n = rest.len().min(3800);
                    while !rest.is_char_boundary(n) {
                        n -= 1;
                    }
                    let (chunk, tail) = rest.split_at(n);
                    self.c.tx.req(im_id, 0, &[Arg::S(chunk)]);
                    self.c.tx.req(im_id, 3, &[Arg::U(self.c.im_serial)]);
                    if let Err(e) = self.roundtrip() {
                        commit_res = Err(e);
                        break;
                    }
                    rest = tail;
                }
                self.c.tx.req(im_id, 6, &[]);
                self.c.im_id = 0;
                self.c.im_active = false;
                let _ = self.roundtrip();
                return commit_res;
            }

            self.c.tx.req(im_id, 6, &[]);
            self.c.im_id = 0;
            let _ = self.c.flush();
        }
        let mut ops = Vec::with_capacity(backspaces * 2 + text.len() * 3);
        plan_type_ops(self.c.xkb.inv(), backspaces, text, &mut ops);
        self.send_vkbd_ops(&ops)
    }
}

impl Drop for WaylandEngine {
    fn drop(&mut self) {
        self.close_overlay();
        if self.c.vkbd_id != 0 {
            self.c.tx.req(self.c.vkbd_id, 3, &[]);
        }
        for &(tid, _, _) in &self.c.toplevels {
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
