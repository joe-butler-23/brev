use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::iter::Peekable;
use std::ops::Deref;
use std::path::PathBuf;

use saphyr_parser::{Event, Parser, ScalarStyle, StrInput};
use zeroize::Zeroize;

use crate::source::SourceRecord;

/// RAII string buffer wiped via `zeroize` on drop; omits `Debug`/`Display` so secrets cannot be accidentally logged.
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
        self.0.zeroize();
    }
}

/// Catalog row (zero `unsafe` arena indexing; secrets hold `0` replacement bytes in RAM at rest).
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub triggers: Vec<String>,
    pub tags: Vec<String>,
    pub disp_trig: String,
    pub summary: String,
    pub body: String,
    pub editable: bool,
    pub secret: Option<(PathBuf, u16)>,
}

impl Entry {
    #[inline]
    pub fn is_editable(&self) -> bool {
        self.editable && self.secret.is_none()
    }
    #[inline]
    pub fn is_secret(&self) -> bool {
        self.secret.is_some()
    }
    #[inline]
    pub fn primary(&self) -> &str {
        self.triggers.first().map_or("", String::as_str)
    }
}

pub struct Catalog {
    pub entries: Vec<Entry>,
    pub errors: Vec<String>,
}

fn strftime_now(fmt: &str) -> Option<String> {
    let cfmt = CString::new(fmt).ok()?;
    let mut now: libc::time_t = 0;
    let mut lt: libc::tm = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 128];
    let n = unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut lt);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), cfmt.as_ptr(), &lt)
    };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n]).into_owned())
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
        if !fmt.is_empty()
            && let Some(val) = strftime_now(fmt)
        {
            out.push_str(&val);
            changed = true;
        } else {
            out.push_str(&rest[pos..pos + 7 + end + 2]);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

impl Catalog {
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

        let mut entries = Vec::with_capacity(records.len());
        for mut rec in records {
            let is_secret = rec.secret.is_some();
            if !is_secret && rec.replace.is_empty() {
                continue;
            }
            let mut seen_t = HashSet::new();
            let mut disp_parts: Vec<&str> = Vec::new();
            for t in &rec.triggers {
                if seen_t.insert(t.to_ascii_lowercase()) {
                    disp_parts.push(t.as_str());
                }
            }
            let disp_trig = if disp_parts.is_empty() {
                "·".into()
            } else {
                disp_parts.join(", ")
            };

            let mut tags = Vec::new();
            let mut seen_tag = HashSet::new();
            for raw_tag in &rec.tags {
                let t = raw_tag.trim().trim_start_matches('#');
                if !t.is_empty() && seen_tag.insert(t.to_ascii_lowercase()) {
                    tags.push(t.to_owned());
                }
            }

            let lbl = collapse_ws(&rec.title);
            let lbl_clean = lbl.strip_suffix('.').unwrap_or(&lbl);
            let (summary, body) = if is_secret {
                let s = if lbl_clean.is_empty() {
                    "Secret snippet (zero-resident-RAM, zero-clipboard expansion)".into()
                } else {
                    lbl_clean.to_owned()
                };
                (s, String::new())
            } else {
                let body = rec.replace.take_string();
                let sum = if !lbl_clean.is_empty() {
                    lbl_clean.to_owned()
                } else {
                    collapse_ws(&body).chars().take(160).collect()
                };
                (sum, body)
            };

            entries.push(Entry {
                id: rec.id.unwrap_or_default(),
                triggers: rec.triggers,
                tags,
                disp_trig,
                summary,
                body,
                editable: rec.editable && !is_secret,
                secret: rec.secret,
            });
        }
        Self { entries, errors }
    }

    /// Reads secrets ephemerally from the uncanonicalized `/run/secrets/...` symlink path so NixOS switch
    /// symlink flips never break secrets with `ENOENT`. Returns `Err` rather than silently expanding `""`.
    pub fn expand_ephemeral(&self, e: &Entry) -> Result<ZeroStr, String> {
        let cur = if let Some((path, ord)) = &e.secret {
            let raw_str = fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
            let raw = ZeroStr::new(raw_str);
            let mut ms = parse_matches_doc(&raw, false)?;
            let m = ms
                .get_mut(*ord as usize)
                .ok_or_else(|| format!("{}: secret ordinal {} missing", path.display(), ord))?;
            ZeroStr::new(m.replace.take_string())
        } else {
            ZeroStr::new(e.body.clone())
        };

        Ok(match expand_inline_dates(&cur) {
            Some(inlined) => ZeroStr::new(inlined),
            None => cur,
        })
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

// --- Zeroizing Streaming YAML 1.2 Loader (strictly for `/run/secrets/rendered/brev_secrets.yml`) ---

const MAX_DEPTH: usize = 24;

pub struct ParsedMatch {
    pub triggers: Vec<String>,
    pub label: Option<String>,
    pub tags: Vec<String>,
    pub replace: ZeroStr,
    pub has_replace: bool,
}

enum YNode {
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
                        Some(Err(_)) => return Err(it.next().unwrap().unwrap_err().to_string()),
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
                        Some(Err(_)) => return Err(it.next().unwrap().unwrap_err().to_string()),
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

pub fn parse_matches_doc(raw: &str, skip_replace: bool) -> Result<Vec<ParsedMatch>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut parser = Parser::new_from_str(raw).peekable();
    let mut out = Vec::new();

    while let Some(doc) = next_node(&mut parser, skip_replace, false, 0)? {
        let YNode::Map(top) = doc else { continue };
        for (k, v) in top {
            if &*k != "matches" {
                continue;
            }
            let YNode::Seq(ms) = v else { continue };
            for item in ms {
                let YNode::Map(mp) = item else { continue };
                let mut pm = ParsedMatch {
                    triggers: Vec::new(),
                    label: None,
                    tags: Vec::new(),
                    replace: ZeroStr::new(String::new()),
                    has_replace: false,
                };
                for (mk, mv) in mp {
                    match (&*mk, mv) {
                        ("trigger", YNode::Str(mut s)) if !s.is_empty() => pm.triggers.push(s.take_string()),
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
                        _ => {}
                    }
                }
                out.push(pm);
            }
        }
    }
    Ok(out)
}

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
