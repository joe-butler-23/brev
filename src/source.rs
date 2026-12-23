use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::catalog::{
    Catalog, ParsedMatch, YNode, ZeroStr, json_escape, match_dir, parse_bool, parse_matches_doc, parse_yaml_node,
};

pub struct SourceRecord {
    pub id: Option<String>,
    pub title: String,
    pub triggers: Vec<String>,
    pub replace: ZeroStr,
    pub tags: Vec<String>,
    pub word: bool,
    pub left_word: bool,
    pub right_word: bool,
    pub propagate_case: bool,
    pub date_vars: Vec<(String, String)>,
    pub editable: bool,
    pub secret: Option<(PathBuf, u16)>,
}

pub struct UpsertPrompt {
    pub id: Option<String>,
    pub title: String,
    pub triggers: Vec<String>,
    pub replace: String,
    pub tags: Vec<String>,
    pub word: bool,
    pub propagate_case: bool,
}

/// Modular prompt storage seam.
/// Swapping the backing store (PTT, YAML, or any future store) implements only these methods.
pub trait PromptSource {
    fn name(&self) -> &'static str;
    fn watch_dirs(&self) -> Vec<PathBuf>;
    fn watch_fingerprint(&self) -> u64;
    fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord>;
    fn upsert(&self, req: &UpsertPrompt) -> Result<String, String>;
    fn delete(&self, id: &str) -> Result<(), String>;
    fn external_edit_target(&self) -> Option<PathBuf> {
        None
    }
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

// --- Backend 1: PTT (`tag/prompt` via `ptt sql` / `ptt write --apply`) ---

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
        let ptt_bin = Self::resolve_ptt_bin().ok_or_else(|| "ptt binary not found in PATH or ~/.local/share/ptt/bin/ptt".to_owned())?;
        let db_path = std::env::var_os("BREV_PTT_DB").filter(|v| !v.is_empty()).map(PathBuf::from);
        let container_id = std::env::var("BREV_PTT_CONTAINER").unwrap_or_else(|_| "note/brev-prompts".into());
        Ok(Self {
            ptt_bin,
            db_path,
            container_id,
        })
    }

    #[allow(dead_code)]
    pub fn with_db(ptt_bin: PathBuf, db_path: PathBuf) -> Self {
        Self {
            ptt_bin,
            db_path: Some(db_path),
            container_id: "note/brev-prompts".into(),
        }
    }

    fn run_ptt(&self, args: &[&str], stdin_data: Option<&str>) -> Result<String, String> {
        let mut cmd = Command::new(&self.ptt_bin);
        cmd.arg("--format").arg("json");
        cmd.args(args);
        if let Some(db) = &self.db_path {
            cmd.arg("--db").arg(db);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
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
            let msg = if !err_txt.trim().is_empty() {
                err_txt.trim().to_owned()
            } else {
                out_txt.trim().to_owned()
            };
            return Err(msg);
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
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_owned()]
            }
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
        let mut word = false;
        let mut propagate_case = false;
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
                ("word", YNode::Str(s)) => word = parse_bool(&s),
                ("propagateCase", YNode::Str(s)) => propagate_case = parse_bool(&s),
                _ => {}
            }
        }
        if replace.is_empty() {
            continue;
        }
        out.push(SourceRecord {
            id,
            title,
            triggers,
            replace,
            tags,
            word,
            left_word: word,
            right_word: word,
            propagate_case,
            date_vars: Vec::new(),
            editable: true,
            secret: None,
        });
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
    if let Ok(Some(node)) = parse_yaml_node(raw) {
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
            YNode::Map(mp) => return find_id(mp),
            YNode::Seq(seq) => {
                for item in seq {
                    if let YNode::Map(mp) = item
                        && let Some(id) = find_id(mp)
                    {
                        return Some(id);
                    }
                }
            }
            _ => {}
        }
    }
    None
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
        let h = hash_file_meta(0xcbf2_9ce4_8422_2325, &base);
        hash_file_meta(h, &wal)
    }

    fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
        const SQL: &str = "SELECT id, title, triggers, replace, promptTags, word, propagateCase FROM prompt ORDER BY id";
        let raw = match self.run_ptt(&["sql", SQL], None) {
            Ok(s) => s,
            Err(e) if e.contains("no such table: prompt") => {
                errors.push("PTT schema 'tag/prompt' not declared yet (create tag/prompt in PTT)".into());
                return Vec::new();
            }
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
        payload.push_str(",\"word\":");
        payload.push_str(if req.word { "true" } else { "false" });
        payload.push_str(",\"propagateCase\":");
        payload.push_str(if req.propagate_case { "true" } else { "false" });
        payload.push_str("},\"unset\":[]}]");

        let msg = if req.id.is_some() {
            format!("brev: update prompt {}", req.triggers.first().map(String::as_str).unwrap_or(""))
        } else {
            format!("brev: add prompt {}", req.triggers.first().map(String::as_str).unwrap_or(""))
        };
        let out = self.run_ptt(&["write", "--apply", "-", "--message", &msg], Some(&payload))?;
        Ok(req
            .id
            .clone()
            .or_else(|| extract_written_entity_id(&out))
            .unwrap_or_default())
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        if id.is_empty() {
            return Err("missing PTT entity id".into());
        }
        let mut payload = String::with_capacity(id.len() + 80);
        payload.push_str("[{\"op\":\"patch\",\"entityId\":");
        json_escape(id, &mut payload);
        payload.push_str(",\"set\":{\"deleted\":true},\"unset\":[]}]");
        let msg = format!("brev: delete prompt {id}");
        let _ = self.run_ptt(&["write", "--apply", "-", "--message", &msg], Some(&payload))?;
        Ok(())
    }
}

// --- Backend 2: Swappable YAML Directory (`~/.config/brev/prompts.yml` or legacy `user.yml`) ---

pub struct YamlPromptSource {
    pub dir: PathBuf,
}

impl YamlPromptSource {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn from_env() -> Self {
        Self::new(match_dir())
    }

    fn primary_file(&self) -> PathBuf {
        let user_yml = self.dir.join("user.yml");
        let prompts_yml = self.dir.join("prompts.yml");
        if prompts_yml.is_file() {
            prompts_yml
        } else if user_yml.is_file() || self.dir.file_name().and_then(|n| n.to_str()) == Some("match") {
            user_yml
        } else {
            prompts_yml
        }
    }

    fn load_editable_strict(&self, file: &Path) -> Result<Vec<ParsedMatch>, String> {
        if !file.is_file() {
            return Ok(Vec::new());
        }
        let s = ZeroStr::new(fs::read_to_string(file).map_err(|e| e.to_string())?);
        parse_matches_doc(&s, false, true)
    }

    fn write_editable_atomic(&self, file: &Path, matches: &[ParsedMatch]) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        if matches.is_empty() {
            let _ = fs::remove_file(file);
            return Ok(());
        }
        let mut yml = String::from("matches:\n");
        for m in matches {
            yml.push_str("  - triggers: [");
            for (ti, t) in m.triggers.iter().enumerate() {
                if ti > 0 {
                    yml.push_str(", ");
                }
                json_escape(t, &mut yml);
            }
            yml.push_str("]\n");
            if let Some(lbl) = &m.label
                && !lbl.trim().is_empty()
            {
                yml.push_str("    label: ");
                json_escape(lbl.trim(), &mut yml);
                yml.push('\n');
            }
            if !m.tags.is_empty() {
                yml.push_str("    tags: [");
                for (ti, t) in m.tags.iter().enumerate() {
                    if ti > 0 {
                        yml.push_str(", ");
                    }
                    json_escape(t, &mut yml);
                }
                yml.push_str("]\n");
            }
            if m.left_word && m.right_word {
                yml.push_str("    word: true\n");
            } else {
                if m.left_word {
                    yml.push_str("    left_word: true\n");
                }
                if m.right_word {
                    yml.push_str("    right_word: true\n");
                }
            }
            if m.propagate_case {
                yml.push_str("    propagate_case: true\n");
            }
            yml.push_str("    replace: ");
            json_escape(&m.replace, &mut yml);
            yml.push('\n');
            if !m.date_vars.is_empty() {
                yml.push_str("    vars: [");
                for (vi, (vn, vf)) in m.date_vars.iter().enumerate() {
                    if vi > 0 {
                        yml.push_str(", ");
                    }
                    yml.push_str("{name: ");
                    json_escape(vn, &mut yml);
                    yml.push_str(", type: \"date\", params: {format: ");
                    json_escape(vf, &mut yml);
                    yml.push_str("}}");
                }
                yml.push_str("]\n");
            }
        }

        let fname = file.file_name().and_then(|n| n.to_str()).unwrap_or("prompts.yml");
        let tmp = self.dir.join(format!(".{fname}.{}", std::process::id()));
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        if let Err(e) = f.write_all(yml.as_bytes()).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        drop(f);
        if let Err(e) = fs::rename(&tmp, file) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    }

    pub fn delete_by_trigger(&self, primary_trig: &str) -> Result<bool, String> {
        let file = self.primary_file();
        let mut ms = self.load_editable_strict(&file)?;
        let before = ms.len();
        ms.retain(|m| !m.triggers.iter().any(|t| t == primary_trig));
        if ms.len() == before {
            return Ok(false);
        }
        self.write_editable_atomic(&file, &ms)?;
        Ok(true)
    }
}

fn is_secret_path(ns: &str, real: &Path) -> bool {
    ns.contains("secret") || real.to_string_lossy().contains("/run/secrets")
}

impl PromptSource for YamlPromptSource {
    fn name(&self) -> &'static str {
        "yaml"
    }

    fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut stack = vec![self.dir.clone()];
        let mut visited = HashSet::new();
        while let Some(d) = stack.pop() {
            #[cfg(unix)]
            if let Ok(m) = fs::metadata(&d) {
                use std::os::unix::fs::MetadataExt;
                if !m.is_dir() || !visited.insert((m.dev(), m.ino())) {
                    continue;
                }
            }
            dirs.push(d.clone());
            if let Ok(rd) = fs::read_dir(&d) {
                for ent in rd.flatten() {
                    if ent.path().is_dir() {
                        stack.push(ent.path());
                    }
                }
            }
        }
        if dirs.is_empty() {
            dirs.push(self.dir.clone());
        }
        dirs
    }

    fn watch_fingerprint(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for d in self.watch_dirs() {
            if let Ok(rd) = fs::read_dir(&d) {
                let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if let Some(ns) = p.file_name().and_then(|n| n.to_str())
                        && !ns.starts_with('.')
                        && (ns.ends_with(".yml") || ns.ends_with(".yaml"))
                    {
                        h = hash_file_meta(h, &p);
                    }
                }
            }
        }
        h
    }

    fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
        let mut records = Vec::new();
        let mut stack = vec![self.dir.clone()];
        let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
        let editable_name = self
            .primary_file()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("prompts.yml")
            .to_owned();

        while let Some(d) = stack.pop() {
            #[cfg(unix)]
            if let Ok(dm) = fs::metadata(&d) {
                use std::os::unix::fs::MetadataExt;
                if !visited_dirs.insert((dm.dev(), dm.ino())) {
                    continue;
                }
            }
            let Ok(rd) = fs::read_dir(&d) else { continue };
            let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            paths.sort();
            for path in paths {
                let Some(ns) = path.file_name().and_then(|n| n.to_str()) else { continue };
                if ns.starts_with('.') || ns.starts_with('_') {
                    continue;
                }
                let Ok(meta) = fs::metadata(&path) else { continue };
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !ns.ends_with(".yml") && !ns.ends_with(".yaml") {
                    continue;
                }
                let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if is_secret_path(ns, &real) {
                    continue;
                }
                let is_editable = ns == editable_name || ns == "prompts.yml" || ns == "user.yml";
                let raw_file = match fs::read_to_string(&real) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("{ns}: {e}");
                        eprintln!("brev: {msg}");
                        errors.push(msg);
                        continue;
                    }
                };
                let text = ZeroStr::new(raw_file);
                let ms = match parse_matches_doc(&text, false, false) {
                    Ok(m) => m,
                    Err(e) => {
                        let msg = format!("{ns}: {e}");
                        eprintln!("brev: YAML error in {}: {e}", path.display());
                        errors.push(msg);
                        continue;
                    }
                };
                for (ord, m) in ms.into_iter().enumerate() {
                    if !m.has_replace || m.replace.is_empty() {
                        continue;
                    }
                    records.push(SourceRecord {
                        id: is_editable.then(|| format!("yaml:{ns}:{ord}")),
                        title: m.label.unwrap_or_default(),
                        triggers: m.triggers,
                        replace: m.replace,
                        tags: m.tags,
                        word: m.left_word && m.right_word,
                        left_word: m.left_word,
                        right_word: m.right_word,
                        propagate_case: m.propagate_case,
                        date_vars: m.date_vars,
                        editable: is_editable,
                        secret: None,
                    });
                }
            }
        }
        records
    }

    fn upsert(&self, req: &UpsertPrompt) -> Result<String, String> {
        let (target_file, edit_idx) = if let Some(id) = &req.id
            && let Some(rest) = id.strip_prefix("yaml:")
            && let Some((fname, ord_s)) = rest.rsplit_once(':')
            && let Ok(idx) = ord_s.parse::<usize>()
        {
            (self.dir.join(fname), Some(idx))
        } else {
            (self.primary_file(), None)
        };

        let mut ms = self.load_editable_strict(&target_file)?;
        let item = ParsedMatch {
            triggers: req.triggers.clone(),
            label: (!req.title.trim().is_empty()).then(|| req.title.trim().to_owned()),
            tags: req.tags.clone(),
            replace: ZeroStr::new(req.replace.clone()),
            has_replace: true,
            left_word: req.word,
            right_word: req.word,
            propagate_case: req.propagate_case,
            date_vars: Vec::new(),
        };
        let new_idx = if let Some(idx) = edit_idx
            && idx < ms.len()
        {
            ms[idx] = item;
            idx
        } else {
            ms.push(item);
            ms.len() - 1
        };
        self.write_editable_atomic(&target_file, &ms)?;
        let fname = target_file.file_name().and_then(|n| n.to_str()).unwrap_or("prompts.yml");
        Ok(format!("yaml:{fname}:{new_idx}"))
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        let Some(rest) = id.strip_prefix("yaml:") else {
            return Err("invalid YAML prompt id".into());
        };
        let Some((fname, ord_s)) = rest.rsplit_once(':') else {
            return Err("invalid YAML prompt id".into());
        };
        let idx: usize = ord_s.parse().map_err(|_| "invalid YAML prompt ordinal".to_owned())?;
        let target_file = self.dir.join(fname);
        let mut ms = self.load_editable_strict(&target_file)?;
        if idx >= ms.len() {
            return Err("prompt no longer exists".into());
        }
        ms.remove(idx);
        self.write_editable_atomic(&target_file, &ms)
    }

    fn external_edit_target(&self) -> Option<PathBuf> {
        Some(self.primary_file())
    }
}

// --- Orthogonal Read-Only SOPS Secret Source (`0` resident RAM, never enters PTT) ---

pub struct SopsSecretSource {
    pub files: Vec<PathBuf>,
    pub scan_dir: Option<PathBuf>,
}

impl SopsSecretSource {
    pub fn from_env(scan_dir: Option<PathBuf>) -> Self {
        let mut files = Vec::new();
        match std::env::var("BREV_SECRETS_FILE") {
            Ok(v) if v.is_empty() => {}
            Ok(v) => files.push(PathBuf::from(v)),
            Err(_) => {
                if scan_dir.is_none() {
                    files.push(PathBuf::from("/run/secrets/rendered/brev_secrets.yml"));
                }
            }
        }
        Self { files, scan_dir }
    }

    pub fn from_dir(dir: &Path) -> Self {
        Self {
            files: Vec::new(),
            scan_dir: Some(dir.to_path_buf()),
        }
    }

    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for f in &self.files {
            if let Some(p) = f.parent() {
                if let Some(gp) = p.parent() {
                    out.push(gp.to_path_buf());
                }
                out.push(p.to_path_buf());
            }
        }
        if out.is_empty() && self.scan_dir.is_none() {
            out.push(PathBuf::from("/run/secrets"));
            out.push(PathBuf::from("/run/secrets/rendered"));
        }
        out
    }

    pub fn watch_fingerprint(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for f in &self.files {
            h = hash_file_meta(h, f);
        }
        if let Some(dir) = &self.scan_dir
            && let Ok(rd) = fs::read_dir(dir)
        {
            let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                if let Some(ns) = p.file_name().and_then(|n| n.to_str())
                    && (ns.ends_with(".yml") || ns.ends_with(".yaml"))
                {
                    let real = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    if is_secret_path(ns, &real) {
                        h = hash_file_meta(h, &real);
                    }
                }
            }
        }
        h
    }

    pub fn load(&self, errors: &mut Vec<String>) -> Vec<SourceRecord> {
        let mut paths = Vec::new();
        for f in &self.files {
            if f.exists() {
                paths.push(f.clone());
            }
        }
        if let Some(dir) = &self.scan_dir {
            let mut stack = vec![dir.clone()];
            let mut visited = HashSet::new();
            while let Some(d) = stack.pop() {
                #[cfg(unix)]
                if let Ok(dm) = fs::metadata(&d) {
                    use std::os::unix::fs::MetadataExt;
                    if !visited.insert((dm.dev(), dm.ino())) {
                        continue;
                    }
                }
                let Ok(rd) = fs::read_dir(&d) else { continue };
                let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                entries.sort();
                for path in entries {
                    let Some(ns) = path.file_name().and_then(|n| n.to_str()) else { continue };
                    if ns.starts_with('.') || ns.starts_with('_') {
                        continue;
                    }
                    let Ok(meta) = fs::metadata(&path) else { continue };
                    if meta.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !ns.ends_with(".yml") && !ns.ends_with(".yaml") {
                        continue;
                    }
                    let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if is_secret_path(ns, &real) {
                        paths.push(real);
                    }
                }
            }
        }

        let mut seen_real = HashSet::new();
        let mut out = Vec::new();
        for path in paths {
            let real = fs::canonicalize(&path).unwrap_or(path);
            if !seen_real.insert(real.clone()) {
                continue;
            }
            let raw_file = match fs::read_to_string(&real) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(format!("{}: {e}", real.display()));
                    continue;
                }
            };
            let text = ZeroStr::new(raw_file);
            let ms = match parse_matches_doc(&text, true, false) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(format!("{}: {e}", real.display()));
                    continue;
                }
            };
            for (ord, mut m) in ms.into_iter().enumerate() {
                if !m.has_replace {
                    continue;
                }
                if !m.tags.iter().any(|t| t.eq_ignore_ascii_case("secret")) {
                    m.tags.push("secret".into());
                }
                out.push(SourceRecord {
                    id: None,
                    title: m.label.unwrap_or_default(),
                    triggers: m.triggers,
                    replace: ZeroStr::new(String::new()),
                    tags: m.tags,
                    word: m.left_word && m.right_word,
                    left_word: m.left_word,
                    right_word: m.right_word,
                    propagate_case: m.propagate_case,
                    date_vars: m.date_vars,
                    editable: false,
                    secret: Some((real.clone(), u16::try_from(ord).unwrap_or(u16::MAX))),
                });
            }
        }
        out
    }
}

pub fn select_prompt_source() -> (Box<dyn PromptSource>, SopsSecretSource) {
    let explicit = std::env::var("BREV_SOURCE").ok().map(|s| s.to_ascii_lowercase());
    let has_yaml_env = std::env::var_os("BREV_YAML_DIR").is_some();

    let use_yaml = match explicit.as_deref() {
        Some("yaml") => true,
        Some("ptt") => false,
        _ => has_yaml_env || PttPromptSource::resolve_ptt_bin().is_none(),
    };

    if use_yaml {
        let src = YamlPromptSource::from_env();
        let secrets = SopsSecretSource::from_env(Some(src.dir.clone()));
        (Box::new(src), secrets)
    } else {
        match PttPromptSource::from_env() {
            Ok(src) => (Box::new(src), SopsSecretSource::from_env(None)),
            Err(_) => {
                let src = YamlPromptSource::from_env();
                let secrets = SopsSecretSource::from_env(Some(src.dir.clone()));
                (Box::new(src), secrets)
            }
        }
    }
}

pub fn load_catalog_from(src: &dyn PromptSource, secrets: &SopsSecretSource) -> Catalog {
    let mut errors = Vec::new();
    let mut records = src.load(&mut errors);
    records.extend(secrets.load(&mut errors));
    Catalog::from_records(records, errors)
}
