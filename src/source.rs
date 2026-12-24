use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::catalog::{Catalog, YNode, ZeroStr, json_escape, parse_matches_doc, parse_yaml_node};

pub struct SourceRecord {
    pub id: Option<String>,
    pub title: String,
    pub triggers: Vec<String>,
    pub replace: ZeroStr,
    pub tags: Vec<String>,
    pub editable: bool,
    pub secret: Option<(PathBuf, u16)>,
}

pub struct UpsertPrompt {
    pub id: Option<String>,
    pub title: String,
    pub triggers: Vec<String>,
    pub replace: String,
    pub tags: Vec<String>,
}

/// Modular prompt storage seam (live implementation: `PttPromptSource`).
pub trait PromptSource {
    fn name(&self) -> &'static str;
    fn watch_dirs(&self) -> Vec<PathBuf>;
    fn watch_fingerprint(&self) -> u64;
    fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord>;
    fn upsert(&self, req: &UpsertPrompt) -> Result<String, String>;
    fn delete(&self, id: &str) -> Result<(), String>;
}

fn fnv1a_u64(mut h: u64, v: u64) -> u64 {
    for b in v.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

fn hash_file_meta(mut h: u64, path: &Path) -> u64 {
    if let Ok(m) = fs::metadata(path) {
        h = fnv1a_u64(h, m.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            h = fnv1a_u64(h, m.ino());
            h = fnv1a_u64(h, m.mtime() as u64);
            h = fnv1a_u64(h, m.mtime_nsec() as u64);
        }
    } else {
        h = fnv1a_u64(h, 0);
    }
    h
}

// --- PTT Prompt Backend (`tag/prompt` via `ptt sql` / `ptt write --apply`) ---

pub struct PttPromptSource {
    pub ptt_bin: PathBuf,
    pub db_path: Option<PathBuf>,
    pub container_id: String,
}

impl PttPromptSource {
    pub fn resolve_ptt_bin() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("BREV_PTT_BIN") {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let local = PathBuf::from(home).join(".local/share/ptt/bin/ptt");
            if local.is_file() {
                return Some(local);
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let cand = dir.join("ptt");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }

    pub fn from_env() -> Result<Self, String> {
        let ptt_bin =
            Self::resolve_ptt_bin().ok_or_else(|| "ptt binary not found in PATH or ~/.local/share/ptt/bin/ptt".to_owned())?;
        let db_path = std::env::var_os("BREV_PTT_DB").filter(|v| !v.is_empty()).map(PathBuf::from);
        let container_id = std::env::var("BREV_PTT_CONTAINER").unwrap_or_else(|_| "note/brev-prompts".into());
        Ok(Self { ptt_bin, db_path, container_id })
    }

    fn run_ptt(&self, args: &[&str], stdin_data: Option<&str>) -> Result<String, String> {
        let mut cmd = Command::new(&self.ptt_bin);
        cmd.arg("--format").arg("json").args(args);
        if let Some(db) = &self.db_path {
            cmd.arg("--db").arg(db);
        }
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = cmd.spawn().map_err(|e| format!("failed to spawn ptt: {e}"))?;
        if let Some(data) = stdin_data
            && let Some(mut sin) = child.stdin.take()
        {
            sin.write_all(data.as_bytes()).map_err(|e| format!("ptt stdin write failed: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("ptt wait failed: {e}"))?;
        if !out.status.success() {
            let err_txt = String::from_utf8_lossy(&out.stderr);
            let out_txt = String::from_utf8_lossy(&out.stdout);
            return Err(if !err_txt.trim().is_empty() {
                err_txt.trim().to_owned()
            } else {
                out_txt.trim().to_owned()
            });
        }
        String::from_utf8(out.stdout).map_err(|e| format!("ptt emitted invalid UTF-8: {e}"))
    }
}

fn parse_str_array(node: YNode) -> Vec<String> {
    match node {
        YNode::Seq(items) => items
            .into_iter()
            .filter_map(|n| match n {
                YNode::Str(mut s) => {
                    let v = s.take_string();
                    (!v.is_empty()).then_some(v)
                }
                _ => None,
            })
            .collect(),
        YNode::Str(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('[')
                && let Ok(Some(inner)) = parse_yaml_node(trimmed)
            {
                return parse_str_array(inner);
            }
            if trimmed.is_empty() { Vec::new() } else { vec![trimmed.to_owned()] }
        }
        _ => Vec::new(),
    }
}

pub fn parse_ptt_prompt_rows(raw: &str) -> Result<Vec<SourceRecord>, String> {
    let Some(YNode::Seq(rows)) = parse_yaml_node(raw)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let YNode::Map(cols) = row else { continue };
        let mut id: Option<String> = None;
        let mut title = String::new();
        let mut triggers = Vec::new();
        let mut replace = ZeroStr::new(String::new());
        let mut tags = Vec::new();
        for (k, v) in cols {
            match (&*k, v) {
                ("id", YNode::Str(mut s)) => {
                    let v = s.take_string();
                    if !v.is_empty() {
                        id = Some(v);
                    }
                }
                ("title", YNode::Str(mut s)) => title = s.take_string(),
                ("triggers", v) => triggers = parse_str_array(v),
                ("replace", YNode::Str(s)) => replace = s,
                ("promptTags", v) => tags = parse_str_array(v),
                _ => {}
            }
        }
        if replace.is_empty() {
            continue;
        }
        out.push(SourceRecord { id, title, triggers, replace, tags, editable: true, secret: None });
    }
    Ok(out)
}

fn format_json_str_array(items: &[String], out: &mut String) {
    out.push('[');
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_escape(it, out);
    }
    out.push(']');
}

pub fn extract_written_entity_id(raw: &str) -> Option<String> {
    let Ok(Some(node)) = parse_yaml_node(raw) else { return None };
    let find_id = |pairs: Vec<(ZeroStr, YNode)>| -> Option<String> {
        for (k, v) in pairs {
            match (&*k, v) {
                ("entityId" | "entity_id" | "id", YNode::Str(mut s)) => {
                    let id = s.take_string();
                    if !id.is_empty() {
                        return Some(id);
                    }
                }
                ("operations" | "results" | "items", YNode::Seq(seq)) => {
                    for item in seq {
                        if let YNode::Map(mp) = item {
                            for (ik, iv) in mp {
                                if (&*ik == "entityId" || &*ik == "entity_id")
                                    && let YNode::Str(mut s) = iv
                                {
                                    let id = s.take_string();
                                    if !id.is_empty() {
                                        return Some(id);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        None
    };
    match node {
        YNode::Map(mp) => find_id(mp),
        YNode::Seq(seq) => seq.into_iter().find_map(|item| match item {
            YNode::Map(mp) => find_id(mp),
            _ => None,
        }),
        _ => None,
    }
}

impl PromptSource for PttPromptSource {
    fn name(&self) -> &'static str {
        "ptt"
    }

    fn watch_dirs(&self) -> Vec<PathBuf> {
        if let Some(db) = &self.db_path
            && let Some(parent) = db.parent()
        {
            return vec![parent.to_path_buf()];
        }
        std::env::var_os("HOME")
            .map(|h| vec![PathBuf::from(h).join(".local/share/ptt")])
            .unwrap_or_default()
    }

    fn watch_fingerprint(&self) -> u64 {
        let base = self.db_path.clone().unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".local/share/ptt/ptt.db"))
                .unwrap_or_default()
        });
        let wal = PathBuf::from(format!("{}-wal", base.display()));
        hash_file_meta(hash_file_meta(0xcbf2_9ce4_8422_2325, &base), &wal)
    }

    fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
        const SQL: &str = "SELECT id, title, triggers, replace, promptTags FROM prompt ORDER BY id";
        let raw = match self.run_ptt(&["sql", SQL], None) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("ptt sql: {e}"));
                return Vec::new();
            }
        };
        match parse_ptt_prompt_rows(&raw) {
            Ok(rows) => rows,
            Err(e) => {
                errors.push(format!("ptt sql parse: {e}"));
                Vec::new()
            }
        }
    }

    fn upsert(&self, req: &UpsertPrompt) -> Result<String, String> {
        let mut payload = String::with_capacity(req.replace.len() + 256);
        payload.push_str("[{\"op\":\"patch\",");
        if let Some(id) = &req.id {
            payload.push_str("\"entityId\":");
            json_escape(id, &mut payload);
            payload.push(',');
        }
        payload.push_str("\"set\":{");
        if req.id.is_none() {
            payload.push_str("\"is:tag/prompt\":0,\"in:");
            payload.push_str(&self.container_id);
            payload.push_str("\":true,");
        }
        let title_val = if req.title.trim().is_empty() {
            req.triggers.first().map(String::as_str).unwrap_or("prompt")
        } else {
            req.title.trim()
        };
        payload.push_str("\"title\":");
        json_escape(title_val, &mut payload);
        payload.push_str(",\"triggers\":");
        format_json_str_array(&req.triggers, &mut payload);
        payload.push_str(",\"replace\":");
        json_escape(&req.replace, &mut payload);
        payload.push_str(",\"promptTags\":");
        format_json_str_array(&req.tags, &mut payload);
        payload.push_str("},\"unset\":[]}]");

        let verb = if req.id.is_some() { "update" } else { "add" };
        let msg = format!("brev: {verb} prompt {}", req.triggers.first().map(String::as_str).unwrap_or(""));
        let out = self.run_ptt(&["write", "--apply", "-", "--message", &msg], Some(&payload))?;
        Ok(req.id.clone().or_else(|| extract_written_entity_id(&out)).unwrap_or_default())
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        if id.is_empty() {
            return Err("missing PTT entity id".into());
        }
        let mut payload = String::with_capacity(id.len() + 80);
        payload.push_str("[{\"op\":\"patch\",\"entityId\":");
        json_escape(id, &mut payload);
        payload.push_str(",\"set\":{\"deleted\":true},\"unset\":[]}]");
        let _ = self.run_ptt(&["write", "--apply", "-", "--message", &format!("brev: delete prompt {id}")], Some(&payload))?;
        Ok(())
    }
}

// --- Read-Only SOPS Secret File (`/run/secrets/rendered/brev_secrets.yml`, 0 resident RAM, never in PTT) ---

pub struct SopsSecretSource {
    pub file: Option<PathBuf>,
}

impl SopsSecretSource {
    pub fn from_env() -> Self {
        let file = match std::env::var("BREV_SECRETS_FILE") {
            Ok(v) if v.is_empty() => None,
            Ok(v) => Some(PathBuf::from(v)),
            Err(_) => Some(PathBuf::from("/run/secrets/rendered/brev_secrets.yml")),
        };
        Self { file }
    }

    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let Some(f) = &self.file else { return Vec::new() };
        let mut out = Vec::new();
        if let Some(p) = f.parent() {
            if let Some(gp) = p.parent() {
                out.push(gp.to_path_buf());
            }
            out.push(p.to_path_buf());
        }
        out
    }

    pub fn watch_fingerprint(&self) -> u64 {
        self.file
            .as_deref()
            .map_or(0xcbf2_9ce4_8422_2325, |f| hash_file_meta(0xcbf2_9ce4_8422_2325, f))
    }

    pub fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
        let Some(f) = &self.file else { return Vec::new() };
        if !f.exists() {
            return Vec::new();
        }
        let real = fs::canonicalize(f).unwrap_or_else(|_| f.clone());
        let raw_file = match fs::read_to_string(&real) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{}: {e}", real.display()));
                return Vec::new();
            }
        };
        let text = ZeroStr::new(raw_file);
        let ms = match parse_matches_doc(&text, true) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: {e}", real.display()));
                return Vec::new();
            }
        };
        ms.into_iter()
            .enumerate()
            .filter(|(_, m)| m.has_replace)
            .map(|(ord, mut m)| {
                if !m.tags.iter().any(|t| t.eq_ignore_ascii_case("secret")) {
                    m.tags.push("secret".into());
                }
                SourceRecord {
                    id: None,
                    title: m.label.unwrap_or_default(),
                    triggers: m.triggers,
                    replace: ZeroStr::new(String::new()),
                    tags: m.tags,
                    editable: false,
                    secret: Some((real.clone(), u16::try_from(ord).unwrap_or(u16::MAX))),
                }
            })
            .collect()
    }
}

pub fn load_catalog_from(src: &dyn PromptSource, secrets: &SopsSecretSource) -> Catalog {
    let mut errors = Vec::new();
    let mut records = src.load(&mut errors);
    records.extend(secrets.load(&mut errors));
    Catalog::from_records(records, errors)
}
