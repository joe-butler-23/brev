use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use freetype_sys::{
    FT_Done_Face, FT_Done_FreeType, FT_Face, FT_Get_Char_Index, FT_Init_FreeType, FT_LOAD_NO_SCALE, FT_LOAD_RENDER,
    FT_LOAD_TARGET_LIGHT, FT_Library, FT_Load_Glyph, FT_Long, FT_New_Face, FT_PIXEL_MODE_GRAY, FT_Pos,
    FT_Request_Size, FT_SIZE_REQUEST_TYPE_NOMINAL, FT_Set_Transform, FT_Size_RequestRec, FT_UInt, FT_ULong, FT_Vector,
};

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

/// Single-face `IBMPlexSans-Regular.otf` FreeType renderer (directly linked via `freetype-sys`, 0 C shim).
pub struct FontStack {
    lib: FT_Library,
    face: FT_Face,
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
        let mut lib: FT_Library = ptr::null_mut();
        if unsafe { FT_Init_FreeType(&mut lib) } != 0 || lib.is_null() {
            return None;
        }
        let mut face: FT_Face = ptr::null_mut();
        if unsafe { FT_New_Face(lib, cs.as_ptr(), 0, &mut face) } != 0 || face.is_null() {
            unsafe { FT_Done_FreeType(lib) };
            return None;
        }
        let upm = unsafe { (*face).units_per_EM }.max(1) as f32;
        let asc = unsafe { (*face).ascender } as f32;

        let mut ascii_gid = [0u16; 128];
        let mut ascii_adv = [0u16; 128];
        for cp in 0..128usize {
            let gid = unsafe { FT_Get_Char_Index(face, cp as FT_ULong) };
            ascii_gid[cp] = gid.min(u16::MAX as u32) as u16;
            let adv = Self::unscaled_advance(face, gid);
            ascii_adv[cp] = adv.min(u16::MAX as u32) as u16;
        }
        Some(Self {
            lib,
            face,
            ascii_gid,
            ascii_adv,
            inv_upm: 1.0 / upm,
            ascent: asc,
            slots: vec![GlyphSlot::default(); 4096],
            alpha_arena: Vec::with_capacity(64 * 1024),
        })
    }

    #[inline]
    fn unscaled_advance(face: FT_Face, gid: FT_UInt) -> u32 {
        if unsafe { FT_Load_Glyph(face, gid, FT_LOAD_NO_SCALE) } != 0 {
            return 0;
        }
        let adv = unsafe { (*(*face).glyph).metrics.horiAdvance };
        adv.max(0) as u32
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
            unsafe { FT_Get_Char_Index(self.face, cp as FT_ULong) }
        }
    }

    #[inline(always)]
    pub fn char_step_px(&self, px_size: f32, ch: char) -> f32 {
        let cp = ch as u32;
        if cp < 128 && self.ascii_gid[cp as usize] != 0 {
            return self.ascii_adv[cp as usize] as f32 * (px_size * self.inv_upm);
        }
        let gid = self.glyph_id(ch);
        Self::unscaled_advance(self.face, gid) as f32 * (px_size * self.inv_upm)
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
        let mut req = FT_Size_RequestRec {
            size_request_type: FT_SIZE_REQUEST_TYPE_NOMINAL,
            width: 0,
            height: s26 as FT_Long,
            horiResolution: 0,
            vertResolution: 0,
        };
        let mut delta = FT_Vector { x: (sb as FT_Pos) * 16, y: 0 };

        let (mut xmin, mut ymin, mut w, mut h, mut adv) = (0i32, 0i32, 0u16, 0u16, 0.0f32);
        if self.alpha_arena.len() > (512 << 10) {
            self.alpha_arena.clear();
            self.slots.fill(GlyphSlot::default());
        }
        let alpha_off = self.alpha_arena.len() as u32;

        unsafe {
            FT_Request_Size(self.face, &mut req);
            FT_Set_Transform(self.face, ptr::null_mut(), &mut delta);
            if FT_Load_Glyph(self.face, gid, FT_LOAD_RENDER | FT_LOAD_TARGET_LIGHT) == 0 {
                let slot = &*(*self.face).glyph;
                adv = slot.linearHoriAdvance as f32 / 65536.0;
                xmin = slot.bitmap_left;
                ymin = -slot.bitmap_top;
                let bmp = &slot.bitmap;
                if bmp.width > 0
                    && bmp.rows > 0
                    && !bmp.buffer.is_null()
                    && bmp.pixel_mode as u32 == FT_PIXEL_MODE_GRAY
                {
                    let (wu, hu) = (bmp.width as usize, bmp.rows as usize);
                    let abs_p = bmp.pitch.unsigned_abs() as usize;
                    for r in 0..hu {
                        let row_ptr = if bmp.pitch >= 0 {
                            bmp.buffer.add(r * abs_p)
                        } else {
                            bmp.buffer.add((hu - 1 - r) * abs_p)
                        };
                        self.alpha_arena.extend_from_slice(std::slice::from_raw_parts(row_ptr, wu));
                    }
                    w = wu as u16;
                    h = hu as u16;
                }
            }
        }

        let sl = GlyphSlot { key, adv, xmin, ymin, w, h, alpha_off };
        self.slots[idx] = sl;
        let len = sl.w as usize * sl.h as usize;
        (sl, &self.alpha_arena[sl.alpha_off as usize..sl.alpha_off as usize + len])
    }
}

impl Drop for FontStack {
    fn drop(&mut self) {
        unsafe {
            if !self.face.is_null() {
                FT_Done_Face(self.face);
            }
            if !self.lib.is_null() {
                FT_Done_FreeType(self.lib);
            }
        }
    }
}
