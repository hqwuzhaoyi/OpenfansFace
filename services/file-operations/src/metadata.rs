//! Rename-only port of person-file-metadata.ts. Semantic fields change; stable IDs/OCR do not.
use crate::{
    config::Config,
    db, files,
    model::{Error, Plan, Result},
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactDocument {
    pub name: String,
    pub before_digest: Option<String>,
    pub after_digest: Option<String>,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub artifact_key: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub record_deltas: Vec<crate::record_store::RecordDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_documents: Vec<ArtifactDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces_delta: Option<db::Delta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs_delta: Option<db::Delta>,
}
pub fn win(config: &Config, path: &str) -> String {
    let prefix = format!("{}/pikpak/", config.media.display());
    match path.strip_prefix(&prefix) {
        Some(rest) => format!("R:\\media\\pikpak\\{}", rest.replace('/', "\\")),
        None => path.into(),
    }
}
pub fn mapped(config: &Config, value: &str, plan: &Plan) -> String {
    for file in &plan.files {
        if value == file.src {
            return file.dst.clone();
        }
        if value == win(config, &file.src) {
            return win(config, &file.dst);
        }
    }
    if plan.action == "merge-person" {
        return crate::person_merge::mapped(config, value, plan);
    }
    if ["rename-person", "delete-person"].contains(&plan.action.as_str()) {
        return crate::person_rename::mapped(config, value, plan);
    }
    value.into()
}
pub fn transform(config: &Config, value: &Value, plan: &Plan) -> Value {
    fn visit(config: &Config, v: &Value, key: &str, parent: &Value, plan: &Plan) -> Value {
        match v {
            Value::String(s) => {
                if ["vid", "original_vid"].contains(&key) {
                    return v.clone();
                }
                if [
                    "path",
                    "src",
                    "dst",
                    "win_dst",
                    "win_src",
                    "original_dst",
                    "canonical_dst",
                    "collection",
                    "root",
                ]
                .contains(&key)
                {
                    return json!(mapped(config, s, plan));
                }
                if key == "name"
                    && let Some(file) = plan.files.iter().find(|file| {
                        parent["vid"]
                            .as_str()
                            .is_some_and(|id| file.vids.iter().any(|v| v == id))
                            && Some(s.as_str())
                                == Path::new(&file.src).file_name().and_then(|v| v.to_str())
                    })
                {
                    return json!(Path::new(&file.dst).file_name().unwrap().to_string_lossy());
                }
                v.clone()
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| visit(config, item, "", &Value::Null, plan))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            visit(config, v, k, &Value::Object(map.clone()), plan),
                        )
                    })
                    .collect(),
            ),
            _ => v.clone(),
        }
    }
    visit(config, value, "", &Value::Null, plan)
}
pub fn registered_ids(config: &Config, src: &str) -> Result<Vec<String>> {
    let db = db::open(&config.base.join("faces.db"))?;
    let (_, history) = crate::person_registration::document(config, "archive-history.json", true)?;
    let (_, overrides) =
        crate::person_registration::document(config, "video-path-overrides.json", false)?;
    fn disk(config: &Config, path: &str) -> Option<String> {
        let normal = path.replace('\\', "/");
        if normal.split('/').any(|v| v == "..") {
            return None;
        }
        if normal.starts_with(&format!("{}/", config.media.display())) {
            return Some(normal);
        }
        normal
            .split_once("/media/pikpak/")
            .map(|(_, rest)| format!("{}/pikpak/{rest}", config.media.display()))
    }
    let mut ids = vec![];
    for row in db::rows(&db, "SELECT vid,path FROM videos ORDER BY vid", [])? {
        let id = row["vid"]
            .as_str()
            .ok_or_else(|| Error::conflict("视频记录缺少稳定编号"))?;
        let archived = history
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|r| r["vid"] == id && r["undone"] != true)
            .and_then(|r| r["win_dst"].as_str().or(r["dst"].as_str()));
        // Explicit current locations outrank historical canonical archive targets.
        let stored = overrides[id].as_str().or(archived).or(row["path"].as_str());
        let candidates: Vec<String> = stored
            .into_iter()
            .chain(std::iter::once(id))
            .filter_map(|p| disk(config, p))
            .collect();
        let actual = candidates
            .iter()
            .find(|p| Path::new(p).is_file())
            .or(candidates.first());
        if actual.is_some_and(|p| p == src) {
            ids.push(id.to_owned())
        }
    }
    Ok(ids)
}
pub fn apply_faces(config: &Config, plan: &Plan, before: &Snapshot) -> Result<Value> {
    match &before.faces_delta {
        Some(delta) => apply_delta_domain(config, plan, delta, false),
        None => Ok(json!({"skipped": true})),
    }
}
pub fn apply_jobs(config: &Config, plan: &Plan, before: &Snapshot) -> Result<Value> {
    match &before.jobs_delta {
        Some(delta) => apply_delta_domain(config, plan, delta, true),
        None => Ok(json!({"skipped": true})),
    }
}
pub fn bytes_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_digest(path: &Path) -> Result<Option<(String, u64)>> {
    let Some(raw) = files::read_optional(path)? else {
        return Ok(None);
    };
    let bytes = raw.as_bytes();
    Ok(Some((bytes_digest(bytes), bytes.len() as u64)))
}

pub fn artifact_dir(config: &Config, op_id: &str) -> std::path::PathBuf {
    config.state_dir().join("artifacts").join(op_id)
}

fn validate_artifact_rel_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    if name.is_empty()
        || !path
            .components()
            .all(|p| matches!(p, std::path::Component::Normal(_)))
    {
        return Err(Error::conflict("元数据文件名超出本地状态目录"));
    }
    Ok(())
}

pub fn stage_artifact(
    config: &Config,
    op_id: &str,
    artifact_key: &str,
    name: &str,
    after_value: &Value,
) -> Result<ArtifactDocument> {
    validate_artifact_rel_name(name)?;
    let target = config.base.join(name);
    let before_opt = files::read_optional(&target)?;
    let (before_digest, before_bytes) = match &before_opt {
        Some(raw) => (Some(bytes_digest(raw.as_bytes())), raw.len() as u64),
        None => (None, 0),
    };
    let after_vec = serde_json::to_vec_pretty(after_value)?;
    let after_digest = Some(bytes_digest(&after_vec));
    let after_bytes = after_vec.len() as u64;

    let dir = artifact_dir(config, op_id);
    fs::create_dir_all(&dir)?;
    if let Some(raw) = &before_opt {
        files::atomic_write(&dir.join(format!("{artifact_key}.before")), raw.as_bytes())?;
    }
    files::atomic_write(&dir.join(format!("{artifact_key}.after")), &after_vec)?;

    Ok(ArtifactDocument {
        name: name.to_owned(),
        before_digest,
        after_digest,
        before_bytes,
        after_bytes,
        artifact_key: artifact_key.to_owned(),
    })
}

pub fn apply_artifact(config: &Config, op_id: &str, art: &ArtifactDocument) -> Result<()> {
    validate_artifact_rel_name(&art.name)?;
    let target = config.base.join(&art.name);
    let current = file_digest(&target)?.map(|(d, _)| d);
    if current == art.after_digest {
        return Ok(());
    }
    if current != art.before_digest {
        return Err(Error::conflict("后台已更新记录，需核对恢复").at(target.display().to_string()));
    }
    let staged_path = artifact_dir(config, op_id).join(format!("{}.after", art.artifact_key));
    let bytes = fs::read(&staged_path).map_err(|_| {
        Error::conflict("缺少已暂存的分析结果文件，需核对恢复").at(staged_path.display().to_string())
    })?;
    if Some(bytes_digest(&bytes)) != art.after_digest {
        return Err(Error::conflict("已暂存的分析结果文件校验失败").at(staged_path.display().to_string()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    files::atomic_write(&target, &bytes)
}

pub fn inspect_artifact(config: &Config, art: &ArtifactDocument) -> Result<()> {
    validate_artifact_rel_name(&art.name)?;
    let target = config.base.join(&art.name);
    let current = file_digest(&target)?.map(|(d, _)| d);
    if current != art.before_digest && current != art.after_digest {
        return Err(Error::conflict("JSON 记录被外部修改，不能恢复").at(target.display().to_string()));
    }
    Ok(())
}

pub fn compensate_artifact(config: &Config, op_id: &str, art: &ArtifactDocument) -> Result<()> {
    validate_artifact_rel_name(&art.name)?;
    let target = config.base.join(&art.name);
    let current = file_digest(&target)?.map(|(d, _)| d);
    if current == art.before_digest {
        return Ok(());
    }
    if current != art.after_digest {
        return Err(Error::conflict("JSON 补偿遇到外部修改").at(target.display().to_string()));
    }
    if art.before_digest.is_some() {
        let staged_path = artifact_dir(config, op_id).join(format!("{}.before", art.artifact_key));
        let bytes = fs::read(&staged_path).map_err(|_| {
            Error::conflict("缺少已暂存的回退前文件，无法自动恢复")
                .at(staged_path.display().to_string())
        })?;
        if Some(bytes_digest(&bytes)) != art.before_digest {
            return Err(Error::conflict("已暂存的回退前文件校验失败").at(staged_path.display().to_string()));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        files::atomic_write(&target, &bytes)?;
    } else {
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        files::sync_parent(&target)?;
    }
    Ok(())
}

pub fn cleanup_artifacts(config: &Config, op_id: &str) {
    let _ = fs::remove_dir_all(artifact_dir(config, op_id));
    let _ = fs::remove_dir(config.state_dir().join("artifacts"));
}

/// Native receipts are transaction-local evidence, never merely an engine phase label.
/// Return true only when this domain is committed and its exact after-image still exists.
pub fn inspect_domain(config: &Config, plan: &Plan, before: &Snapshot, jobs: bool) -> Result<bool> {
    let delta = if jobs {
        &before.jobs_delta
    } else {
        &before.faces_delta
    };
    match delta {
        Some(delta) => inspect_delta_domain(config, plan, delta, jobs),
        None => Ok(false),
    }
}
pub fn inspect_documents(config: &Config, before: &Snapshot) -> Result<()> {
    if !before.record_deltas.is_empty() {
        let record_store = crate::record_store::JsonRecordStore::new(config.clone());
        record_store.inspect_deltas(&before.record_deltas)?;
    }
    for art in &before.artifact_documents {
        inspect_artifact(config, art)?;
    }
    Ok(())
}
pub fn compensate_domain(
    config: &Config,
    plan: &Plan,
    before: &Snapshot,
    jobs: bool,
) -> Result<()> {
    let delta = if jobs {
        &before.jobs_delta
    } else {
        &before.faces_delta
    };
    match delta {
        Some(delta) => compensate_delta_domain(config, plan, delta, jobs),
        None => Ok(()),
    }
}

fn domain_path(config: &Config, jobs: bool) -> std::path::PathBuf {
    config.base.join(if jobs {
        "processing/processing.db"
    } else {
        "faces.db"
    })
}
fn validate_delta_domain(delta: &db::Delta, jobs: bool) -> Result<()> {
    if delta.tables.iter().any(|t| {
        if jobs {
            !matches!(t.table, db::Table::Tasks | db::Table::Settings)
        } else {
            t.table != db::Table::Videos
        }
    }) {
        return Err(Error::conflict("本地事务包含错误的存储表"));
    }
    let expected = if jobs {
        db::Table::Tasks
    } else {
        db::Table::Videos
    };
    if delta
        .guards
        .iter()
        .any(|guard| !matches!(guard, db::Guard::LocalFiles { table, .. } | db::Guard::LocalIdentity { table, .. } if *table == expected))
    {
        return Err(Error::conflict("本地事务包含其他存储域的查询保护"));
    }
    Ok(())
}
fn apply_delta_domain(
    config: &Config,
    plan: &Plan,
    delta: &db::Delta,
    jobs: bool,
) -> Result<Value> {
    validate_delta_domain(delta, jobs)?;
    let mut conn = db::open(&domain_path(config, jobs))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    db::receipt_table(&tx)?;
    if db::receipt(&tx, &plan.id, &plan.version)?.is_some() {
        return Err(Error::conflict("本地事务已有回执"));
    }
    crate::delta::apply(&tx, delta)?;
    if jobs
        && matches!(
            plan.action.as_str(),
            "review-note"
                | "review-defer"
                | "review-restore"
                | "review-confirm-archive"
                | "auto-archive"
                | "archive-unarchive"
        )
    {
        let has_events: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='events')",
            [],
            |r| r.get(0),
        )?;
        if has_events {
            let now: f64 = tx.query_row("SELECT unixepoch('now','subsec')", [], |r| r.get(0))?;
            let (kind, message) = match plan.action.as_str() {
                "review-note" => ("note", "更新备注"),
                "review-defer" => ("defer", "暂时跳过"),
                "review-confirm-archive" => ("review_confirm_archived", "人工确认已直连归档"),
                "auto-archive" => ("auto_archived", "自动水印匹配已直接归档"),
                "archive-unarchive" => ("auto_unarchived", "已撤回归档并恢复待人工确认"),
                _ => ("restore", "恢复核对"),
            };
            for table in &delta.tables {
                if table.table == db::Table::Tasks {
                    for row in &table.after {
                        if let Some(vid) = row["vid"].as_str() {
                            tx.execute(
                                "INSERT INTO events(at,vid,kind,message) VALUES(?,?,?,?)",
                                params![now, vid, kind, message],
                            )?;
                        }
                    }
                }
            }
        }
    }
    let evidence = json!({"delta":delta});
    tx.execute(
        "INSERT INTO _face_admin_rust_commits VALUES(?,?,?)",
        params![plan.id, plan.version, serde_json::to_string(&evidence)?],
    )?;
    tx.commit()?;
    Ok(evidence)
}
fn inspect_delta_domain(
    config: &Config,
    plan: &Plan,
    delta: &db::Delta,
    jobs: bool,
) -> Result<bool> {
    validate_delta_domain(delta, jobs)?;
    let mut conn = db::open_readonly(&domain_path(config, jobs))?;
    let tx = conn.transaction()?;
    let receipt = db::receipt(&tx, &plan.id, &plan.version)?;
    let after = if let Some(receipt) = receipt {
        if receipt["delta"] != serde_json::to_value(delta)? {
            return Err(Error::conflict("本地事务快照不匹配"));
        }
        if !receipt["state"].is_null() && receipt["state"] != "rolled_back" {
            return Err(Error::conflict("本地事务状态未知"));
        }
        receipt["state"] != "rolled_back"
    } else {
        false
    };
    crate::delta::inspect(&tx, delta, after)?;
    Ok(after)
}
fn compensate_delta_domain(
    config: &Config,
    plan: &Plan,
    delta: &db::Delta,
    jobs: bool,
) -> Result<()> {
    if !inspect_delta_domain(config, plan, delta, jobs)? {
        return Ok(());
    }
    let mut conn = db::open(&domain_path(config, jobs))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut receipt = db::receipt(&tx, &plan.id, &plan.version)?
        .ok_or_else(|| Error::conflict("缺少本地事务回执"))?;
    if receipt["delta"] != serde_json::to_value(delta)? || receipt["state"] == "rolled_back" {
        return Err(Error::conflict("本地回执发生变化"));
    }
    crate::delta::restore(&tx, delta)?;
    receipt["state"] = json!("rolled_back");
    tx.execute(
        "UPDATE _face_admin_rust_commits SET data=? WHERE id=?",
        params![serde_json::to_string(&receipt)?, plan.id],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod guard_domain_tests {
    use super::*;
    fn local(table: db::Table) -> db::Guard {
        db::Guard::LocalFiles {
            table,
            vids: vec![],
            paths: vec![],
            before: vec![],
            after: vec![],
        }
    }
    #[test]
    fn local_transactions_reject_guards_for_other_stores() {
        for jobs in [false, true] {
            let expected = if jobs {
                db::Table::Tasks
            } else {
                db::Table::Videos
            };
            let other = if jobs {
                db::Table::Videos
            } else {
                db::Table::Tasks
            };
            let mut delta = db::Delta {
                tables: vec![],
                guards: vec![local(expected)],
            };
            validate_delta_domain(&delta, jobs).unwrap();
            for guard in [
                local(other),
                local(db::Table::Settings),
                db::Guard::AssetPath {
                    path: "a".into(),
                    before: vec![],
                    after: vec![],
                },
                db::Guard::CreatorName {
                    kind: "creator".into(),
                    canonical: "a".into(),
                    normalized: "a".into(),
                    before: vec![],
                    after: vec![],
                },
                db::Guard::CreatorCanonical {
                    canonical: "a".into(),
                    before: vec![],
                    after: vec![],
                },
                db::Guard::AssetLinks {
                    asset_id: json!({"$integer":"1"}),
                    before: vec![],
                    after: vec![],
                },
            ] {
                delta.guards = vec![guard];
                assert!(validate_delta_domain(&delta, jobs).is_err());
            }
        }
    }
}
