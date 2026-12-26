//! Human confirmation is a local-only operation. This module prepares immutable deltas;
//! admission, receipts, publication and compensation belong to the common executor.
use crate::{
    config::Config,
    db, files,
    model::{Error, Result},
    record_store::{DocId, PersonKey, RecordDelta, RecordKey},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

pub const DEFAULT_SCAN_DIR: &str = "pikpak";

pub fn now_utc() -> Result<String> {
    let conn = rusqlite::Connection::open_in_memory()?;
    Ok(conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
        r.get::<_, String>(0)
    })?)
}

pub fn is_reserved_scan_subdir(rel: &str) -> bool {
    rel == "pikpak/creators"
        || rel.starts_with("pikpak/creators/")
        || rel == "pikpak/channels"
        || rel.starts_with("pikpak/channels/")
        || rel.split('/').any(|part| part == ".face-cleanup-staging")
}

pub fn normalize_scan_dir_entry(config: &Config, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(Error::new(400, "invalid_request", "扫描目录不能为空"));
    }
    let normalized = trimmed.replace('\\', "/");
    let media_str = config.media.to_string_lossy().trim_end_matches('/').to_owned();
    let stripped_trailing = normalized.trim_end_matches('/');
    if !media_str.is_empty() && stripped_trailing == media_str {
        return Err(Error::new(
            400,
            "invalid_request",
            "不能直接选择媒体根目录，请选择具体子目录",
        ));
    }
    let rel = if !media_str.is_empty()
        && let Some(rest) = stripped_trailing.strip_prefix(&format!("{media_str}/"))
    {
        rest
    } else {
        stripped_trailing.trim_start_matches('/')
    };
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return Err(Error::new(400, "invalid_request", "扫描目录路径格式无效"));
    }
    let clean = parts.join("/");
    if is_reserved_scan_subdir(&clean) {
        return Err(Error::new(
            400,
            "invalid_request",
            "系统保留目录不能作为扫描目录",
        ));
    }
    Ok(clean)
}

pub fn read_scan_dirs_from_conn(config: &Config, conn: &rusqlite::Connection) -> Vec<String> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key='scan_dirs'", [], |r| r.get(0))
        .ok();
    let mut dirs = Vec::new();
    if let Some(json_str) = raw
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&json_str)
    {
        for item in items {
            if let Some(s) = item.as_str()
                && let Ok(norm) = normalize_scan_dir_entry(config, s)
                && !dirs.contains(&norm)
            {
                dirs.push(norm);
            }
        }
    }
    if dirs.is_empty() {
        dirs.push(DEFAULT_SCAN_DIR.to_owned());
    }
    dirs
}

#[cfg(test)]
thread_local! {
    static READ_SCAN_DIRS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_read_scan_dirs_calls() {
    READ_SCAN_DIRS_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn read_scan_dirs_calls() -> usize {
    READ_SCAN_DIRS_CALLS.with(|c| c.get())
}

pub fn read_scan_dirs(config: &Config) -> Vec<String> {
    #[cfg(test)]
    READ_SCAN_DIRS_CALLS.with(|c| c.set(c.get() + 1));
    let db_path = config.base.join("processing/processing.db");
    if db_path.exists()
        && let Ok(conn) = db::open_readonly(&db_path)
    {
        return read_scan_dirs_from_conn(config, &conn);
    }
    vec![DEFAULT_SCAN_DIR.to_owned()]
}

pub fn allowed_scan_roots_from_conn(config: &Config, conn: &rusqlite::Connection) -> Vec<PathBuf> {
    read_scan_dirs_from_conn(config, conn)
        .into_iter()
        .map(|rel| config.media.join(rel))
        .collect()
}

pub fn allowed_scan_roots_for_dirs(config: &Config, scan_dirs: &[String]) -> Vec<PathBuf> {
    scan_dirs.iter().map(|rel| config.media.join(rel)).collect()
}

pub fn allowed_scan_roots(config: &Config) -> Vec<PathBuf> {
    let scan_dirs = read_scan_dirs(config);
    allowed_scan_roots_for_dirs(config, &scan_dirs)
}

pub fn path_in_scan_dirs_with_roots(config: &Config, path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
        && !path.starts_with(config.creators())
        && !path.starts_with(config.channels())
        && !path.starts_with(config.media.join("pikpak/.face-cleanup-staging"))
        && !path
            .components()
            .any(|c| c.as_os_str() == ".face-cleanup-staging")
}

pub fn path_in_scan_dirs(config: &Config, path: &Path) -> bool {
    let roots = allowed_scan_roots(config);
    path_in_scan_dirs_with_roots(config, path, &roots)
}

pub fn list_available_media_dirs(config: &Config) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    if let Ok(read_dir) = fs::read_dir(&config.media) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            if seen.insert(name_str.to_owned()) {
                entries.push(json!({
                    "path": name_str,
                    "full_path": entry.path().to_string_lossy(),
                    "label": name_str,
                    "exists": true,
                }));
            }
        }
    }
    let pikpak_dir = config.media.join(DEFAULT_SCAN_DIR);
    if let Ok(read_dir) = fs::read_dir(&pikpak_dir) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') || name_str == "creators" || name_str == "channels" {
                continue;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let rel = format!("{DEFAULT_SCAN_DIR}/{name_str}");
            if seen.insert(rel.clone()) {
                entries.push(json!({
                    "path": rel,
                    "full_path": entry.path().to_string_lossy(),
                    "label": rel,
                    "exists": true,
                }));
            }
        }
    }
    entries.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });
    Ok(entries)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Prepared {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub record_deltas: Vec<RecordDelta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub jobs: Vec<Value>,
    pub job_updates: Vec<Value>,
    pub settings_before: Vec<Value>,
    pub settings_after: Vec<Value>,
    pub guards: Value,
    pub result: Value,
    pub optional_rule: Option<Value>,
    pub optional_restore: Option<Value>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static HISTORY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn read(config: &Config, name: &str, fallback: Value) -> Result<(Option<String>, Value)> {
    #[cfg(test)]
    if name == "archive-history.json" {
        HISTORY_READS.set(HISTORY_READS.get() + 1);
    }
    let path = config.base.join(name);
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(Error::conflict("元数据不能是符号链接").at(path.display().to_string()));
    }
    let raw = files::read_optional(&path)?;
    let value = raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(fallback.clone());
    if value.is_array() != fallback.is_array() || value.is_object() != fallback.is_object() {
        return Err(
            Error::new(503, "metadata_contract", "元数据格式不符").at(path.display().to_string())
        );
    }
    Ok((raw, value))
}
pub fn vids(value: &Value) -> Result<Vec<String>> {
    let rows = value
        .as_array()
        .ok_or_else(|| Error::new(400, "invalid_request", "请选择要处理的视频"))?;
    if rows.is_empty() || rows.len() > 5000 {
        return Err(Error::new(
            400,
            "invalid_request",
            "请选择 1 至 5000 个视频",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut out = vec![];
    for row in rows {
        let id = row
            .as_str()
            .filter(|v| !v.is_empty() && !v.contains('\0'))
            .ok_or_else(|| Error::new(400, "invalid_request", "视频编号无效"))?;
        if seen.insert(id) {
            out.push(id.to_owned())
        }
    }
    Ok(out)
}
pub fn creator(config: &Config, value: &Value) -> Result<String> {
    creator_with_aliases(value, &read(config, "person-renames.json", json!({}))?.1)
}
pub fn creator_with_aliases(value: &Value, aliases: &Value) -> Result<String> {
    let name = value
        .as_str()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.chars().count() <= 120
                && !s.chars().any(|c| c == '/' || c == '\\' || c < ' ')
                && !matches!(*s, "." | "..")
        })
        .ok_or_else(|| {
            Error::new(
                400,
                "invalid_request",
                "请输入有效人物名，不能包含路径分隔符",
            )
        })?;
    let mut name = name.to_owned();
    let mut seen = BTreeSet::new();
    while let Some(next) = aliases[&name].as_str() {
        if !seen.insert(name.clone()) {
            return Err(Error::conflict("人物别名包含循环"));
        }
        name = next.into()
    }
    files::validate_name(&name)?;
    Ok(name)
}
pub fn sources(config: &Config) -> Result<BTreeMap<String, String>> {
    let mut out = indexed_sources(config)?;
    let path = config.base.join("processing/processing.db");
    if path.exists() {
        let conn = db::open_readonly(&path)?;
        let mut stmt = conn.prepare("SELECT vid,path FROM tasks ORDER BY vid")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let (Some(id), Some(path)) = (row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?) {
                out.entry(id).or_insert(path);
            }
        }
    }
    Ok(out)
}
/// Index/explicit overrides outrank analysis discovery; whole-report inputs exclude task-only paths.
pub fn indexed_sources(config: &Config) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let conn = db::open_readonly(&config.base.join("faces.db"))?;
    let mut stmt = conn.prepare("SELECT vid,path FROM videos ORDER BY vid")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let (Some(id), Some(path)) = (row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?) {
            out.insert(id, path);
        }
    }
    for (id, path) in read(config, "video-path-overrides.json", json!({}))?
        .1
        .as_object()
        .unwrap()
    {
        if let Some(path) = path.as_str() {
            out.insert(id.clone(), path.into());
        }
    }
    Ok(out)
}
/// Targeted equivalent of `sources(config)` when only a small set of `vids` will be queried.
pub fn sources_for_vids(config: &Config, vids: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
    const CHUNK: usize = 250;
    if vids.is_empty() {
        return Ok(BTreeMap::new());
    }
    if vids.len() > 1000 {
        return sources(config);
    }
    let mut out = BTreeMap::new();
    let vid_list: Vec<&str> = vids.iter().map(String::as_str).collect();
    let faces_conn = db::open_readonly(&config.base.join("faces.db"))?;
    for chunk in vid_list.chunks(CHUNK) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT vid,path FROM videos WHERE vid IN ({placeholders})");
        let mut stmt = faces_conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            if let (Some(id), Some(path)) = (row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?) {
                out.insert(id, path);
            }
        }
    }
    for (id, path) in read(config, "video-path-overrides.json", json!({}))?
        .1
        .as_object()
        .unwrap()
    {
        if vids.contains(id)
            && let Some(path) = path.as_str()
        {
            out.insert(id.clone(), path.into());
        }
    }
    let missing: Vec<&str> = vid_list
        .into_iter()
        .filter(|v| !out.contains_key(*v))
        .collect();
    let path = config.base.join("processing/processing.db");
    if !missing.is_empty() && path.exists() {
        let conn = db::open_readonly(&path)?;
        for chunk in missing.chunks(CHUNK) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT vid,path FROM tasks WHERE vid IN ({placeholders})");
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(row) = rows.next()? {
                if let (Some(id), Some(path)) = (row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?) {
                    out.entry(id).or_insert(path);
                }
            }
        }
    }
    Ok(out)
}
pub fn source_with_scan_dirs(
    config: &Config,
    id: &str,
    sources: &BTreeMap<String, String>,
    scan_dirs: &[String],
) -> Option<String> {
    let mut candidates = vec![];
    for value in sources
        .get(id)
        .map(String::as_str)
        .into_iter()
        .chain(std::iter::once(id))
    {
        let normalized = value.replace('\\', "/");
        if normalized.split('/').any(|s| s == "..") {
            continue;
        }
        let path = if normalized.starts_with(&format!("{}/", config.media.display())) {
            Some(normalized.clone())
        } else if let Some((_, rest)) = normalized.split_once("/media/") {
            let allow_rest = rest.starts_with("pikpak/")
                || scan_dirs
                    .iter()
                    .any(|dir| rest.starts_with(&format!("{dir}/")));
            allow_rest.then(|| format!("{}/{rest}", config.media.display()))
        } else {
            None
        };
        if let Some(path) = path
            && !candidates.contains(&path)
        {
            candidates.push(path)
        }
    }
    if candidates.len() <= 1 {
        return candidates.into_iter().next();
    }
    candidates
        .iter()
        .find(|p| Path::new(p).is_file())
        .cloned()
        .or_else(|| candidates.first().cloned())
}
pub fn source(config: &Config, id: &str, sources: &BTreeMap<String, String>) -> Option<String> {
    let scan_dirs = read_scan_dirs(config);
    source_with_scan_dirs(config, id, sources, &scan_dirs)
}
pub fn safe_source(config: &Config, path: &str) -> Result<fs::Metadata> {
    let p = Path::new(path);
    if !path_in_scan_dirs(config, p) || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::conflict("视频不在允许归名的未整理目录").at(path));
    }
    if fs::canonicalize(p)? != p {
        return Err(Error::conflict("源路径包含符号链接").at(path));
    }
    let stat = fs::metadata(p)?;
    if !stat.is_file() {
        return Err(Error::conflict("源视频不是文件").at(path));
    }
    Ok(stat)
}
pub fn percent(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
fn provenance(source: &str, id: &str) -> Result<Value> {
    if source == "cluster"
        && !(id.starts_with('p') && id.len() > 1 && id[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(Error::new(400, "invalid_request", "相似组编号无效"));
    }
    let href = match source {
        "review" | "auto-watermark" => "/review".into(),
        "watermark" => "/watermarks".into(),
        "all" => "/unclassified".into(),
        "approval" => {
            if id.is_empty() {
                "/approvals".into()
            } else {
                format!("/approvals?vid={}", percent(id))
            }
        }
        "person" => format!("/persons/{}", percent(id)),
        "cluster" => format!("/clusters?cid={}", percent(id)),
        _ => "/clusters".into(),
    };
    Ok(json!({"source":source,"source_id":id,"return_href":href}))
}
pub fn folder_group_parts(config: &Config, path: &str) -> Option<(String, String)> {
    if path.is_empty() {
        return None;
    }
    let normalized = path.replace('\\', "/");
    let raw_path = Path::new(&normalized);
    let relative = raw_path
        .strip_prefix(&config.media)
        .unwrap_or(raw_path);
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => {
                let s = os.to_string_lossy();
                (!s.is_empty()).then(|| s.into_owned())
            }
            _ => None,
        })
        .collect();
    if parts.first().map(String::as_str) == Some("pikpak") {
        parts.remove(0);
    }
    if parts.len() <= 1 {
        return None;
    }
    parts.pop();
    if parts.is_empty()
        || (parts.len() == 1
            && matches!(parts[0].as_str(), "My Telegram" | "share" | "creators" | "channels"))
        || (parts.len() == 2 && parts[0] == "share" && parts[1] == "收藏")
    {
        return None;
    }
    let leaf = parts.last()?.clone();
    Some((format!("folder:{}", parts.join("/")), leaf))
}

pub fn conflict_subgroup_parts(data: &Value) -> Option<(String, String)> {
    let candidates = data["candidates"].as_array()?;
    if candidates.is_empty() {
        return None;
    }
    if let Some(mark_name) = candidates.iter().find_map(|c| {
        let is_wm = c["sources"]
            .as_array()
            .is_some_and(|sources| sources.iter().any(|s| s == "watermark"));
        is_wm
            .then(|| c["name"].as_str().map(str::trim).filter(|s| !s.is_empty()))
            .flatten()
    }) {
        let norm = mark_name.trim_start_matches('@').trim().to_lowercase();
        if !norm.is_empty() {
            return Some((format!("conflict:wm:{norm}"), format!("水印 · {mark_name}")));
        }
    }
    let mut top = Vec::with_capacity(2);
    for candidate in candidates {
        let Some(name) = candidate["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !top.iter().any(|existing: &String| existing == name) {
            top.push(name.to_owned());
            if top.len() == 2 {
                break;
            }
        }
    }
    if top.len() == 2 {
        top.sort();
        return Some((
            format!("conflict:pair:{}|{}", top[0], top[1]),
            format!("{} / {}", top[0], top[1]),
        ));
    }
    None
}

pub fn matches_group_scope(
    config: &Config,
    task: &Value,
    data: &Value,
    scope_key: &str,
) -> bool {
    let base = group(task, data);
    if scope_key == base {
        return true;
    }
    if base == "none"
        && folder_group_parts(config, task["path"].as_str().unwrap_or(""))
            .is_some_and(|(key, _)| key == scope_key)
    {
        return true;
    }
    base == "conflict" && conflict_subgroup_parts(data).is_some_and(|(key, _)| key == scope_key)
}

fn group(_task: &Value, data: &Value) -> String {
    let bucket = data["kind"].as_str().unwrap_or("none");
    let is_channel_suggested = data["suggested_kind"].as_str() == Some("channel");
    if bucket == "suggested"
        && !is_channel_suggested
        && let Some(s) = data["suggested"].as_str().filter(|s| !s.is_empty())
    {
        return format!("person:{s}");
    }
    if (bucket == "none" || is_channel_suggested)
        && let Some(s) = data["face"]["unknown_group"]
            .as_str()
            .filter(|s| !s.is_empty())
    {
        return format!("face:{s}");
    }
    if is_channel_suggested {
        return "none".into();
    }
    bucket.into()
}
pub fn health_hidden(config: &Config, vid: &str, path: &str, stat: &fs::Metadata) -> Result<bool> {
    crate::video_health::effective_hidden(config, vid, path, stat)
}

pub fn timestamp(at: &str) -> Result<f64> {
    Ok(rusqlite::Connection::open_in_memory()?.query_row(
        "SELECT unixepoch(?, 'subsec')",
        [at],
        |r| r.get(0),
    )?)
}
pub fn number(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v["$integer"].as_str().and_then(|s| s.parse().ok()))
}
pub fn integer(v: i64) -> Value {
    json!({"$integer":v.to_string()})
}
pub fn task_data(task: &Value) -> Result<Value> {
    serde_json::from_str(
        task["data"]
            .as_str()
            .ok_or_else(|| Error::conflict("任务数据无效"))?,
    )
    .map_err(Into::into)
}

pub fn channel_spelling(config: &Config, raw: &Value) -> Result<String> {
    let s = raw
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new(400, "invalid_request", "频道名称不能为空"))?;
    files::validate_name(s)?;
    let key = crate::person_registration::folded(s);
    let mut folders = BTreeSet::new();
    match fs::read_dir(config.channels()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if let Some(candidate) = entry.file_name().to_str()
                    && crate::person_registration::folded(candidate) == key
                    && entry.file_type()?.is_dir()
                {
                    folders.insert(candidate.to_owned());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if folders.contains(s) {
        return Ok(s.to_owned());
    }
    if folders.len() == 1 {
        return Ok(folders.into_iter().next().unwrap());
    }
    let (_, channels) = read(config, "channels-manual.json", json!([]))?;
    let mut registered = BTreeSet::new();
    for row in channels.as_array().into_iter().flatten() {
        if let Some(candidate) = row["name"].as_str()
            && crate::person_registration::folded(candidate) == key
        {
            registered.insert(candidate.to_owned());
        }
    }
    if registered.contains(s) {
        return Ok(s.to_owned());
    }
    Ok(if registered.len() == 1 {
        registered.into_iter().next().unwrap()
    } else {
        s.to_owned()
    })
}

/// `at` and `id` come from the persisted request, so revalidation is deterministic.
pub fn prepare(
    config: &Config,
    action: &str,
    body: &Value,
    id: &str,
    at: &str,
) -> Result<Prepared> {
    let (_, queue_value) = read(config, "integration-queue.json", json!([]))?;
    let mut queue = queue_value.as_array().unwrap().clone();
    let (_, history) = read(config, "archive-history.json", json!([]))?;
    let decisions = if action == "queue-confirm" {
        json!({"approved":[],"rejected":[]})
    } else {
        read(
            config,
            "review-decisions.json",
            json!({"approved":[],"rejected":[]}),
        )?
        .1
    };
    for key in ["approved", "rejected"] {
        if !decisions[key].is_array() {
            return Err(Error::conflict("人工确认记录格式无效"));
        }
    }
    let claim = if action == "claim-decide" {
        let (_, claims) = read(config, "claims-detail.json", json!([]))?;
        Some(
            claims
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["vid"] == body["vid"])
                .cloned()
                .ok_or_else(|| Error::new(404, "not_found", "找不到这条识别推荐，请刷新"))?,
        )
    } else {
        None
    };
    let ids = vids(&if claim.is_some() {
        json!([body["vid"]])
    } else {
        body["vids"].clone()
    })?;
    if ids.iter().any(|id| {
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["vid"] == *id && r["undone"] != true)
    }) {
        return Err(Error::conflict("部分视频已归档，请刷新后检查完成记录"));
    }
    let tasks = if action == "queue-confirm" && body["source"] == "review" {
        crate::review_sessions::validate(config, body)?
            .into_iter()
            .map(|mut task| {
                task["data"] = json!(serde_json::to_string(&task["data"]).unwrap());
                task
            })
            .collect()
    } else {
        vec![]
    };
    let mut out = Prepared {
        record_deltas: vec![],
        at: Some(at.to_owned()),
        jobs: vec![],
        job_updates: vec![],
        settings_before: vec![],
        settings_after: vec![],
        guards: json!({}),
        result: Value::Null,
        optional_rule: None,
        optional_restore: None,
    };
    let undo = action == "queue-undo";
    let approve = if claim.is_some() {
        body["approve"]
            .as_bool()
            .ok_or_else(|| Error::new(400, "invalid_request", "请选择视频并确认操作"))?
    } else {
        true
    };
    if undo {
        crate::review_sessions::validate_undo(config, body)?;
        let mut removed = queue
            .iter()
            .filter(|r| ids.iter().any(|id| r["vid"] == *id))
            .cloned()
            .collect::<Vec<_>>();
        let mut seen_undo = BTreeSet::new();
        for orig in &removed {
            if let Some(vid) = orig["vid"].as_str()
                && seen_undo.insert(vid.to_owned())
            {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::IntegrationQueue,
                    key: RecordKey::Vid(vid.to_owned()),
                    before: Some(orig.clone()),
                    after: None,
                });
            }
        }
        let mut seen_dec = BTreeSet::new();
        for orig in &removed {
            let Some(vid) = orig["vid"].as_str() else {
                continue;
            };
            if !seen_dec.insert(vid.to_owned()) {
                continue;
            }
            let prev = if decisions["approved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == vid)
            {
                Some(json!("approved"))
            } else if decisions["rejected"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == vid)
            {
                Some(json!("rejected"))
            } else {
                None
            };
            if prev.is_some() {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::ReviewDecisions,
                    key: RecordKey::Vid(vid.to_owned()),
                    before: prev,
                    after: None,
                });
            }
        }
        for row in &mut removed {
            if row["return_href"].is_null() {
                let (_, clusters) = read(config, "clusters.json", json!([]))?;
                let cid = clusters
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| {
                        c["vids"]
                            .as_array()
                            .is_some_and(|vs| vs.iter().any(|v| v["vid"] == row["vid"]))
                    })
                    .and_then(|c| c["cid"].as_str())
                    .unwrap_or("")
                    .to_owned();
                let source = row["source"].as_str().unwrap_or("legacy").to_owned();
                row["source"] = json!(source);
                row["source_id"] = json!(cid);
                row["return_href"] = json!(if cid.is_empty() {
                    "/clusters".into()
                } else {
                    format!("/clusters?cid={}", percent(&cid))
                });
            }
        }
        queue.retain(|r| !ids.iter().any(|id| r["vid"] == *id));
        out.result = json!({"ok":true,"removed":removed,"queue_len":queue.len(),"warning":"归名已撤销，分析状态恢复尚未确认"});
        out.optional_restore = Some(
            json!({"vids":removed.iter().map(|r|r["vid"].clone()).collect::<Vec<_>>(),"at":at,"parent_id":id}),
        );
    } else if !approve {
        if queue.iter().any(|r| r["vid"] == ids[0]) {
            return Err(Error::conflict("视频已在待归档，请先撤销"));
        }
        let prev = if decisions["approved"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == &ids[0])
        {
            Some(json!("approved"))
        } else if decisions["rejected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == &ids[0])
        {
            Some(json!("rejected"))
        } else {
            None
        };
        let next = Some(json!("rejected"));
        if prev != next {
            out.record_deltas.push(RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid(ids[0].clone()),
                before: prev,
                after: next,
            });
        }
        out.result = json!({"ok":true,"bucket":"rejected","queued":false});
    } else {
        let is_channel = crate::model::is_channel_row(body);
        let target_kind = if is_channel { "channel" } else { "creator" };
        let raw_target = body
            .get("creator")
            .or_else(|| claim.as_ref().and_then(|c| c.get("name")))
            .unwrap_or(&Value::Null);
        let name = if is_channel {
            if claim.is_some() {
                return Err(Error::new(400, "invalid_request", "人物推荐不支持归到频道"));
            }
            channel_spelling(config, raw_target)?
        } else {
            crate::person_registration::existing_spelling(config, &creator(config, raw_target)?)?
        };
        let src = if claim.is_some() {
            "approval"
        } else {
            body["source"]
                .as_str()
                .filter(|s| {
                    [
                        "cluster",
                        "person",
                        "approval",
                        "all",
                        "watermark",
                        "review",
                        "auto-watermark",
                    ]
                    .contains(s)
                })
                .unwrap_or("legacy")
        };
        let source_id = if claim.is_some() {
            ids[0].as_str()
        } else {
            body["source_id"].as_str().unwrap_or("")
        };
        let origin = provenance(src, source_id)?;
        let sources = sources(config)?;
        let mut selected_paths = BTreeSet::new();
        let mut guards = vec![];
        let mut requested_keys = Vec::new();
        if !is_channel {
            if let Some(arr) = body["watermark_keys"].as_array() {
                for item in arr {
                    if let Some(k) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                        && !requested_keys.iter().any(|existing| existing == k)
                    {
                        requested_keys.push(k.to_owned());
                    }
                }
            }
            if let Some(key) = body["watermark_key"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !requested_keys.iter().any(|existing| existing == key)
            {
                requested_keys.push(key.to_owned());
            }
        }
        let mut matched_by_key: Vec<Option<Value>> = vec![None; requested_keys.len()];
        let mut cached_wm_results: Option<Value> = None;
        let mut added = 0;
        for vid in &ids {
            let path = source(config, vid, &sources)
                .ok_or_else(|| Error::conflict("源视频无法读取，请核对路径"))?;
            let stat = safe_source(config, &path)?;
            if health_hidden(config, vid, &path, &stat)? {
                return Err(Error::conflict("视频体检连续确认异常，请到回收站查看记录"));
            }
            if !selected_paths.insert(path.clone())
                || queue.iter().any(|r| {
                    r["vid"] != *vid
                        && r["vid"]
                            .as_str()
                            .and_then(|id| source(config, id, &sources))
                            .as_deref()
                            == Some(path.as_str())
                })
            {
                return Err(Error::conflict("同一个源文件已在本次选择或待归档中"));
            }
            let task = tasks.iter().find(|t| t["vid"] == *vid);
            if src == "review" {
                let fp = body["fingerprints"].get(vid).filter(|v| v.is_object());
                let mut expected_list = Vec::with_capacity(2);
                if let Some(expected) = fp {
                    expected_list.push(expected);
                }
                if let Some(t) = task {
                    expected_list.push(t);
                }
                if expected_list.is_empty() {
                    return Err(Error::conflict("视频文件指纹缺失，请刷新后核对"));
                }
                for expected in expected_list {
                    if expected["path"] != path
                        || number(&expected["size"]) != Some(stat.len() as i64)
                        || expected["mtime_ns"].as_str() != Some(files::mtime_ns(&stat).as_str())
                    {
                        return Err(Error::conflict("视频文件已变化，请重新分析后核对"));
                    }
                }
                if !is_channel && !requested_keys.is_empty() {
                    let task_data_parsed = task.and_then(|t| task_data(t).ok());
                    let find_candidate = |rows: Option<&Vec<Value>>, key: &str| {
                        rows.and_then(|rows| {
                            rows.iter()
                                .find(|r| {
                                    r["key"] == key
                                        && matches!(r["kind"].as_str(), Some("account" | "text"))
                                        && r["platform"] != "Telegram"
                                        && !crate::processing_result::is_telegram_watermark_text(
                                            r["text"].as_str().unwrap_or(""),
                                        )
                                })
                                .cloned()
                        })
                    };
                    for (idx, key) in requested_keys.iter().enumerate() {
                        let mut candidate = task_data_parsed.as_ref().and_then(|data| {
                            find_candidate(data["watermark"]["candidates"].as_array(), key)
                        });
                        if candidate.is_none() {
                            if cached_wm_results.is_none() {
                                cached_wm_results =
                                    Some(read(config, "watermarks/results.json", json!({}))?.1);
                            }
                            if let Some(wm_rec) = cached_wm_results.as_ref().map(|m| &m[vid])
                                && wm_rec.is_object()
                                && wm_rec["path"] == path
                                && number(&wm_rec["size"]) == Some(stat.len() as i64)
                                && wm_rec["mtime_ns"].as_str()
                                    == Some(files::mtime_ns(&stat).as_str())
                            {
                                candidate =
                                    find_candidate(wm_rec["candidates"].as_array(), key);
                            }
                        }
                        if let Some(found) = candidate {
                            let replace = matched_by_key[idx].as_ref().is_none_or(|prev| {
                                number(&found["frames"]).unwrap_or(0)
                                    > number(&prev["frames"]).unwrap_or(0)
                            });
                            if replace {
                                matched_by_key[idx] = Some(found);
                            }
                        }
                    }
                }
                // Confirmation reads readiness/evidence but does not own analysis progress.
                // Only the explicit optional rule/restoration commands write task rows.
            }
            guards
                .push(json!({"vid":vid,"path":path,"fingerprint":files::fingerprint(&path,&stat)}));
            if let Some(existing) = queue.iter().find(|r| r["vid"] == *vid) {
                let existing_kind = crate::model::target_kind_str(&existing["target_kind"]);
                let existing_name = if existing_kind == "channel" {
                    existing["creator"]
                        .as_str()
                        .ok_or_else(|| Error::conflict("已有频道名称无效"))?
                        .to_owned()
                } else {
                    creator(config, &existing["creator"])?
                };
                if existing_kind != target_kind || existing_name != name {
                    return Err(Error::conflict("视频已归给其他人物或频道，请先到待归档撤销"));
                }
                continue;
            }
            let mut row = json!({"vid":vid,"creator":name,"at":at,"batch_id":id});
            if is_channel {
                row["target_kind"] = json!("channel");
            }
            for (k, v) in origin.as_object().unwrap() {
                row[k] = v.clone()
            }
            if let Some(note) = task
                .and_then(|t| t["note"].as_str())
                .filter(|n| !n.is_empty())
            {
                row["note"] = json!(note)
            }
            out.record_deltas.push(RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid(vid.clone()),
                before: None,
                after: Some(row.clone()),
            });
            queue.push(row);
            added += 1;
        }
        let mut rules: Vec<Value> = Vec::new();
        if src == "review" && !is_channel && !requested_keys.is_empty() {
            for candidate in matched_by_key {
                let candidate =
                    candidate.ok_or_else(|| Error::conflict("选中视频中没有可保存的对应水印证据"))?;
                rules.push(candidate);
            }
        }
        out.guards = json!({"files":guards,"claim":claim});
        if is_channel {
            let (_, channels) = read(config, "channels-manual.json", json!([]))?;
            let old = channels
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .cloned();
            let next_channel = json!({
                "name": name,
                "created_at": old.as_ref().and_then(|v| v["created_at"].as_str()).unwrap_or(at),
                "last_used_at": at,
            });
            out.record_deltas.push(RecordDelta {
                doc: DocId::ChannelsManual,
                key: RecordKey::Person(PersonKey::channel(&name)),
                before: old,
                after: Some(next_channel),
            });
        } else {
            let (_, people) = read(config, "people-manual.json", json!([]))?;
            let old = people
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .cloned();
            let next_person = json!({
                "name": name,
                "created_at": old.as_ref().and_then(|v| v["created_at"].as_str()).unwrap_or(at),
                "last_used_at": at,
                "rep_thumb": old.as_ref().map(|v| v["rep_thumb"].clone()).unwrap_or(Value::Null)
            });
            out.record_deltas.push(RecordDelta {
                doc: DocId::PeopleManual,
                key: RecordKey::Person(PersonKey::creator(&name)),
                before: old,
                after: Some(next_person),
            });
            let (_, deleted) = read(config, "people-deleted.json", json!({}))?;
            if let Some(old_deleted) = deleted.as_object().unwrap().get(&name).cloned() {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::PeopleDeleted,
                    key: RecordKey::Person(PersonKey::creator(&name)),
                    before: Some(old_deleted),
                    after: None,
                });
            }
        }
        out.result = json!({"ok":true,"added":added,"queue_len":queue.len(),"vids":ids});
        if let Some(mark) = rules.first().cloned() {
            let mut optional = json!({"creator":name,"target_kind":target_kind,"mark":mark,"vids":ids,"queue_rows":queue.iter().filter(|row|ids.iter().any(|id|row["vid"]==*id)).cloned().collect::<Vec<_>>(),"guards":out.guards,"at":at,"parent_id":id});
            if rules.len() > 1 {
                optional["marks"] = json!(rules);
            }
            out.optional_rule = Some(optional);
            out.result["rule_warning"] = json!("归名已保存，账号规则尚未确认保存");
        }
        if claim.is_some() {
            let prev = if decisions["approved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == &ids[0])
            {
                Some(json!("approved"))
            } else if decisions["rejected"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == &ids[0])
            {
                Some(json!("rejected"))
            } else {
                None
            };
            let next = Some(json!("approved"));
            if prev != next {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::ReviewDecisions,
                    key: RecordKey::Vid(ids[0].clone()),
                    before: prev,
                    after: next,
                });
            }
            out.result = json!({"ok":true,"bucket":"approved","queued":true});
        }
    }
    Ok(out)
}

pub fn plan(config: &Config, request: crate::model::Request) -> Result<crate::model::Plan> {
    use crate::model::{AffectedStores, ExecutionIntent, FailurePolicy, Plan};
    let body = request
        .payload
        .as_ref()
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少人工确认内容"))?;
    let at = match body["at"].as_str() {
        Some(s) => s.to_owned(),
        None => now_utc()?,
    };
    let prepared = if request.action.starts_with("review-") {
        prepare_edit(config, &request.action, body)?
    } else if request.action == "archive-resolve" {
        crate::archive_resolution::prepare(config, body)?
    } else if request.action == "queue-rule" {
        prepare_rule(config, body)?
    } else if request.action == "queue-restore" {
        prepare_restore(config, body)?
    } else {
        prepare(config, &request.action, body, &request.id, &at)?
    };
    let plan = Plan {
        id: request.id.clone(),
        action: request.action.clone(),
        person: String::new(),
        target_person: String::new(),
        request,
        version: String::new(),
        files: vec![],
        total_bytes: 0,
        directories: vec![],
        ledger_version: String::new(),
        metadata_version: String::new(),
        execution: Some(ExecutionIntent {
            scopes: vec![],
            failure_policy: FailurePolicy::Rollback,
            stores: AffectedStores {
                faces: false,
                jobs: !prepared.jobs.is_empty() || !prepared.settings_after.is_empty(),
                ledger: false,
            },
            data: serde_json::to_value(&prepared)?,
            result: prepared.result.clone(),
        }),
    };
    Ok(plan)
}
pub fn revalidate(config: &Config, plan: &crate::model::Plan) -> Result<()> {
    let body = plan
        .request
        .payload
        .as_ref()
        .ok_or_else(|| Error::conflict("人工确认内容缺失"))?;
    let saved: Prepared =
        serde_json::from_value(plan.execution.as_ref().unwrap().data.clone())?;
    let prepared = if plan.action.starts_with("review-") {
        prepare_edit(config, &plan.action, body)?
    } else if plan.action == "archive-resolve" {
        crate::archive_resolution::prepare(config, body)?
    } else if plan.action == "queue-rule" {
        prepare_rule(config, body)?
    } else if plan.action == "queue-restore" {
        prepare_restore(config, body)?
    } else {
        let at = body["at"]
            .as_str()
            .or(saved.at.as_deref())
            .unwrap_or("");
        prepare(config, &plan.action, body, &plan.id, at)?
    };
    if serde_json::to_value(&prepared)? != plan.execution.as_ref().unwrap().data {
        return Err(Error::conflict("文件、确认组或人工决定已变化，请重新核对"));
    }
    Ok(())
}
pub fn snapshot(
    _config: &Config,
    plan: &crate::model::Plan,
    successful: &[usize],
) -> Result<crate::native::DomainSnapshot> {
    if !successful.is_empty() {
        return Err(Error::conflict("归名确认不能移动文件"));
    }
    let prepared: Prepared = serde_json::from_value(
        plan.execution
            .as_ref()
            .ok_or_else(|| Error::conflict("人工确认意图缺失"))?
            .data
            .clone(),
    )?;
    let mut tables = vec![];
    if !prepared.jobs.is_empty() {
        tables.push(crate::archive_ledger::table(
            db::Table::Tasks,
            vec!["vid".into()],
            prepared.jobs,
            prepared.job_updates,
        ));
    }
    if !prepared.settings_after.is_empty() {
        tables.push(crate::archive_ledger::table(
            db::Table::Settings,
            vec!["key".into()],
            prepared.settings_before,
            prepared.settings_after,
        ));
    }
    Ok(crate::native::DomainSnapshot {
        metadata: crate::metadata::Snapshot {
            record_deltas: prepared.record_deltas,
            artifact_documents: vec![],
            faces_delta: None,
            jobs_delta: if plan.execution.as_ref().unwrap().stores.jobs {
                Some(db::Delta {
                    guards: vec![],
                    tables,
                })
            } else {
                None
            },
        },
        ledger: None,
    })
}

/// Deliberately optional, separate local-only transaction after the confirmation receipt.
fn prepare_rule(config: &Config, body: &Value) -> Result<Prepared> {
    let parent = body["parent_id"]
        .as_str()
        .ok_or_else(|| Error::conflict("缺少原归名回执"))?;
    let db = db::open(&config.state_db())?;
    let (state, raw): (String, String) = db.query_row(
        "SELECT status,plan FROM operations WHERE id=?",
        [parent],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let saved: Value = serde_json::from_str(&raw)?;
    if state != "complete" || saved["execution"]["data"]["optional_rule"] != *body {
        return Err(Error::conflict("账号规则必须绑定已完成的归名回执"));
    }

    let is_channel = crate::model::is_channel_row(body);
    if is_channel {
        return Err(Error::conflict(
            "频道仅支持手动归类，不支持保存水印自动规则",
        ));
    }
    let target_kind = "creator";
    let name = creator(config, &body["creator"])?;
    let ids = vids(&body["vids"])?;
    let from_confirm_archive = saved["action"] == "review-confirm-archive";
    if from_confirm_archive {
        let (_, history) = read(config, "archive-history.json", json!([]))?;
        let history_rows = history.as_array().unwrap();
        if ids.iter().any(|id| {
            !history_rows.iter().any(|r| {
                r["vid"] == *id
                    && r["operation_id"] == parent
                    && r["undone"] != true
                    && r["creator"] == name
                    && crate::model::target_kind_str(&r["target_kind"]) == target_kind
            })
        }) {
            return Err(Error::conflict("归档已撤回或变化，账号规则未保存"));
        }
        let guards = body["guards"]["files"]
            .as_array()
            .ok_or_else(|| Error::conflict("账号证据缺失"))?;
        for guard in guards {
            let dst = guard["dst"]
                .as_str()
                .ok_or_else(|| Error::conflict("账号证据路径缺失"))?;
            let stat = files::regular_stat(dst)?;
            if stat.len() == 0 || number(&guard["size"]).is_some_and(|sz| sz as u64 != stat.len()) {
                return Err(Error::conflict("视频证据已变化，账号规则未保存"));
            }
        }
    } else {
        let (_, queue) = read(config, "integration-queue.json", json!([]))?;
        if ids.iter().any(|id| {
            !queue.as_array().unwrap().iter().any(|r| {
                r["vid"] == *id
                    && r["creator"] == name
                    && crate::model::target_kind_str(&r["target_kind"]) == target_kind
            })
        }) {
            return Err(Error::conflict("归名已撤销或变化，账号规则未保存"));
        }
        if !body["queue_rows"].as_array().is_some_and(|rows| {
            rows.iter()
                .all(|saved| queue.as_array().unwrap().contains(saved))
        }) {
            return Err(Error::conflict(
                "人工归名已被重新处置，旧账号规则请求未保存",
            ));
        }
        let guards = body["guards"]["files"]
            .as_array()
            .ok_or_else(|| Error::conflict("账号证据缺失"))?;
        for guard in guards {
            let path = guard["path"]
                .as_str()
                .ok_or_else(|| Error::conflict("账号证据路径缺失"))?;
            let stat = safe_source(config, path)?;
            if files::fingerprint(path, &stat) != guard["fingerprint"] {
                return Err(Error::conflict("视频证据已变化，账号规则未保存"));
            }
        }
    }
    let marks: Vec<Value> = if let Some(arr) = body["marks"].as_array()
        && !arr.is_empty()
    {
        arr.clone()
    } else {
        vec![body["mark"].clone()]
    };
    let at = body["at"]
        .as_str()
        .ok_or_else(|| Error::conflict("账号确认时间缺失"))?;
    let (_, mappings) = read(config, "watermarks/mappings.json", json!({}))?;
    let mapping_kind = if is_channel { "channel" } else { "person" };
    let mut delta_map = BTreeMap::<String, (Option<Value>, Value)>::new();
    for mark in &marks {
        let key = mark["key"]
            .as_str()
            .ok_or_else(|| Error::conflict("账号规则编号缺失"))?;
        if !matches!(mark["kind"].as_str(), Some("account" | "text"))
            || (!is_channel && mark["platform"] == "Telegram")
        {
            return Err(Error::conflict(if is_channel {
                "所选文字不能作为频道水印规则"
            } else {
                "所选文字不能作为人物水印规则"
            }));
        }
        let next_val = json!({"key":key,"text":mark["text"],"token":mark["token"],"platform":mark["platform"],"kind":mapping_kind,"creator":name,"confirmed_at":at});
        let entry = delta_map
            .entry(key.to_owned())
            .or_insert_with(|| (mappings.get(key).cloned(), Value::Null));
        entry.1 = next_val;
    }
    let record_deltas = delta_map
        .into_iter()
        .filter(|(_, (before, after))| before.as_ref() != Some(after))
        .map(|(k, (before, after))| RecordDelta {
            doc: DocId::WatermarkMappings,
            key: RecordKey::WatermarkHandle(k),
            before,
            after: Some(after),
        })
        .collect::<Vec<_>>();
    let mut out = Prepared {
        record_deltas,
        at: None,
        jobs: vec![],
        job_updates: vec![],
        settings_before: vec![],
        settings_after: vec![],
        guards: body["guards"].clone(),
        result: json!({"ok":true}),
        optional_rule: None,
        optional_restore: None,
    };
    (out.jobs, out.job_updates) = rule_task_updates_for_marks(config, &marks, at)?;
    Ok(out)
}

/// Rule edits invalidate interpretation even between text completion and the next face claim.
/// Preserve visible evidence/manual fields; only the affected analysis attempts are fenced.
pub fn rule_task_updates(config: &Config, key: &str, at: &str) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut mark = json!({"key": key});
    if let Ok((_, mappings)) = read(config, "watermarks/mappings.json", json!({}))
        && let Some(entry) = mappings.get(key).filter(|v| v.is_object())
    {
        mark = entry.clone();
    }
    rule_task_updates_for_marks(config, &[mark], at)
}

pub fn rule_task_updates_for_marks(
    config: &Config,
    marks: &[Value],
    at: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let path = config.base.join("processing/processing.db");
    let mut before = vec![];
    let mut after = vec![];
    if !path.exists() {
        return Ok((before, after));
    }
    let target_keys: BTreeSet<&str> = marks.iter().filter_map(|m| m["key"].as_str()).collect();
    let target_handles: BTreeSet<String> = marks
        .iter()
        .filter_map(crate::processing_result::normalized_watermark_handle)
        .collect();
    for task in db::rows(&db::open(&path)?, "SELECT * FROM tasks ORDER BY vid", [])? {
        if number(&task["manual"]).unwrap_or(0) != 0
            || !matches!(
                task["stage"].as_str(),
                Some("queued" | "text" | "face" | "face_queued" | "review" | "retry" | "error")
            )
        {
            continue;
        }
        let data = task_data(&task)?;
        if !data["watermark"]["candidates"].as_array().is_some_and(|rows| {
            rows.iter().any(|r| {
                r["key"].as_str().is_some_and(|k| target_keys.contains(k))
                    || (r["platform"] != "Telegram"
                        && crate::processing_result::normalized_watermark_handle(r)
                            .is_some_and(|h| target_handles.contains(&h)))
            })
        }) {
            continue;
        }
        let mut next = task.clone();
        next["stage"] = json!("queued");
        if task.get("retry_stage").is_some() {
            next["retry_stage"] = json!("text");
        }
        for field in [
            "text_attempts",
            "face_attempts",
            "next_retry",
            "lease_expires_at",
        ] {
            if task.get(field).is_some() {
                next[field] = if task[field].is_number() {
                    json!(0.0)
                } else {
                    integer(0)
                };
            }
        }
        if task.get("run_id").is_some() {
            next["run_id"] = json!("");
        }
        if task.get("priority").is_some() {
            next["priority"] = integer(number(&task["priority"]).unwrap_or(0).max(1));
        }
        next["updated_at"] = json!(timestamp(at)?);
        before.push(task);
        after.push(next);
    }
    Ok((before, after))
}

fn prepare_restore(config: &Config, body: &Value) -> Result<Prepared> {
    let parent = body["parent_id"]
        .as_str()
        .ok_or_else(|| Error::conflict("缺少原撤销回执"))?;
    let db = db::open(&config.state_db())?;
    let (state, raw): (String, String) = db.query_row(
        "SELECT status,plan FROM operations WHERE id=?",
        [parent],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let saved: Value = serde_json::from_str(&raw)?;
    if state != "complete" || saved["execution"]["data"]["optional_restore"] != *body {
        return Err(Error::conflict("恢复必须绑定已完成的撤销回执"));
    }
    let ids = body["vids"]
        .as_array()
        .ok_or_else(|| Error::conflict("撤销范围缺失"))?;
    let (_, queue) = read(config, "integration-queue.json", json!([]))?;
    if queue
        .as_array()
        .unwrap()
        .iter()
        .any(|r| ids.contains(&r["vid"]))
    {
        return Err(Error::conflict("视频已有新的人工归名，跳过旧恢复请求"));
    }
    let at = body["at"]
        .as_str()
        .ok_or_else(|| Error::conflict("撤销时间缺失"))?;
    let mut out = Prepared {
        record_deltas: vec![],
        at: None,
        jobs: vec![],
        job_updates: vec![],
        settings_before: vec![],
        settings_after: vec![],
        guards: json!({}),
        result: json!({"ok":true}),
        optional_rule: None,
        optional_restore: None,
    };
    let path = config.base.join("processing/processing.db");
    if !path.exists() {
        return Ok(out);
    }
    let db = db::open(&path)?;
    crate::processing_scheduler::ensure_columns(&db)?;
    for task in db::rows(&db, "SELECT * FROM tasks ORDER BY vid", [])? {
        if !ids.contains(&task["vid"])
            || task["updated_at"]
                .as_f64()
                .is_some_and(|updated| updated > timestamp(at).unwrap_or(0.0))
        {
            continue;
        }
        let Some(path) = task["path"].as_str() else {
            continue;
        };
        let Ok(stat) = fs::metadata(path) else {
            continue;
        };
        if number(&task["size"]) != Some(stat.len() as i64)
            || task["mtime_ns"].as_str() != Some(files::mtime_ns(&stat).as_str())
        {
            continue;
        }
        let data = task_data(&task)?;
        let mut next = task.clone();
        next["stage"] = json!(if number(&task["manual"]).unwrap_or(0) != 0 {
            "error"
        } else if data["ready"] == true {
            "review"
        } else {
            "queued"
        });
        next["deferred"] = integer(0);
        if next.get("auto_opt_out").is_some() {
            next["auto_opt_out"] = integer(1);
        }
        next["updated_at"] = json!(timestamp(at)?);
        out.jobs.push(task);
        out.job_updates.push(next);
    }
    out.settings_before = db::rows(
        &db,
        "SELECT * FROM settings WHERE key='discovery_requested'",
        [],
    )?;
    out.settings_after =
        vec![json!({"key":"discovery_requested","value":serde_json::to_string(&timestamp(at)?)?})];
    Ok(out)
}

/// Explicit human task fields only; analysis data, leases and stage remain worker-owned.
fn prepare_edit(config: &Config, action: &str, body: &Value) -> Result<Prepared> {
    if body.get("review_tokens").is_some() {
        crate::review_sessions::validate(config, body)?;
    } else if let Some(session) = body["review_session"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        crate::review_sessions::touch_session(config, session);
    }
    let ids = vids(&body["vids"])?;
    if action == "review-note"
        && body["note"]
            .as_str()
            .is_none_or(|s| s.chars().count() > 1000)
    {
        return Err(Error::new(400, "invalid_request", "备注最多 1000 字"));
    }
    let conn = db::open(&config.base.join("processing/processing.db"))?;
    let mut before = vec![];
    let mut after = vec![];
    for id in &ids {
        let row = db::rows(&conn, "SELECT * FROM tasks WHERE vid=?", [id])?
            .into_iter()
            .next()
            .ok_or_else(|| Error::conflict("视频已移出核对范围"))?;
        let mut next = row.clone();
        if action == "review-note" {
            next["note"] = body["note"].clone()
        } else {
            next["deferred"] = integer(if action == "review-defer" { 1 } else { 0 })
        }
        before.push(row);
        after.push(next);
    }
    Ok(Prepared {
        record_deltas: vec![],
        at: None,
        jobs: before,
        job_updates: after,
        settings_before: vec![],
        settings_after: vec![],
        guards: json!({}),
        result: json!({"ok":true,"vids":ids}),
        optional_rule: None,
        optional_restore: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use rusqlite::Connection;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn delivery(engine: &mut Engine, vids: &[&str]) -> (Value, Value) {
        let mut session = Value::Null;
        let mut tokens = json!({});
        for vid in vids {
            let page = crate::review_sessions::execute(engine, "review-page", json!({
                "session": session, "vid": vid
            })).unwrap();
            session = page["session"].clone();
            let row = page["rows"].as_array().unwrap().iter().find(|r| r["vid"] == *vid).unwrap();
            tokens[*vid] = row["review_token"].clone();
        }
        (session, tokens)
    }

    #[test]
    fn confirm_with_multiple_watermark_keys_persists_all_rules_and_requeues_handle_matches() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("review-multi-rule-{nanos}"));
        let base = root.join("base");
        let media = root.join("media");
        let inbox = media.join("pikpak/My Telegram");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        let v1_path = inbox.join("v1.mp4");
        let v2_path = inbox.join("v2.mp4");
        fs::write(&v1_path, b"video-1").unwrap();
        fs::write(&v2_path, b"video-2").unwrap();
        let s1 = fs::metadata(&v1_path).unwrap();
        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        drop(crate::store::Store::start(&config).unwrap());
        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch("CREATE TABLE videos(vid TEXT PRIMARY KEY,path TEXT);")
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v1', ?), ('v2', ?)",
                rusqlite::params![
                    v1_path.to_string_lossy().as_ref(),
                    v2_path.to_string_lossy().as_ref(),
                ],
            )
            .unwrap();
        drop(faces);
        let mut engine = crate::engine::Engine::open_preview(config.clone()).unwrap();
        let db = Connection::open(base.join("processing/processing.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE tasks(vid TEXT PRIMARY KEY,path TEXT,size INTEGER,mtime_ns TEXT,stage TEXT,retry_stage TEXT,text_attempts INTEGER,face_attempts INTEGER,next_retry INTEGER,priority INTEGER,is_new INTEGER,created_at REAL,updated_at REAL,data TEXT,manual INTEGER,deferred INTEGER,note TEXT);",
        )
        .unwrap();
        let m1 = json!({"key":"k1","kind":"account","platform":"unknown","token":"@YIZHIDINGMEI777","text":"@YIZHIDINGMEI777"});
        let m2 = json!({"key":"k2","kind":"account","platform":"unknown","token":"@DINGMEI777","text":"@DINGMEI777"});
        let d1 = json!({"ready":true,"kind":"conflict","watermark":{"candidates":[m1,m2]},"candidates":[]});
        let d2 = json!({"ready":true,"kind":"conflict","watermark":{"candidates":[{"key":"k3","kind":"text","platform":"unknown","token":"YIZHIDINGMEI777","text":"YIZHIDINGMEI777"}]},"candidates":[]});
        db.execute(
            "INSERT INTO tasks VALUES('v1',?,?,?,'review','',1,1,0,0,1,1,1,?,0,0,'')",
            rusqlite::params![
                v1_path.to_string_lossy().as_ref(),
                s1.len() as i64,
                files::mtime_ns(&s1),
                d1.to_string(),
            ],
        )
        .unwrap();
        let s2 = fs::metadata(&v2_path).unwrap();
        db.execute(
            "INSERT INTO tasks VALUES('v2',?,?,?,'review','',1,1,0,0,1,1,1,?,0,0,'')",
            rusqlite::params![
                v2_path.to_string_lossy().as_ref(),
                s2.len() as i64,
                files::mtime_ns(&s2),
                d2.to_string(),
            ],
        )
        .unwrap();
        drop(db);
        fs::write(
            base.join("watermarks/sources.json"),
            json!({
                "v1": {"path": v1_path, "size": s1.len(), "mtime_ns": files::mtime_ns(&s1)},
                "v2": {"path": v2_path, "size": s2.len(), "mtime_ns": files::mtime_ns(&s2)},
            })
            .to_string(),
        )
        .unwrap();
        let (session, tokens) = delivery(&mut engine, &["v1"]);
        let result = crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "vids": ["v1"],
                "creator": "一只顶美",
                "source": "review",
                "review_session": session, "review_tokens": tokens,
                "source_id": "conflict:wm:yizhidingmei777",
                "watermark_keys": ["k1", "k2"],
                "fingerprints": {
                    "v1": {"path": v1_path, "size": s1.len(), "mtime_ns": files::mtime_ns(&s1)}
                }
            }),
        )
        .unwrap();
        assert!(result.get("rule_warning").is_none(), "expected both rules saved cleanly: {result}");
        let (_, mappings) = read(&config, "watermarks/mappings.json", json!({})).unwrap();
        assert_eq!(mappings["k1"]["creator"], "一只顶美");
        assert_eq!(mappings["k2"]["creator"], "一只顶美");
        let db2 = Connection::open(base.join("processing/processing.db")).unwrap();
        let v2_stage: String = db2
            .query_row("SELECT stage FROM tasks WHERE vid='v2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v2_stage, "queued");
        drop(db2);
        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn confirm_partial_batch_watermark_keys_and_409_guards() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("review-partial-rule-{nanos}"));
        let base = root.join("base");
        let media = root.join("media");
        let inbox = media.join("pikpak/My Telegram/From-马里奥小屋");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/ComerZZ")).unwrap();
        fs::create_dir_all(media.join("pikpak/channels/MarioBase")).unwrap();

        let ledger = root.join("ledger.db");
        let peach = Connection::open(&ledger).unwrap();
        peach
            .execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql"))
            .unwrap();

        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger,
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: Some(root.clone()),
            parity_root: None,
        };
        drop(crate::store::Store::start(&config).unwrap());
        let jobs = crate::processing_scheduler::open_or_init(&config).unwrap();

        let add_vid = |vid: &str, name: &str, cands: Value, asset_id: i64| {
            let p = inbox.join(name);
            fs::write(&p, vid.as_bytes()).unwrap();
            let meta = fs::metadata(&p).unwrap();
            let p_str = p.to_string_lossy().to_string();
            let mtime = files::mtime_ns(&meta);
            let sz = meta.len() as i64;
            faces
                .execute(
                    "INSERT INTO videos(vid, path, name, collection) VALUES(?,?,?,?)",
                    rusqlite::params![vid, p_str, name, inbox.to_string_lossy().to_string()],
                )
                .unwrap();
            peach
                .execute(
                    "INSERT INTO asset(id,location,path,name,medium,size) VALUES(?,'local',?,?,'video',?)",
                    rusqlite::params![asset_id, crate::metadata::win(&config, &p_str), name, sz],
                )
                .unwrap();
            let data = json!({
                "kind": "none",
                "ready": true,
                "text_complete": true,
                "face_complete": true,
                "watermark": {
                    "vid": vid,
                    "path": p_str,
                    "size": meta.len(),
                    "mtime_ns": mtime,
                    "status": "done",
                    "pipeline": "paddleocr-test-v2",
                    "candidates": cands,
                },
                "face": {"matches": []},
                "folder": [],
                "text_candidates": [],
                "candidates": []
            });
            jobs.execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,note,data)
                 VALUES(?,?,?,?,?,'review','','b1',1.0,1.0,0,0,'',?)",
                rusqlite::params![vid, p_str, name, sz, mtime, data.to_string()],
            )
            .unwrap();
        };

        let k_comer = "a".repeat(64);
        let k_tg = "b".repeat(64);
        let k_comer_lower = "c".repeat(64);
        let k_ch_text = "d".repeat(64);

        add_vid(
            "v1",
            "clip1.mp4",
            json!([
                {"key": &k_comer, "text": "ComerZZ", "token": "ComerZZ", "kind": "text", "platform": "unknown", "frames": 5, "score": 0.96},
                {"key": &k_tg, "text": "t.me/MarioBase", "token": "MarioBase", "kind": "account", "platform": "Telegram", "frames": 4, "score": 0.95}
            ]),
            1,
        );
        add_vid(
            "v2",
            "clip2.mp4",
            json!([
                {"key": &k_comer, "text": "ComerZZ", "token": "ComerZZ", "kind": "text", "platform": "unknown", "frames": 3, "score": 0.94}
            ]),
            2,
        );
        // v3 has NO k_comer mark at all (partial 2/3 batch)
        add_vid(
            "v3",
            "clip3.mp4",
            json!([
                {"key": &k_tg, "text": "t.me/MarioBase", "token": "MarioBase", "kind": "account", "platform": "Telegram", "frames": 4, "score": 0.95}
            ]),
            3,
        );
        // v4 is in review with lowercase Comerzz -> should be requeued when k_comer is saved
        add_vid(
            "v4",
            "clip4.mp4",
            json!([
                {"key": &k_comer_lower, "text": "Comerzz", "token": "Comerzz", "kind": "text", "platform": "unknown", "frames": 4, "score": 0.95}
            ]),
            4,
        );
        // v_ch is for testing channel confirmation with watermark_keys
        add_vid(
            "v_ch",
            "clip_ch.mp4",
            json!([
                {"key": &k_ch_text, "text": "MarioText", "token": "MarioText", "kind": "text", "platform": "unknown", "frames": 4, "score": 0.95}
            ]),
            5,
        );
        drop(peach);
        drop(faces);
        drop(jobs);

        let mut engine = Engine::open_preview(config.clone()).unwrap();

        let (session, tokens) = delivery(&mut engine, &["v1", "v2", "v3"]);
        // 1. Key absent from every selected vid -> 409 conflict
        let missing_err = crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "creator": "ComerZZ",
                "target_kind": "person",
                "source": "review",
                "review_session": session, "review_tokens": tokens,
                "vids": ["v1", "v2", "v3"],
                "watermark_keys": ["nonexistent_key"]
            }),
        )
        .unwrap_err();
        assert_eq!(missing_err.status, 409, "expected 409 for missing key: {missing_err:?}");

        // 2. Telegram mark -> 409 conflict
        let tg_err = crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "creator": "ComerZZ",
                "target_kind": "person",
                "source": "review",
                "review_session": session, "review_tokens": tokens,
                "vids": ["v1", "v2", "v3"],
                "watermark_keys": [&k_tg]
            }),
        )
        .unwrap_err();
        assert_eq!(tg_err.status, 409, "expected 409 for Telegram key: {tg_err:?}");

        // 3. Partial-batch (2/3 selected vids carry k_comer) -> succeeds and saves mapping + requeues v4
        let partial_ok = crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "creator": "ComerZZ",
                "target_kind": "person",
                "source": "review",
                "review_session": session, "review_tokens": tokens,
                "vids": ["v1", "v2", "v3"],
                "watermark_keys": [&k_comer]
            }),
        )
        .unwrap();
        assert!(
            partial_ok.get("rule_warning").is_none(),
            "unexpected rule_warning: {partial_ok}"
        );
        let (_, mappings) = read(&config, "watermarks/mappings.json", json!({})).unwrap();
        assert_eq!(mappings[&k_comer]["creator"], "ComerZZ");
        let db_after = Connection::open(base.join("processing/processing.db")).unwrap();
        let v4_stage: String = db_after
            .query_row("SELECT stage FROM tasks WHERE vid='v4'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v4_stage, "queued");
        drop(db_after);

        let (session, tokens) = delivery(&mut engine, &["v_ch"]);
        // 4. target_kind="channel" never persists watermark rules even when requested
        let ch_ok = crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "creator": "MarioBase",
                "target_kind": "channel",
                "source": "review",
                "review_session": session, "review_tokens": tokens,
                "vids": ["v_ch"],
                "watermark_keys": [&k_ch_text]
            }),
        )
        .unwrap();
        assert!(ch_ok.get("rule_warning").is_none(), "unexpected rule_warning: {ch_ok}");
        let (_, mappings_after) = read(&config, "watermarks/mappings.json", json!({})).unwrap();
        assert!(mappings_after.get(&k_ch_text).is_none(), "channel must never write watermark mapping");

        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }
}
