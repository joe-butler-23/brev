use std::ffi::{CString, c_void};
use std::fs;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    fn br_ft_open_face(path: *const i8, upm_out: *mut i32, asc_out: *mut i32) -> *mut c_void;
    fn br_ft_close_face(face: *mut c_void);
    fn br_ft_glyph_id(face: *mut c_void, cp: u32) -> u32;
    fn br_ft_glyph_advance_u(face: *mut c_void, gid: u32) -> u32;
    fn br_ft_render_direct(
        face: *mut c_void,
        gid: u32,
        size_26_6: u32,
        sub_bin: u8,
        xmin_out: *mut i32,
        ymin_out: *mut i32,
        w_out: *mut u32,
        h_out: *mut u32,
        pitch_out: *mut i32,
        adv_out: *mut f32,
    ) -> *const u8;
}

#[derive(Clone, Copy, Default)]
pub struct GlyphSlot {
    key: u64,
    pub adv: f32,
    pub xmin: i32,
    pub ymin: i32,
    pub w: u16,
    pub h: u16,
    pub alpha_off: u32,
}

/// Single-face `IBMPlexSans-Regular.otf` FreeType renderer (covers 100% of ASCII + UK/UI glyphs, 0 Fontconfig).
pub struct FontStack {
    ft: *mut c_void,
    ascii_gid: [u16; 128],
    ascii_adv: [u16; 128],
    pub inv_upm: f32,
    pub ascent: f32,
    slots: Vec<GlyphSlot>,
    alpha_arena: Vec<u8>,
}

impl FontStack {
    fn open(path: &Path) -> Option<Self> {
        let cs = CString::new(path.to_str()?).ok()?;
        let (mut upm, mut asc) = (1000i32, 800i32);
        let ft = unsafe { br_ft_open_face(cs.as_ptr(), &mut upm, &mut asc) };
        if ft.is_null() {
            return None;
        }
        let mut ascii_gid = [0u16; 128];
        let mut ascii_adv = [0u16; 128];
        for cp in 0..128usize {
            let gid = unsafe { br_ft_glyph_id(ft, cp as u32) };
            ascii_gid[cp] = gid as u16;
            ascii_adv[cp] = (unsafe { br_ft_glyph_advance_u(ft, gid) }).min(u16::MAX as u32) as u16;
        }
        Some(Self {
            ft,
            ascii_gid,
            ascii_adv,
            inv_upm: 1.0 / upm.max(1) as f32,
            ascent: asc as f32,
            slots: vec![GlyphSlot::default(); 4096],
            alpha_arena: Vec::with_capacity(64 * 1024),
        })
    }

    pub fn load_system() -> Result<Self, String> {
        if let Some(p) = std::env::var_os("BREV_FONT").filter(|v| !v.is_empty())
            && let Some(fs) = Self::open(&PathBuf::from(p))
        {
            return Ok(fs);
        }
        // Dev/test fallback when running outside brev.service (which always sets BREV_FONT).
        if let Ok(rd) = fs::read_dir("/nix/store") {
            for ent in rd.flatten() {
                if ent.file_name().to_str().is_some_and(|n| n.contains("-ibm-plex-sans-")) {
                    let cand = ent.path().join("share/fonts/opentype/IBMPlexSans-Regular.otf");
                    if let Some(fs) = Self::open(&cand) {
                        return Ok(fs);
                    }
                }
            }
        }
        Err("BREV_FONT unset and IBMPlexSans-Regular.otf not found in /nix/store".into())
    }

    #[inline]
    fn glyph_id(&self, ch: char) -> u32 {
        let cp = ch as u32;
        if cp < 128 {
            self.ascii_gid[cp as usize] as u32
        } else {
            unsafe { br_ft_glyph_id(self.ft, cp) }
        }
    }

    #[inline(always)]
    pub fn char_step_px(&self, px_size: f32, ch: char) -> f32 {
        let cp = ch as u32;
        if cp < 128 && self.ascii_gid[cp as usize] != 0 {
            return self.ascii_adv[cp as usize] as f32 * (px_size * self.inv_upm);
        }
        let gid = self.glyph_id(ch);
        (unsafe { br_ft_glyph_advance_u(self.ft, gid) }) as f32 * (px_size * self.inv_upm)
    }

    pub fn measure_px(&self, px_size: f32, s: &str) -> f32 {
        s.chars().map(|ch| self.char_step_px(px_size, ch)).sum()
    }

    pub fn fit_tail_start(&self, px_size: f32, s: &str, max_w: f32) -> usize {
        let mut start = s.len();
        let mut w = 0.0f32;
        for (i, ch) in s.char_indices().rev() {
            let dw = self.char_step_px(px_size, ch);
            if w + dw > max_w {
                break;
            }
            w += dw;
            start = i;
        }
        start
    }

    pub fn get_cached(&mut self, ch: char, px_size: f32, sub_bin: u8) -> (GlyphSlot, &[u8]) {
        let sb = sub_bin & 3;
        let s26 = (px_size * 64.0).round().max(64.0) as u32;
        let key = ((sb as u64) << 56) | ((s26 as u64) << 32) | (ch as u32 as u64);
        let idx = ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 52) as usize;

        if self.slots[idx].key == key && key != 0 {
            let sl = self.slots[idx];
            let len = sl.w as usize * sl.h as usize;
            return (sl, &self.alpha_arena[sl.alpha_off as usize..sl.alpha_off as usize + len]);
        }

        let gid = self.glyph_id(ch);
        let (mut xmin, mut ymin, mut w, mut h, mut pitch, mut adv) = (0i32, 0i32, 0u32, 0u32, 0i32, 0.0f32);
        let buf_ptr = unsafe {
            br_ft_render_direct(
                self.ft,
                gid,
                s26,
                sb,
                &mut xmin,
                &mut ymin,
                &mut w,
                &mut h,
                &mut pitch,
                &mut adv,
            )
        };

        if self.alpha_arena.len() > (512 << 10) {
            self.alpha_arena.clear();
            self.slots.fill(GlyphSlot::default());
        }

        let alpha_off = self.alpha_arena.len() as u32;
        let (wu, hu) = (w as usize, h as usize);
        if !buf_ptr.is_null() && wu > 0 && hu > 0 {
            let abs_p = pitch.unsigned_abs() as usize;
            for r in 0..hu {
                let src_row = if pitch >= 0 {
                    unsafe { buf_ptr.add(r * abs_p) }
                } else {
                    unsafe { buf_ptr.add((hu - 1 - r) * abs_p) }
                };
                self.alpha_arena
                    .extend_from_slice(unsafe { std::slice::from_raw_parts(src_row, wu) });
            }
        } else {
            w = 0;
            h = 0;
        }

        let sl = GlyphSlot {
            key,
            adv,
            xmin,
            ymin,
            w: w as u16,
            h: h as u16,
            alpha_off,
        };
        self.slots[idx] = sl;
        let len = sl.w as usize * sl.h as usize;
        (sl, &self.alpha_arena[sl.alpha_off as usize..sl.alpha_off as usize + len])
    }
}

impl Drop for FontStack {
    fn drop(&mut self) {
        unsafe { br_ft_close_face(self.ft) };
    }
}
