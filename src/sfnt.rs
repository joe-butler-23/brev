use std::cell::OnceCell;
use std::collections::HashSet;
use std::ffi::{CString, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

unsafe extern "C" {
    fn br_ft_open_face(path: *const i8, upm_out: *mut i32, asc_out: *mut i32, has_kern_out: *mut i32) -> *mut c_void;
    fn br_ft_sfnt_table(face: *mut c_void, tag: u32, out: *mut u8, cap: usize) -> usize;
    fn br_ft_close_face(face: *mut c_void);
    fn br_ft_glyph_id(face: *mut c_void, cp: u32) -> u32;
    fn br_ft_legacy_kern_u(face: *mut c_void, left_gid: u32, right_gid: u32) -> i32;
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
    adv_units: Vec<u16>,
    ascii_gid: [u16; 128],
    ascii_adv: [u16; 128],
    ascii_kern: Option<Box<[i16; 96 * 96]>>,
    pub inv_upm: f32,
    pub ascent: f32,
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

pub struct FontStack {
    pub sans: FontFace,
    fallback: OnceCell<Option<FontFace>>,
    slots: Vec<GlyphSlot>,
    alpha_arena: Vec<u8>,
}

impl FontFace {
    fn load_table(ft: *mut c_void, tag: [u8; 4]) -> Vec<u8> {
        let t = u32::from_be_bytes(tag);
        let len = unsafe { br_ft_sfnt_table(ft, t, ptr::null_mut(), 0) };
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; len];
        let got = unsafe { br_ft_sfnt_table(ft, t, buf.as_mut_ptr(), len) };
        buf.truncate(got);
        buf
    }

    pub fn open(path: &Path, bake_kern: bool) -> Option<Self> {
        let cs = CString::new(path.to_str()?).ok()?;
        let (mut upm, mut asc, mut has_kern) = (1000i32, 800i32, 0i32);
        let ft = unsafe { br_ft_open_face(cs.as_ptr(), &mut upm, &mut asc, &mut has_kern) };
        if ft.is_null() {
            return None;
        }
        let hhea = Self::load_table(ft, *b"hhea");
        let hmtx = Self::load_table(ft, *b"hmtx");
        let nhm = if hhea.len() >= 36 {
            (be_u16(&hhea, 34) as usize).min(hmtx.len() / 4)
        } else {
            0
        };
        let adv_units: Vec<u16> = (0..nhm).map(|i| be_u16(&hmtx, i * 4)).collect();
        let mut ascii_gid = [0u16; 128];
        let mut ascii_adv = [0u16; 128];
        let fallback_adv = adv_units.last().copied().unwrap_or(0);
        for cp in 0..128usize {
            let gid = (unsafe { br_ft_glyph_id(ft, cp as u32) }) as u16;
            ascii_gid[cp] = gid;
            ascii_adv[cp] = adv_units.get(gid as usize).copied().unwrap_or(fallback_adv);
        }
        let ascii_kern = if bake_kern {
            let gpos = Self::load_table(ft, *b"GPOS");
            let (mut tbl, has_gpos_kern) = Self::bake_gpos_ascii_kern(&gpos, &ascii_gid);
            drop(gpos);
            if !has_gpos_kern && has_kern != 0 {
                for l in 0..96usize {
                    let lg = ascii_gid[l + 32] as u32;
                    if lg == 0 {
                        continue;
                    }
                    for r in 0..96usize {
                        let rg = ascii_gid[r + 32] as u32;
                        if rg != 0 {
                            let k = unsafe { br_ft_legacy_kern_u(ft, lg, rg) };
                            tbl[l * 96 + r] = k.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        }
                    }
                }
            }
            Some(tbl)
        } else {
            None
        };
        Some(Self {
            ft,
            adv_units,
            ascii_gid,
            ascii_adv,
            ascii_kern,
            inv_upm: 1.0 / upm.max(1) as f32,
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
        let cp = ch as u32;
        if cp < 128 {
            self.ascii_gid[cp as usize]
        } else {
            (unsafe { br_ft_glyph_id(self.ft, cp) }) as u16
        }
    }

    #[inline(always)]
    pub fn h_advance_px(&self, gid: u16, px_size: f32) -> f32 {
        match self.adv_units.last() {
            Some(&last) => self.adv_units.get(gid as usize).copied().unwrap_or(last) as f32 * (px_size * self.inv_upm),
            None => px_size * 0.5,
        }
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

    /// Compiles OpenType GPOS PairPos (Format 1 & Format 2 class kerning) once into a dense 18 KiB ASCII matrix,
    /// allowing the raw 60+ KiB GPOS table to be dropped immediately and turning runtime kerning into a single O(1) load.
    pub fn bake_gpos_ascii_kern(d: &[u8], ascii_gid: &[u16; 128]) -> (Box<[i16; 96 * 96]>, bool) {
        let mut table: Box<[i16; 96 * 96]> = vec![0i16; 96 * 96].into_boxed_slice().try_into().unwrap();
        if d.len() <= 10 {
            return (table, false);
        }
        let lookups = Self::extract_kern_lookups(d);
        let ll = be_u16(d, 8) as usize;
        if lookups.is_empty() || ll == 0 || ll >= d.len() {
            return (table, false);
        }
        let ll_cnt = be_u16(d, ll) as usize;
        let mut matched = [false; 96 * 96];
        for &li in &lookups {
            if (li as usize) >= ll_cnt {
                continue;
            }
            matched.fill(false);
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
                let vf1 = be_u16(d, st.saturating_add(4));
                let vf2 = be_u16(d, st.saturating_add(6));
                if (vf1 & 0x0004) == 0 {
                    continue;
                }
                let v1_len = (vf1.count_ones() as usize) * 2;
                let v2_len = (vf2.count_ones() as usize) * 2;
                if fmt == 1 {
                    let pset_cnt = be_u16(d, st.saturating_add(8)) as usize;
                    let stride = 2 + v1_len + v2_len;
                    for l in 0..96usize {
                        let lg = ascii_gid[l + 32];
                        let Some(cov_idx) = Self::coverage_index(d, cov, lg) else { continue };
                        if (cov_idx as usize) >= pset_cnt {
                            continue;
                        }
                        let pset = st.saturating_add(be_u16(d, st.saturating_add(10 + cov_idx as usize * 2)) as usize);
                        let pcnt = be_u16(d, pset) as usize;
                        let row = l * 96;
                        for r in 0..96usize {
                            if matched[row + r] {
                                continue;
                            }
                            if let Some((_, rec)) =
                                Self::bsearch_range(d, pset.saturating_add(2), pcnt, stride, ascii_gid[r + 32], false)
                            {
                                table[row + r] = table[row + r].saturating_add(Self::value_x_advance(d, rec.saturating_add(2), vf1));
                                matched[row + r] = true;
                            }
                        }
                    }
                } else if fmt == 2 {
                    let cd1 = st.saturating_add(be_u16(d, st.saturating_add(8)) as usize);
                    let cd2 = st.saturating_add(be_u16(d, st.saturating_add(10)) as usize);
                    let c1_cnt = be_u16(d, st.saturating_add(12)) as usize;
                    let c2_cnt = be_u16(d, st.saturating_add(14)) as usize;
                    let rec_len = v1_len + v2_len;
                    let mut c2s = [usize::MAX; 96];
                    for r in 0..96usize {
                        let c2 = Self::class_def(d, cd2, ascii_gid[r + 32]) as usize;
                        if c2 < c2_cnt {
                            c2s[r] = c2;
                        }
                    }
                    for l in 0..96usize {
                        let lg = ascii_gid[l + 32];
                        if Self::coverage_index(d, cov, lg).is_none() {
                            continue;
                        }
                        let c1 = Self::class_def(d, cd1, lg) as usize;
                        if c1 >= c1_cnt {
                            continue;
                        }
                        let row = l * 96;
                        let row_base = st.saturating_add(16).saturating_add(c1.saturating_mul(c2_cnt).saturating_mul(rec_len));
                        for r in 0..96usize {
                            if matched[row + r] || c2s[r] == usize::MAX {
                                continue;
                            }
                            let cell = row_base.saturating_add(c2s[r].saturating_mul(rec_len));
                            if cell < d.len() {
                                table[row + r] = table[row + r].saturating_add(Self::value_x_advance(d, cell, vf1));
                                matched[row + r] = true;
                            }
                        }
                    }
                }
            }
        }
        (table, true)
    }

    #[inline(always)]
    pub fn ascii_kern_units(&self, prev: char, ch: char) -> i32 {
        let Some(ref tbl) = self.ascii_kern else { return 0 };
        let (a, b) = (prev as u32, ch as u32);
        if (32..128).contains(&a) && (32..128).contains(&b) {
            tbl[(a - 32) as usize * 96 + (b - 32) as usize] as i32
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn ascii_kern_px(&self, prev: char, ch: char, px_size: f32) -> f32 {
        self.ascii_kern_units(prev, ch) as f32 * (px_size * self.inv_upm)
    }
}

impl Drop for FontFace {
    fn drop(&mut self) {
        unsafe { br_ft_close_face(self.ft) };
    }
}

impl FontStack {
    fn scan_font_files(short_circuit: Option<&[&str]>) -> Vec<PathBuf> {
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
                        if let Some(targets) = short_circuit
                            && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| targets.contains(&n))
                        {
                            return vec![p];
                        }
                        files.push(p);
                    }
                }
            }
        }
        files.sort();
        files
    }

    fn discover_fallback() -> Option<FontFace> {
        if let Some(p) = std::env::var_os("BREV_FALLBACK_FONT").filter(|v| !v.is_empty())
            && let Some(face) = FontFace::open(&PathBuf::from(p), false)
        {
            return Some(face);
        }
        let targets = ["DejaVuSans.ttf", "NotoSans-Regular.ttf", "FreeSans.ttf"];
        let files = Self::scan_font_files(Some(&targets));
        targets.iter().find_map(|&want| {
            files
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(want))
                .and_then(|p| FontFace::open(p, false))
        })
    }

    pub fn load_system() -> Result<Self, String> {
        let sans = std::env::var_os("BREV_FONT")
            .filter(|v| !v.is_empty())
            .and_then(|p| FontFace::open(&PathBuf::from(p), true))
            .or_else(|| {
                let files = Self::scan_font_files(Some(&["IBMPlexSans-Regular.otf", "IBMPlexSans-Regular.ttf"]));
                let open_first = |names: &[&str]| -> Option<FontFace> {
                    names.iter().find_map(|&want| {
                        files
                            .iter()
                            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(want))
                            .and_then(|p| FontFace::open(p, true))
                    })
                };
                open_first(&[
                    "IBMPlexSans-Regular.otf",
                    "IBMPlexSans-Regular.ttf",
                    "Inter-Regular.otf",
                    "Inter-Regular.ttf",
                    "InterVariable.ttf",
                    "NotoSans-Regular.ttf",
                    "DejaVuSans.ttf",
                    "LiberationSans-Regular.ttf",
                ])
                .or_else(|| {
                    files
                        .iter()
                        .find(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.to_ascii_lowercase().contains("sans"))
                        })
                        .and_then(|p| FontFace::open(p, true))
                })
                .or_else(|| files.iter().find_map(|p| FontFace::open(p, true)))
            })
            .ok_or_else(|| "FreeType unavailable or no system fonts found".to_owned())?;

        Ok(Self {
            sans,
            fallback: OnceCell::new(),
            slots: vec![GlyphSlot::default(); 4096],
            alpha_arena: Vec::with_capacity(64 * 1024),
        })
    }

    #[inline]
    pub fn resolve(&self, ch: char) -> (u8, &FontFace, u16) {
        let gid = self.sans.glyph_id(ch);
        if gid != 0 {
            return (0, &self.sans, gid);
        }
        if let Some(fb) = self.fallback.get_or_init(Self::discover_fallback).as_ref() {
            let fgid = fb.glyph_id(ch);
            if fgid != 0 {
                return (1, fb, fgid);
            }
        }
        (0, &self.sans, 0)
    }

    #[inline(always)]
    pub fn pair_kern_px(&self, prev: char, ch: char, px_size: f32) -> f32 {
        self.sans.ascii_kern_px(prev, ch, px_size)
    }

    #[inline(always)]
    pub fn char_step_px(&self, px_size: f32, prev: Option<char>, ch: char) -> f32 {
        let cp = ch as u32;
        if cp < 128 && self.sans.ascii_gid[cp as usize] != 0 {
            let adv = self.sans.ascii_adv[cp as usize] as i32;
            let kern = prev.map_or(0, |p| self.sans.ascii_kern_units(p, ch));
            return (adv + kern) as f32 * (px_size * self.sans.inv_upm);
        }
        let (_, f, gid) = self.resolve(ch);
        let kern = prev.map_or(0.0, |p| self.sans.ascii_kern_px(p, ch, px_size));
        kern + f.h_advance_px(gid, px_size)
    }

    pub fn measure_px(&self, px_size: f32, s: &str) -> f32 {
        let mut w = 0.0f32;
        let mut prev = None;
        for ch in s.chars() {
            w += self.char_step_px(px_size, prev, ch);
            prev = Some(ch);
        }
        w
    }

    /// Smallest byte offset `i` in `s` such that `&s[i..]` fits within `max_w` ($O(\text{visible chars})$, exact kerning).
    pub fn fit_tail_start(&self, px_size: f32, s: &str, max_w: f32) -> usize {
        let mut start = s.len();
        let mut w = 0.0f32;
        let mut right: Option<char> = None;
        for (i, ch) in s.char_indices().rev() {
            let dw = self.char_step_px(px_size, None, ch) + right.map_or(0.0, |r| self.sans.ascii_kern_px(ch, r, px_size));
            if w + dw > max_w {
                break;
            }
            w += dw;
            start = i;
            right = Some(ch);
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

        let (_, f, gid) = self.resolve(ch);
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
