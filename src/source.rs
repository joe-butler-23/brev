use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::catalog::{Catalog, ZeroStr, parse_matches_doc};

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
        h = fnv1a_u64(h, m.ino());
        h = fnv1a_u64(h, m.mtime() as u64);
        h = fnv1a_u64(h, m.mtime_nsec() as u64);
    } else {
        h = fnv1a_u64(h, 0);
    }
    h
}

// --- PTT Prompt Backend (`tag/prompt` via `ptt --format json sql` / `ptt write --apply`) ---

pub struct PttPromptSource {
    pub ptt_bin: PathBuf,
    pub db_path: Option<PathBuf>,
    pub container_id: String,
}

#[derive(Deserialize)]
struct PttRow {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    triggers: Value,
    #[serde(default)]
    replace: Option<String>,
    #[serde(default, rename = "promptTags")]
    prompt_tags: Value,
}

fn parse_json_str_array(v: Value) -> Vec<String> {
    match v {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|x| x.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
            .collect(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('[')
                && let Ok(inner) = serde_json::from_str::<Vec<String>>(trimmed)
            {
                return inner.into_iter().filter(|x| !x.is_empty()).collect();
            }
            if trimmed.is_empty() { Vec::new() } else { vec![trimmed.to_owned()] }
        }
        _ => Vec::new(),
    }
}

pub fn parse_ptt_prompt_rows(raw: &str) -> Result<Vec<SourceRecord>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<PttRow> = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let replace = row.replace.unwrap_or_default();
        if replace.is_empty() {
            continue;
        }
        out.push(SourceRecord {
            id: row.id.filter(|s| !s.is_empty()),
            title: row.title.unwrap_or_default(),
            triggers: parse_json_str_array(row.triggers),
            replace: ZeroStr::new(replace),
            tags: parse_json_str_array(row.prompt_tags),
            editable: true,
            secret: None,
        });
    }
    Ok(out)
}

pub fn extract_written_entity_id(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    fn find_in_obj(obj: &Map<String, Value>) -> Option<String> {
        for key in ["entityId", "entity_id", "id"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Some(s.to_owned());
            }
        }
        for key in ["operations", "results", "items"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(id) = item.as_object().and_then(find_in_obj) {
                        return Some(id);
                    }
                }
            }
        }
        None
    }
    match &v {
        Value::Object(obj) => find_in_obj(obj),
        Value::Array(arr) => arr.iter().find_map(|item| item.as_object().and_then(find_in_obj)),
        _ => None,
    }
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

    pub fn name(&self) -> &'static str {
        "ptt"
    }

    pub fn watch_fingerprint(&self) -> u64 {
        let base = self.db_path.clone().unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".local/share/ptt/ptt.db"))
                .unwrap_or_default()
        });
        let wal = PathBuf::from(format!("{}-wal", base.display()));
        hash_file_meta(hash_file_meta(0xcbf2_9ce4_8422_2325, &base), &wal)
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

    pub fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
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

    pub fn build_upsert_payload(&self, req: &UpsertPrompt) -> String {
        let mut set_obj = Map::new();
        if req.id.is_none() {
            set_obj.insert("is:tag/prompt".into(), json!(0));
            set_obj.insert(format!("in:{}", self.container_id), json!(true));
        }
        let title_val = if req.title.trim().is_empty() {
            req.triggers.first().map(String::as_str).unwrap_or("prompt")
        } else {
            req.title.trim()
        };
        set_obj.insert("title".into(), json!(title_val));
        set_obj.insert("triggers".into(), json!(req.triggers));
        set_obj.insert("replace".into(), json!(req.replace));
        set_obj.insert("promptTags".into(), json!(req.tags));

        let mut op = Map::new();
        op.insert("op".into(), json!("patch"));
        if let Some(id) = &req.id {
            op.insert("entityId".into(), json!(id));
        }
        op.insert("set".into(), Value::Object(set_obj));
        op.insert("unset".into(), json!([]));
        Value::Array(vec![Value::Object(op)]).to_string()
    }

    pub fn upsert(&self, req: &UpsertPrompt) -> Result<String, String> {
        let payload = self.build_upsert_payload(req);
        let verb = if req.id.is_some() { "update" } else { "add" };
        let msg = format!("brev: {verb} prompt {}", req.triggers.first().map(String::as_str).unwrap_or(""));
        let out = self.run_ptt(&["write", "--apply", "-", "--message", &msg], Some(&payload))?;
        Ok(req.id.clone().or_else(|| extract_written_entity_id(&out)).unwrap_or_default())
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        if id.is_empty() {
            return Err("missing PTT entity id".into());
        }
        let payload = json!([{"op": "patch", "entityId": id, "set": {"deleted": true}, "unset": []}]).to_string();
        let _ = self.run_ptt(&["write", "--apply", "-", "--message", &format!("brev: delete prompt {id}")], Some(&payload))?;
        Ok(())
    }
}

// --- Read-Only SOPS Secret File (`/run/secrets/rendered/brev_secrets.yml`, 0 resident RAM, never canonicalized) ---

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
        // Keep the symlink path (`f`) uncanonicalized so NixOS `/run/secrets -> /run/secrets.d/<N>`
        // switches never leave `brev` pointing at an unlinked generation!
        let raw_file = match fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{}: {e}", f.display()));
                return Vec::new();
            }
        };
        let text = ZeroStr::new(raw_file);
        let ms = match parse_matches_doc(&text, true) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: {e}", f.display()));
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
                    secret: Some((f.clone(), u16::try_from(ord).unwrap_or(u16::MAX))),
                }
            })
            .collect()
    }
}

pub fn load_catalog_from(src: &PttPromptSource, secrets: &SopsSecretSource) -> Catalog {
    let mut errors = Vec::new();
    let mut records = src.load(&mut errors);
    records.extend(secrets.load(&mut errors));
    Catalog::from_records(records, errors)
}
