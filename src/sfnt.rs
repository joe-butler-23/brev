use std::collections::HashSet;
use std::ffi::{CString, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

unsafe extern "C" {
    fn br_ft_open_face(
        path: *const i8,
        upm_out: *mut i32,
        asc_out: *mut i32,
        gpos_out: *mut *mut u8,
        gpos_len_out: *mut usize,
    ) -> *mut c_void;
    fn br_ft_close_face(face: *mut c_void, gpos_buf: *mut u8);
    fn br_ft_glyph_id(face: *mut c_void, cp: u32) -> u32;
    fn br_ft_advance_f(face: *mut c_void, gid: u32, size_26_6: u32) -> f32;
    fn br_ft_legacy_kern_f(face: *mut c_void, left_gid: u32, right_gid: u32, size_26_6: u32) -> f32;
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

#[inline]
fn be_u16(d: &[u8], o: usize) -> u16 {
    d.get(o..o + 2).map_or(0, |s| u16::from_be_bytes([s[0], s[1]]))
}
#[inline]
fn be_i16(d: &[u8], o: usize) -> i16 {
    be_u16(d, o) as i16
}
#[inline]
fn be_u32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub struct FontFace {
    ft: *mut c_void,
    gpos_ptr: *mut u8,
    gpos_len: usize,
    gpos_kern_lookups: Vec<u16>,
    pub upm: f32,
    pub ascent: f32,
}

#[derive(Clone, Copy, Default)]
pub struct GlyphSlot {
    key: u64,
    pub gid: u16,
    pub adv: f32,
    pub xmin: i32,
    pub ymin: i32,
    pub w: u16,
    pub h: u16,
    pub alpha_off: u32,
}

pub struct FontStack {
    pub sans: FontFace,
    pub mono: FontFace,
    pub fallback: Option<FontFace>,
    slots: Vec<GlyphSlot>,
    alpha_arena: Vec<u8>,
}

impl FontFace {
    pub fn open(path: &Path) -> Option<Self> {
        let cs = CString::new(path.to_str()?).ok()?;
        let mut upm = 1000i32;
        let mut asc = 800i32;
        let mut gpos_ptr: *mut u8 = ptr::null_mut();
        let mut gpos_len = 0usize;
        let ft = unsafe { br_ft_open_face(cs.as_ptr(), &mut upm, &mut asc, &mut gpos_ptr, &mut gpos_len) };
        if ft.is_null() {
            return None;
        }
        let gpos_kern_lookups = if !gpos_ptr.is_null() && gpos_len > 10 {
            let gpos = unsafe { std::slice::from_raw_parts(gpos_ptr, gpos_len) };
            Self::extract_kern_lookups(gpos)
        } else {
            Vec::new()
        };
        Some(Self {
            ft,
            gpos_ptr,
            gpos_len,
            gpos_kern_lookups,
            upm: upm.max(1) as f32,
            ascent: asc as f32,
        })
    }

    pub fn extract_kern_lookups(gpos: &[u8]) -> Vec<u16> {
        let mut out = Vec::new();
        let fl_off = be_u16(gpos, 6) as usize;
        if fl_off != 0 && fl_off < gpos.len() {
            let fcnt = be_u16(gpos, fl_off).min(512) as usize;
            for i in 0..fcnt {
                let frec_pos = fl_off.saturating_add(2 + i * 6);
                if gpos.get(frec_pos..frec_pos.saturating_add(4)) == Some(b"kern") {
                    let frec = fl_off.saturating_add(be_u16(gpos, frec_pos + 4) as usize);
                    let lcnt = be_u16(gpos, frec.saturating_add(2)).min(512) as usize;
                    for j in 0..lcnt {
                        let li = be_u16(gpos, frec.saturating_add(4 + j * 2));
                        if !out.contains(&li) {
                            out.push(li);
                        }
                    }
                }
            }
        }
        out
    }

    #[inline]
    pub fn glyph_id(&self, ch: char) -> u16 {
        (unsafe { br_ft_glyph_id(self.ft, ch as u32) }) as u16
    }

    #[inline]
    pub fn h_advance_px(&self, gid: u16, px_size: f32) -> f32 {
        let s26 = (px_size * 64.0).round().max(64.0) as u32;
        unsafe { br_ft_advance_f(self.ft, gid as u32, s26) }
    }

    fn bsearch_range(d: &[u8], base: usize, cnt: usize, stride: usize, key: u16, is_range: bool) -> Option<(usize, usize)> {
        if stride == 0 || base >= d.len() {
            return None;
        }
        let max_cnt = (d.len() - base) / stride;
        let (mut lo, mut hi) = (0usize, cnt.min(max_cnt));
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let rec = base.saturating_add(mid.saturating_mul(stride));
            let s = be_u16(d, rec);
            let e = if is_range { be_u16(d, rec.saturating_add(2)) } else { s };
            if e < s {
                return None;
            }
            if key < s {
                hi = mid;
            } else if key > e {
                lo = mid + 1;
            } else {
                return Some((mid, rec));
            }
        }
        None
    }

    fn coverage_index(d: &[u8], cov_off: usize, gid: u16) -> Option<u16> {
        if cov_off >= d.len() {
            return None;
        }
        let cnt = be_u16(d, cov_off.saturating_add(2)) as usize;
        match be_u16(d, cov_off) {
            1 => Self::bsearch_range(d, cov_off.saturating_add(4), cnt, 2, gid, false).map(|(m, _)| m as u16),
            2 => Self::bsearch_range(d, cov_off.saturating_add(4), cnt, 6, gid, true)
                .map(|(_, rec)| be_u16(d, rec.saturating_add(4)).wrapping_add(gid.wrapping_sub(be_u16(d, rec)))),
            _ => None,
        }
    }

    fn class_def(d: &[u8], cd_off: usize, gid: u16) -> u16 {
        if cd_off >= d.len() {
            return 0;
        }
        match be_u16(d, cd_off) {
            1 => {
                let (start, cnt) = (be_u16(d, cd_off.saturating_add(2)), be_u16(d, cd_off.saturating_add(4)));
                if gid >= start && gid < start.saturating_add(cnt) {
                    be_u16(d, cd_off.saturating_add(6 + (gid - start) as usize * 2))
                } else {
                    0
                }
            }
            2 => Self::bsearch_range(d, cd_off.saturating_add(4), be_u16(d, cd_off.saturating_add(2)) as usize, 6, gid, true)
                .map_or(0, |(_, rec)| be_u16(d, rec.saturating_add(4))),
            _ => 0,
        }
    }

    fn value_x_advance(d: &[u8], pos: usize, vf: u16) -> i16 {
        if (vf & 0x0004) == 0 {
            return 0;
        }
        let off = pos
            .saturating_add(if (vf & 1) != 0 { 2 } else { 0 })
            .saturating_add(if (vf & 2) != 0 { 2 } else { 0 });
        be_i16(d, off)
    }

    pub fn eval_gpos_kern(d: &[u8], lookups: &[u16], left: u16, right: u16) -> i32 {
        let ll = be_u16(d, 8) as usize;
        if ll == 0 || ll >= d.len() {
            return 0;
        }
        let ll_cnt = be_u16(d, ll) as usize;
        let mut total = 0i32;
        for &li in lookups {
            if (li as usize) >= ll_cnt {
                continue;
            }
            let lrec = ll.saturating_add(be_u16(d, ll.saturating_add(2 + li as usize * 2)) as usize);
            if lrec >= d.len() {
                continue;
            }
            let ltype = be_u16(d, lrec);
            let scnt = be_u16(d, lrec.saturating_add(4)).min(256) as usize;
            for si in 0..scnt {
                let mut st = lrec.saturating_add(be_u16(d, lrec.saturating_add(6 + si * 2)) as usize);
                if st >= d.len() {
                    continue;
                }
                let mut eff = ltype;
                if eff == 9 {
                    eff = be_u16(d, st.saturating_add(2));
                    st = st.saturating_add(be_u32(d, st.saturating_add(4)) as usize);
                    if st >= d.len() {
                        continue;
                    }
                }
                if eff != 2 {
                    continue;
                }
                let fmt = be_u16(d, st);
                let cov = st.saturating_add(be_u16(d, st.saturating_add(2)) as usize);
                let Some(cov_idx) = Self::coverage_index(d, cov, left) else { continue };
                let vf1 = be_u16(d, st.saturating_add(4));
                let vf2 = be_u16(d, st.saturating_add(6));
                let v1_len = (vf1.count_ones() as usize) * 2;
                let v2_len = (vf2.count_ones() as usize) * 2;
                if fmt == 1 {
                    let pset_cnt = be_u16(d, st.saturating_add(8)) as usize;
                    if (cov_idx as usize) >= pset_cnt {
                        continue;
                    }
                    let pset = st.saturating_add(be_u16(d, st.saturating_add(10 + cov_idx as usize * 2)) as usize);
                    let stride = 2 + v1_len + v2_len;
                    if let Some((_, rec)) = Self::bsearch_range(d, pset.saturating_add(2), be_u16(d, pset) as usize, stride, right, false) {
                        total = total.saturating_add(Self::value_x_advance(d, rec.saturating_add(2), vf1) as i32);
                        break;
                    }
                } else if fmt == 2 {
                    let cd1 = st.saturating_add(be_u16(d, st.saturating_add(8)) as usize);
                    let cd2 = st.saturating_add(be_u16(d, st.saturating_add(10)) as usize);
                    let c1_cnt = be_u16(d, st.saturating_add(12)) as usize;
                    let c2_cnt = be_u16(d, st.saturating_add(14)) as usize;
                    let (c1, c2) = (Self::class_def(d, cd1, left) as usize, Self::class_def(d, cd2, right) as usize);
                    if c1 < c1_cnt && c2 < c2_cnt {
                        let cell = st
                            .saturating_add(16)
                            .saturating_add(c1.saturating_mul(c2_cnt).saturating_add(c2).saturating_mul(v1_len + v2_len));
                        if cell < d.len() {
                            total = total.saturating_add(Self::value_x_advance(d, cell, vf1) as i32);
                            break;
                        }
                    }
                }
            }
        }
        total
    }

    /// Exact OpenType GPOS PairPos (Format 1 & Format 2 class kerning) + FreeType legacy `kern`.
    pub fn pair_kern_px(&self, left: u16, right: u16, px_size: f32) -> f32 {
        let scale = px_size / self.upm;
        if !self.gpos_ptr.is_null() && !self.gpos_kern_lookups.is_empty() {
            let d = unsafe { std::slice::from_raw_parts(self.gpos_ptr, self.gpos_len) };
            let total = Self::eval_gpos_kern(d, &self.gpos_kern_lookups, left, right);
            if total != 0 {
                return total as f32 * scale;
            }
        }
        let s26 = (px_size * 64.0).round().max(64.0) as u32;
        unsafe { br_ft_legacy_kern_f(self.ft, left as u32, right as u32, s26) }
    }
}

impl Drop for FontFace {
    fn drop(&mut self) {
        unsafe { br_ft_close_face(self.ft, self.gpos_ptr) };
    }
}

impl FontStack {
    pub fn load_system() -> Result<Self, String> {
        let mut stack: Vec<PathBuf> = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            stack.push(PathBuf::from(xdg).join("fonts"));
        } else if let Some(home) = std::env::var_os("HOME") {
            stack.push(PathBuf::from(&home).join(".local/share/fonts"));
            stack.push(PathBuf::from(home).join(".nix-profile/share/fonts"));
        }
        stack.push(PathBuf::from("/run/current-system/sw/share/X11/fonts"));
        stack.push(PathBuf::from("/usr/share/fonts"));

        for conf_dir in ["/etc/fonts/conf.d", "/etc/fonts"] {
            if let Ok(rd) = fs::read_dir(conf_dir) {
                for e in rd.flatten() {
                    if let Ok(s) = fs::read_to_string(e.path()) {
                        for chunk in s.split("<dir").skip(1) {
                            if let Some((_, after_gt)) = chunk.split_once('>')
                                && let Some((d, _)) = after_gt.split_once("</dir>")
                            {
                                let dt = d.trim();
                                if dt.starts_with('/') {
                                    stack.push(PathBuf::from(dt));
                                }
                            }
                        }
                    }
                }
            }
        }

        // Cycle-safe (`(st_dev, st_ino)` visited set) single filesystem walk across font directories.
        let mut visited: HashSet<(u64, u64)> = HashSet::new();
        let mut files: Vec<PathBuf> = Vec::new();
        while let Some(d) = stack.pop() {
            #[cfg(unix)]
            if let Ok(meta) = fs::metadata(&d) {
                use std::os::unix::fs::MetadataExt;
                if !meta.is_dir() || !visited.insert((meta.dev(), meta.ino())) {
                    continue;
                }
            }
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                if let Ok(meta) = fs::metadata(&p) {
                    if meta.is_dir() {
                        if stack.len() < 2048 {
                            stack.push(p);
                        }
                    } else if p
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|ext| matches!(ext, "otf" | "ttf" | "ttc" | "OTF" | "TTF" | "TTC"))
                    {
                        files.push(p);
                    }
                }
            }
        }
        files.sort();

        let open_first = |names: &[&str]| -> Option<FontFace> {
            names.iter().find_map(|&want| {
                files
                    .iter()
                    .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(want))
                    .and_then(|p| FontFace::open(p))
            })
        };
        let open_any_substr = |kw: &str| -> Option<FontFace> {
            let kw_lc = kw.to_ascii_lowercase();
            files
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.to_ascii_lowercase().contains(&kw_lc))
                })
                .and_then(|p| FontFace::open(p))
        };

        let sans = open_first(&[
            "IBMPlexSans-Regular.otf",
            "IBMPlexSans-Regular.ttf",
            "Inter-Regular.otf",
            "Inter-Regular.ttf",
            "InterVariable.ttf",
            "NotoSans-Regular.ttf",
            "DejaVuSans.ttf",
            "LiberationSans-Regular.ttf",
        ])
        .or_else(|| open_any_substr("sans"))
        .or_else(|| files.iter().find_map(|p| FontFace::open(p)))
        .ok_or_else(|| "FreeType unavailable or no system fonts found".to_owned())?;

        let mono = open_first(&[
            "IBMPlexMono-Regular.otf",
            "IBMPlexMono-Regular.ttf",
            "JetBrainsMonoNerdFont-Regular.ttf",
            "FiraCode-Regular.ttf",
            "DejaVuSansMono.ttf",
            "LiberationMono-Regular.ttf",
        ])
        .or_else(|| open_any_substr("mono"))
        .or_else(|| files.iter().find_map(|p| FontFace::open(p)))
        .ok_or_else(|| "no usable monospace/fallback font found".to_owned())?;

        let fallback = open_first(&["DejaVuSans.ttf", "NotoSans-Regular.ttf", "FreeSans.ttf"]);

        Ok(Self {
            sans,
            mono,
            fallback,
            slots: vec![GlyphSlot::default(); 1024],
            alpha_arena: Vec::with_capacity(64 * 1024),
        })
    }

    #[inline]
    pub fn primary(&self, kind: u8) -> &FontFace {
        if kind == 0 { &self.sans } else { &self.mono }
    }

    pub fn resolve(&self, kind: u8, ch: char) -> (u8, &FontFace, u16) {
        let f = self.primary(kind);
        let gid = f.glyph_id(ch);
        if gid != 0 {
            return (kind, f, gid);
        }
        if let Some(fb) = &self.fallback {
            let fgid = fb.glyph_id(ch);
            if fgid != 0 {
                return (2, fb, fgid);
            }
        }
        (kind, f, 0)
    }

    pub fn get_cached(&mut self, kind: u8, ch: char, px_size: f32, sub_bin: u8) -> (GlyphSlot, &[u8]) {
        let sb = sub_bin & 3;
        let s26 = (px_size * 64.0).round().max(64.0) as u32;
        let key = ((kind as u64) << 58) | ((sb as u64) << 56) | ((s26 as u64) << 32) | (ch as u32 as u64);
        let idx = ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 54) as usize;

        if self.slots[idx].key == key && key != 0 {
            let sl = self.slots[idx];
            let len = sl.w as usize * sl.h as usize;
            return (sl, &self.alpha_arena[sl.alpha_off as usize..sl.alpha_off as usize + len]);
        }

        let (_, f, gid) = self.resolve(kind, ch);
        let (mut xmin, mut ymin, mut w, mut h, mut pitch, mut adv) = (0i32, 0i32, 0u32, 0u32, 0i32, 0.0f32);
        let buf_ptr = unsafe {
            br_ft_render_direct(
                f.ft,
                gid as u32,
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
                let row_slice = unsafe { std::slice::from_raw_parts(src_row, wu) };
                self.alpha_arena.extend_from_slice(row_slice);
            }
        } else {
            w = 0;
            h = 0;
        }

        let sl = GlyphSlot {
            key,
            gid,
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
