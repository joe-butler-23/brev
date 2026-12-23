use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::iter::Peekable;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use saphyr_parser::{Event, Parser, ScalarStyle, StrInput};

use crate::automaton::signature_u64;
use crate::source::{PromptSource, SopsSecretSource, SourceRecord, UpsertPrompt, YamlPromptSource};

unsafe extern "C" {
    fn br_strftime_now(fmt: *const i8, out: *mut i8, cap: usize) -> usize;
    fn br_bzero(ptr: *mut u8, len: usize);
}

/// RAII string buffer that wipes its entire backing heap allocation via `explicit_bzero` on drop.
/// Deliberately omits `Debug` and `Display` so secret buffers cannot be accidentally logged.
pub struct ZeroStr(String);

impl ZeroStr {
    #[inline]
    pub fn new(s: String) -> Self {
        Self(s)
    }
    #[inline]
    fn from_cow(c: Cow<'_, str>) -> Self {
        match c {
            Cow::Borrowed(b) => Self(b.to_owned()),
            Cow::Owned(o) => Self(o),
        }
    }
    #[inline]
    pub fn take_string(&mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Deref for ZeroStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for ZeroStr {
    fn drop(&mut self) {
        unsafe {
            let v = self.0.as_mut_vec();
            let cap = v.capacity();
            if cap > 0 {
                br_bzero(v.as_mut_ptr(), cap);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseStyle {
    AsIs,
    Capitalized,
    Upper,
}

impl CaseStyle {
    pub fn detect(matched: &[char]) -> Self {
        let mut alphas = matched.iter().copied().filter(|c| c.is_alphabetic());
        let Some(first) = alphas.next() else {
            return Self::AsIs;
        };
        if !first.is_uppercase() {
            return Self::AsIs;
        }
        let mut has_second = false;
        let mut all_upper = true;
        for c in alphas {
            has_second = true;
            if !c.is_uppercase() {
                all_upper = false;
                break;
            }
        }
        if has_second && all_upper {
            Self::Upper
        } else {
            Self::Capitalized
        }
    }

    pub fn apply(self, s: &str) -> ZeroStr {
        match self {
            Self::AsIs => ZeroStr::new(s.to_owned()),
            Self::Upper => ZeroStr::new(s.to_uppercase()),
            Self::Capitalized => {
                let mut out = String::with_capacity(s.len() + 4);
                let mut chars = s.chars();
                if let Some(f) = chars.next() {
                    for uc in f.to_uppercase() {
                        out.push(uc);
                    }
                    out.push_str(chars.as_str());
                }
                ZeroStr::new(out)
            }
        }
    }
}

pub struct ExpandedSnippet {
    pub text: ZeroStr,
    pub cursor_back_chars: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub off: u32,
    pub len: u32,
}

pub const ENTRY_USER: u8 = 1 << 0;
pub const ENTRY_SECRET: u8 = 1 << 1;
pub const ENTRY_LEFT_WORD: u8 = 1 << 2;
pub const ENTRY_RIGHT_WORD: u8 = 1 << 3;
pub const ENTRY_PROPAGATE_CASE: u8 = 1 << 4;

/// Flat `Copy` catalog row (`0` heap pointers; secrets hold `0` replacement bytes in `arena` at rest).
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub id: Span,
    pub trig_start: u32,
    pub trig_count: u16,
    pub tag_start: u32,
    pub tag_count: u16,
    pub var_start: u32,
    pub var_count: u16,
    pub secret_file: u16,
    pub secret_ordinal: u16,
    pub flags: u8,
    pub disp_trig: Span,
    pub disp_tags: Span,
    pub summary: Span,
    pub body: Span,
    pub sig: u64,
}

impl Entry {
    #[inline]
    pub fn is_editable(self) -> bool {
        (self.flags & ENTRY_USER) != 0 && !self.is_secret()
    }
    #[inline]
    pub fn is_secret(self) -> bool {
        (self.flags & ENTRY_SECRET) != 0
    }
    #[inline]
    pub fn left_word(self) -> bool {
        (self.flags & ENTRY_LEFT_WORD) != 0
    }
    #[inline]
    pub fn right_word(self) -> bool {
        (self.flags & ENTRY_RIGHT_WORD) != 0
    }
    #[inline]
    pub fn propagate_case(self) -> bool {
        (self.flags & ENTRY_PROPAGATE_CASE) != 0
    }
}

pub struct Catalog {
    arena: Vec<u8>,
    pub trigs: Vec<Span>,
    pub tags: Vec<Span>,
    pub vars: Vec<(Span, Span)>,
    pub secret_files: Vec<PathBuf>,
    pub entries: Vec<Entry>,
    pub errors: Vec<String>,
}

fn expand_inline_dates(src: &str) -> Option<String> {
    if !src.contains("{{date:") {
        return None;
    }
    let mut out = String::with_capacity(src.len() + 32);
    let mut rest = src;
    let mut changed = false;
    while let Some(pos) = rest.find("{{date:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 7..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[pos..]);
            rest = "";
            break;
        };
        let fmt = &after[..end];
        let mut expanded = false;
        if !fmt.is_empty()
            && let Ok(cfmt) = CString::new(fmt)
        {
            let mut buf = [0i8; 128];
            let n = unsafe { br_strftime_now(cfmt.as_ptr(), buf.as_mut_ptr(), buf.len()) };
            if n > 0 {
                let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n) };
                out.push_str(&String::from_utf8_lossy(bytes));
                expanded = true;
                changed = true;
            }
        }
        if !expanded {
            out.push_str(&rest[pos..pos + 7 + end + 2]);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

impl Catalog {
    fn push_str(&mut self, s: &str) -> Span {
        let off = u32::try_from(self.arena.len()).expect("catalog arena exceeded 4 GiB");
        let len = u32::try_from(s.len()).expect("catalog string exceeded 4 GiB");
        self.arena.extend_from_slice(s.as_bytes());
        Span { off, len }
    }
    #[inline]
    pub fn bytes(&self, sp: Span) -> &[u8] {
        &self.arena[sp.off as usize..(sp.off + sp.len) as usize]
    }
    #[inline]
    pub fn str(&self, sp: Span) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.bytes(sp)) }
    }
    #[inline]
    pub fn entry_id(&self, e: &Entry) -> &str {
        self.str(e.id)
    }
    #[inline]
    pub fn entry_trigs(&self, e: &Entry) -> &[Span] {
        let s = e.trig_start as usize;
        &self.trigs[s..s + e.trig_count as usize]
    }
    #[inline]
    pub fn entry_tags(&self, e: &Entry) -> &[Span] {
        let s = e.tag_start as usize;
        &self.tags[s..s + e.tag_count as usize]
    }
    #[inline]
    pub fn primary<'a>(&'a self, e: &Entry) -> &'a str {
        self.entry_trigs(e).first().map_or("", |&sp| self.str(sp))
    }

    pub fn from_records(mut records: Vec<SourceRecord>, errors: Vec<String>) -> Self {
        records.sort_by(|a, b| {
            let ka = a
                .triggers
                .first()
                .map(|s| (0u8, s.to_ascii_lowercase()))
                .unwrap_or_else(|| (1u8, a.title.to_ascii_lowercase()));
            let kb = b
                .triggers
                .first()
                .map(|s| (0u8, s.to_ascii_lowercase()))
                .unwrap_or_else(|| (1u8, b.title.to_ascii_lowercase()));
            ka.cmp(&kb)
        });

        let mut cat = Catalog {
            arena: Vec::with_capacity(8192),
            trigs: Vec::with_capacity(records.len() * 2),
            tags: Vec::with_capacity(records.len() * 2),
            vars: Vec::new(),
            secret_files: Vec::new(),
            entries: Vec::with_capacity(records.len()),
            errors,
        };

        for rec in records {
            let is_secret = rec.secret.is_some();
            if !is_secret && rec.replace.is_empty() {
                continue;
            }
            let (sec_idx, sec_ord) = if let Some((path, ord)) = rec.secret {
                let idx = if let Some(pos) = cat.secret_files.iter().position(|p| p == &path) {
                    u16::try_from(pos).expect("too many secret files")
                } else {
                    let i = u16::try_from(cat.secret_files.len()).expect("too many secret files");
                    cat.secret_files.push(path);
                    i
                };
                (idx, ord)
            } else {
                (0, 0)
            };

            let id_sp = rec.id.as_deref().map_or(Span::default(), |s| cat.push_str(s));

            let trig_start = u32::try_from(cat.trigs.len()).expect("too many triggers");
            let trig_count = u16::try_from(rec.triggers.len()).unwrap_or(u16::MAX);
            let mut seen_t = HashSet::new();
            let mut disp_parts: Vec<&str> = Vec::new();
            for t in rec.triggers.iter().take(trig_count as usize) {
                let sp = cat.push_str(t);
                cat.trigs.push(sp);
                if seen_t.insert(t.to_ascii_lowercase()) {
                    disp_parts.push(t.as_str());
                }
            }
            let disp_trig = if disp_parts.len() == 1 && trig_count > 0 {
                cat.trigs[trig_start as usize]
            } else if disp_parts.is_empty() {
                cat.push_str("·")
            } else {
                cat.push_str(&disp_parts.join(", "))
            };

            let tag_start = u32::try_from(cat.tags.len()).expect("too many tags");
            let mut clean_tags: Vec<String> = Vec::new();
            let mut seen_tag = HashSet::new();
            for raw_tag in &rec.tags {
                let t = raw_tag.trim().trim_start_matches('#');
                if !t.is_empty() && seen_tag.insert(t.to_ascii_lowercase()) {
                    clean_tags.push(t.to_owned());
                }
            }
            let tag_count = u16::try_from(clean_tags.len()).unwrap_or(u16::MAX);
            for t in clean_tags.iter().take(tag_count as usize) {
                let sp = cat.push_str(t);
                cat.tags.push(sp);
            }
            let disp_tags = if clean_tags.is_empty() {
                Span::default()
            } else {
                let mut s = String::new();
                for (i, t) in clean_tags.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    s.push('#');
                    s.push_str(t);
                }
                cat.push_str(&s)
            };

            let var_start = u32::try_from(cat.vars.len()).expect("too many vars");
            let var_count = u16::try_from(rec.date_vars.len()).unwrap_or(u16::MAX);
            for (vn, vf) in rec.date_vars.iter().take(var_count as usize) {
                let ph = cat.push_str(&format!("{{{{{vn}}}}}"));
                let fm = cat.push_str(vf);
                cat.vars.push((ph, fm));
            }

            let lbl = collapse_ws(&rec.title);
            let lbl_clean = lbl.strip_suffix('.').unwrap_or(&lbl);
            let tags_joined = clean_tags.join(" ");

            let (summary, body, sig) = if is_secret {
                let sum_str = if lbl_clean.is_empty() {
                    "Secret snippet (zero-resident-RAM, zero-clipboard expansion)"
                } else {
                    lbl_clean
                };
                let trig_joined = rec.triggers.join(" ");
                let sig = signature_u64(&[trig_joined.as_str(), tags_joined.as_str(), sum_str]);
                (cat.push_str(sum_str), Span::default(), sig)
            } else {
                let body_sp = cat.push_str(&rec.replace);
                let sum_sp = if !lbl_clean.is_empty() {
                    cat.push_str(lbl_clean)
                } else {
                    let flat = collapse_ws(&rec.replace);
                    let capped: String = flat.chars().take(160).collect();
                    if capped == *rec.replace { body_sp } else { cat.push_str(&capped) }
                };
                let trig_joined = rec.triggers.join(" ");
                let sig = signature_u64(&[trig_joined.as_str(), tags_joined.as_str(), lbl.as_str(), &rec.replace]);
                (sum_sp, body_sp, sig)
            };

            let flags = (if rec.editable && !is_secret { ENTRY_USER } else { 0 })
                | (if is_secret { ENTRY_SECRET } else { 0 })
                | (if rec.left_word || rec.word { ENTRY_LEFT_WORD } else { 0 })
                | (if rec.right_word || rec.word { ENTRY_RIGHT_WORD } else { 0 })
                | (if rec.propagate_case { ENTRY_PROPAGATE_CASE } else { 0 });

            cat.entries.push(Entry {
                id: id_sp,
                trig_start,
                trig_count,
                tag_start,
                tag_count,
                var_start,
                var_count,
                secret_file: sec_idx,
                secret_ordinal: sec_ord,
                flags,
                disp_trig,
                disp_tags,
                summary,
                body,
                sig,
            });
        }
        cat
    }

    pub fn expand_ephemeral(&self, e: &Entry, case_style: CaseStyle) -> ExpandedSnippet {
        let mut cur = if e.is_secret() {
            let Some(path) = self.secret_files.get(e.secret_file as usize) else {
                return ExpandedSnippet {
                    text: ZeroStr::new(String::new()),
                    cursor_back_chars: 0,
                };
            };
            let raw = ZeroStr::new(fs::read_to_string(path).unwrap_or_default());
            let mut found = ZeroStr::new(String::new());
            if let Ok(mut ms) = parse_matches_doc(&raw, false, false)
                && let Some(m) = ms.get_mut(e.secret_ordinal as usize)
            {
                found = ZeroStr::new(m.replace.take_string());
            }
            found
        } else {
            ZeroStr::new(self.str(e.body).to_owned())
        };

        if e.var_count > 0 {
            let vs = e.var_start as usize;
            for &(ph_sp, fmt_sp) in &self.vars[vs..vs + e.var_count as usize] {
                if let Ok(cfmt) = CString::new(self.str(fmt_sp)) {
                    let mut buf = [0i8; 128];
                    let n = unsafe { br_strftime_now(cfmt.as_ptr(), buf.as_mut_ptr(), buf.len()) };
                    if n > 0 {
                        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n) };
                        let val = String::from_utf8_lossy(bytes);
                        cur = ZeroStr::new(cur.replace(self.str(ph_sp), &val));
                    }
                }
            }
        }

        if let Some(inlined) = expand_inline_dates(&cur) {
            cur = ZeroStr::new(inlined);
        }

        if e.propagate_case() && case_style != CaseStyle::AsIs {
            cur = case_style.apply(&cur);
        }

        let mut cursor_back_chars = 0usize;
        if !e.is_secret()
            && let Some(idx) = cur.find("$|$")
        {
            let after = &cur[idx + 3..];
            cursor_back_chars = after.chars().count();
            let mut stripped = String::with_capacity(cur.len() - 3);
            stripped.push_str(&cur[..idx]);
            stripped.push_str(after);
            cur = ZeroStr::new(stripped);
        }

        ExpandedSnippet {
            text: cur,
            cursor_back_chars,
        }
    }
}

pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

pub fn match_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("BREV_YAML_DIR") {
        return PathBuf::from(d);
    }
    if let Some(d) = std::env::var_os("ESPANSO_CONFIG_DIR") {
        return PathBuf::from(d).join("match");
    }
    PathBuf::from(std::env::var_os("HOME").expect("HOME unset")).join(".config/brev")
}

// --- Full YAML 1.2 + RFC 8259 Surrogate-Compatible Zeroizing Streaming Loader (`saphyr-parser`) ---

const MAX_DEPTH: usize = 24;

pub struct ParsedMatch {
    pub triggers: Vec<String>,
    pub label: Option<String>,
    pub tags: Vec<String>,
    pub replace: ZeroStr,
    pub has_replace: bool,
    pub left_word: bool,
    pub right_word: bool,
    pub propagate_case: bool,
    pub date_vars: Vec<(String, String)>,
}

/// Pre-folds RFC 8259 JSON UTF-16 surrogate pairs (`\uD83D\uDE00`, emitted by `jq`) into YAML 1.2 `\U0001F600`.
fn normalize_json_surrogates(raw: &str) -> Option<ZeroStr> {
    if !raw.contains("\\uD") && !raw.contains("\\ud") {
        return None;
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if i + 12 <= b.len()
            && b[i] == b'\\'
            && b[i + 1] == b'u'
            && b[i + 6] == b'\\'
            && b[i + 7] == b'u'
            && let Ok(h_str) = std::str::from_utf8(&b[i + 2..i + 6])
            && let Ok(l_str) = std::str::from_utf8(&b[i + 8..i + 12])
            && let (Ok(hi), Ok(lo)) = (u32::from_str_radix(h_str, 16), u32::from_str_radix(l_str, 16))
            && (0xD800..=0xDBFF).contains(&hi)
            && (0xDC00..=0xDFFF).contains(&lo)
        {
            let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
            out.push_str(&format!("\\U{cp:08X}"));
            i += 12;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Some(ZeroStr::new(out))
}

pub enum YNode {
    Null,
    Str(ZeroStr),
    Seq(Vec<YNode>),
    Map(Vec<(ZeroStr, YNode)>),
}

fn next_node<'a>(
    it: &mut Peekable<Parser<'a, StrInput<'a>>>,
    skip_replace: bool,
    skip_here: bool,
    depth: usize,
) -> Result<Option<YNode>, String> {
    if depth > MAX_DEPTH {
        return Err("YAML nesting depth limit exceeded".into());
    }
    while let Some(res) = it.next() {
        let (ev, _) = res.map_err(|e| e.to_string())?;
        match ev {
            Event::Nothing | Event::StreamStart | Event::DocumentStart(_) | Event::DocumentEnd => continue,
            Event::StreamEnd => return Ok(None),
            Event::Alias(_) => return Ok(Some(YNode::Null)),
            Event::Scalar(cow, style, _, _) => {
                if skip_here {
                    let _ = ZeroStr::from_cow(cow);
                    return Ok(Some(YNode::Str(ZeroStr::new(String::new()))));
                }
                if style == ScalarStyle::Plain && matches!(&*cow, "null" | "Null" | "NULL" | "~") {
                    return Ok(Some(YNode::Null));
                }
                return Ok(Some(YNode::Str(ZeroStr::from_cow(cow))));
            }
            Event::SequenceStart(_, _) => {
                let mut seq = Vec::new();
                loop {
                    match it.peek() {
                        None => return Err("Unexpected EOF in YAML sequence".into()),
                        Some(Err(_)) => {
                            let err = it.next().unwrap().unwrap_err();
                            return Err(err.to_string());
                        }
                        Some(Ok((Event::SequenceEnd, _))) => {
                            let _ = it.next();
                            break;
                        }
                        Some(Ok(_)) => {
                            if let Some(v) = next_node(it, skip_replace, skip_here, depth + 1)?
                                && !skip_here
                            {
                                seq.push(v);
                            }
                        }
                    }
                }
                return Ok(Some(YNode::Seq(seq)));
            }
            Event::MappingStart(_, _) => {
                let mut pairs = Vec::new();
                loop {
                    match it.peek() {
                        None => return Err("Unexpected EOF in YAML mapping".into()),
                        Some(Err(_)) => {
                            let err = it.next().unwrap().unwrap_err();
                            return Err(err.to_string());
                        }
                        Some(Ok((Event::MappingEnd, _))) => {
                            let _ = it.next();
                            break;
                        }
                        Some(Ok(_)) => {
                            let Some(k_node) = next_node(it, skip_replace, skip_here, depth + 1)? else {
                                return Err("Missing key in YAML mapping".into());
                            };
                            let key = match k_node {
                                YNode::Str(s) => s,
                                _ => ZeroStr::new(String::new()),
                            };
                            let child_skip = skip_here || (skip_replace && &*key == "replace");
                            let Some(val) = next_node(it, skip_replace, child_skip, depth + 1)? else {
                                return Err("Missing value in YAML mapping".into());
                            };
                            if !skip_here {
                                pairs.push((key, val));
                            }
                        }
                    }
                }
                return Ok(Some(YNode::Map(pairs)));
            }
            Event::SequenceEnd | Event::MappingEnd => return Err("Unbalanced YAML collection terminator".into()),
        }
    }
    Ok(None)
}

/// Parses a single YAML 1.2 or JSON document (RFC 8259 surrogate-compatible) into a `YNode`.
pub fn parse_yaml_node(raw: &str) -> Result<Option<YNode>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let folded = normalize_json_surrogates(raw);
    let src: &str = folded.as_deref().unwrap_or(raw);
    let mut parser = Parser::new_from_str(src).peekable();
    next_node(&mut parser, false, false, 0)
}

fn extract_date_vars(seq: Vec<YNode>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for vv in seq {
        let YNode::Map(vp) = vv else { continue };
        let (mut vn, mut vt) = (String::new(), String::new());
        let mut vf = String::from("%Y-%m-%d");
        for (vk, vval) in vp {
            match (&*vk, vval) {
                ("name", YNode::Str(mut s)) => vn = s.take_string(),
                ("type", YNode::Str(mut s)) => vt = s.take_string(),
                ("params", YNode::Map(pp)) => {
                    for (pk, pv) in pp {
                        if &*pk == "format"
                            && let YNode::Str(mut s) = pv
                        {
                            vf = s.take_string();
                        }
                    }
                }
                _ => {}
            }
        }
        if !vn.is_empty() && vt == "date" && !vf.is_empty() {
            out.push((vn, vf));
        }
    }
    out
}

#[inline]
pub fn parse_bool(s: &str) -> bool {
    matches!(s.trim(), "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "1")
}

pub fn parse_matches_doc(raw: &str, skip_replace: bool, strict: bool) -> Result<Vec<ParsedMatch>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let folded = normalize_json_surrogates(raw);
    let src: &str = folded.as_deref().unwrap_or(raw);
    let mut parser = Parser::new_from_str(src).peekable();

    let mut out = Vec::new();
    let mut found_matches_key = false;

    while let Some(doc) = next_node(&mut parser, skip_replace, false, 0)? {
        let YNode::Map(top) = doc else {
            if strict {
                return Err("Expected top-level YAML/JSON mapping with 'matches:'".into());
            }
            continue;
        };

        let mut global_date_vars: Vec<(String, String)> = Vec::new();
        let mut match_seqs: Vec<Vec<YNode>> = Vec::new();

        for (k, v) in top {
            match (&*k, v) {
                ("global_vars", YNode::Seq(gvs)) => global_date_vars.extend(extract_date_vars(gvs)),
                ("matches", YNode::Seq(ms)) => {
                    found_matches_key = true;
                    match_seqs.push(ms);
                }
                ("matches", _) if strict => return Err("'matches' must be a list".into()),
                _ => {}
            }
        }

        for ms in match_seqs {
            for item in ms {
                let YNode::Map(mp) = item else {
                    if strict {
                        return Err("Each match entry must be a mapping".into());
                    }
                    continue;
                };
                let mut pm = ParsedMatch {
                    triggers: Vec::new(),
                    label: None,
                    tags: Vec::new(),
                    replace: ZeroStr::new(String::new()),
                    has_replace: false,
                    left_word: false,
                    right_word: false,
                    propagate_case: false,
                    date_vars: global_date_vars.clone(),
                };
                for (mk, mv) in mp {
                    match (&*mk, mv) {
                        ("trigger", YNode::Str(mut s)) => {
                            if !s.is_empty() {
                                pm.triggers.push(s.take_string());
                            }
                        }
                        ("triggers", YNode::Seq(ts)) => {
                            for tv in ts {
                                if let YNode::Str(mut s) = tv
                                    && !s.is_empty()
                                {
                                    pm.triggers.push(s.take_string());
                                }
                            }
                        }
                        ("tags", YNode::Seq(ts)) => {
                            for tv in ts {
                                if let YNode::Str(mut s) = tv {
                                    let t = s.take_string();
                                    let clean = t.trim().trim_start_matches('#');
                                    if !clean.is_empty() {
                                        pm.tags.push(clean.to_owned());
                                    }
                                }
                            }
                        }
                        ("label", YNode::Str(mut s)) => pm.label = Some(s.take_string()),
                        ("replace", YNode::Str(s)) => {
                            pm.has_replace = true;
                            pm.replace = s;
                        }
                        ("word", YNode::Str(s)) if parse_bool(&s) => {
                            pm.left_word = true;
                            pm.right_word = true;
                        }
                        ("left_word", YNode::Str(s)) if parse_bool(&s) => pm.left_word = true,
                        ("right_word", YNode::Str(s)) if parse_bool(&s) => pm.right_word = true,
                        ("propagate_case", YNode::Str(s)) if parse_bool(&s) => pm.propagate_case = true,
                        ("vars", YNode::Seq(vs)) => {
                            for (vn, vf) in extract_date_vars(vs) {
                                if let Some(slot) = pm.date_vars.iter_mut().find(|(n, _)| n == &vn) {
                                    slot.1 = vf;
                                } else {
                                    pm.date_vars.push((vn, vf));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                out.push(pm);
            }
        }
    }

    if strict && !found_matches_key {
        return Err("Missing 'matches:' key in YAML file (press Alt+E to inspect)".into());
    }
    Ok(out)
}

pub fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parses comma/whitespace-separated triggers from the UI input box.
/// When `auto_cap` is true (new prompt), `:lower` automatically gets a `:Lower` sibling if not already present.
pub fn parse_triggers_input(
    raw_trig: &str,
    existing: &HashSet<&str>,
    auto_cap: bool,
) -> Result<Vec<String>, String> {
    if raw_trig.trim().is_empty() {
        return Err("Enter at least one trigger (e.g. :foo)".into());
    }
    let has_comma = raw_trig.contains(',');
    let mut typed: Vec<String> = Vec::new();
    for part in raw_trig.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if has_comma || trimmed.starts_with(':') || trimmed.starts_with(';') {
            if !has_comma && (trimmed.starts_with(':') || trimmed.starts_with(';')) && trimmed.contains(char::is_whitespace) {
                for tok in trimmed.split_whitespace() {
                    typed.push(tok.to_owned());
                }
            } else {
                typed.push(trimmed.to_owned());
            }
        } else {
            typed.push(part.trim_start().to_owned());
        }
    }
    if typed.is_empty() {
        return Err("Enter at least one trigger (e.g. :foo)".into());
    }

    let mut final_trigs = Vec::new();
    for t in &typed {
        if existing.contains(t.as_str()) {
            return Err(format!("Trigger {t} already exists"));
        }
        if !final_trigs.iter().any(|x| x == t) {
            final_trigs.push(t.clone());
        }
        if auto_cap {
            let mut chars = t.chars();
            if chars.next() == Some(':')
                && let Some(c1) = chars.next()
                && c1.is_ascii_lowercase()
            {
                let cap = format!(":{}{}", c1.to_ascii_uppercase(), chars.as_str());
                if !existing.contains(cap.as_str()) && !final_trigs.contains(&cap) {
                    final_trigs.push(cap);
                }
            }
        }
    }
    Ok(final_trigs)
}

pub fn parse_tags_input(raw_tags: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tok in raw_tags.split(|c: char| c == ',' || c.is_whitespace()) {
        let clean = tok.trim().trim_start_matches('#');
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean.to_owned());
        }
    }
    out
}

/// Convenience loader for directory-based YAML + in-directory secret fixtures (used by tests and CLI helpers).
#[allow(dead_code)]
pub fn load_catalog(dir: &Path) -> Catalog {
    let src = YamlPromptSource::new(dir.to_path_buf());
    let secrets = SopsSecretSource::from_dir(dir);
    crate::source::load_catalog_from(&src, &secrets)
}

#[allow(dead_code)]
pub fn save_user_snippet(dir: &Path, cat: &Catalog, raw_trig: &str, raw_label: &str, replace: &str) -> Result<String, String> {
    if replace.is_empty() {
        return Err("Replacement text cannot be empty".into());
    }
    let existing: HashSet<&str> = cat.trigs.iter().map(|&sp| cat.str(sp)).collect();
    let triggers = parse_triggers_input(raw_trig, &existing, true)?;
    let primary = triggers[0].clone();
    let src = YamlPromptSource::new(dir.to_path_buf());
    src.upsert(&UpsertPrompt {
        id: None,
        title: raw_label.trim().to_owned(),
        triggers,
        replace: replace.to_owned(),
        tags: Vec::new(),
        word: false,
        propagate_case: false,
    })?;
    Ok(primary)
}

#[allow(dead_code)]
pub fn delete_user_snippet(dir: &Path, primary_trig: &str) -> Result<bool, String> {
    if primary_trig.is_empty() {
        return Ok(false);
    }
    let src = YamlPromptSource::new(dir.to_path_buf());
    src.delete_by_trigger(primary_trig)
}
