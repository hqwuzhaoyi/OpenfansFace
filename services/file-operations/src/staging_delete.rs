//! Irreversible staged-file disposal under the shared Engine/Store/write authority.
//! Per-item snapshots and native store receipts are durable before unlink. Never compensate bytes.
use crate::{
    config::Config,
    db,
    engine::Engine,
    files::{self, PinnedDelete, WriteGate},
    ledger, metadata,
    model::{
        self, AffectedStores, Error, ExecutionIntent, FailurePolicy, FileMove, Plan, Request,
        Result, SelectedFile, hash,
    },
    native::DomainSnapshot,
    person_registration as registration, staging,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
};
#[derive(Clone, Serialize, Deserialize)]
struct Item {
    proof: Value,
    origin: Value,
    domain: DomainSnapshot,
}
pub fn action(value: &str) -> bool {
    matches!(value, "delete-staged" | "clear-staging")
}
pub fn confirmation(action: &str) -> &'static str {
    if action == "clear-staging" {
        "清空回收站"
    } else {
        "永久删除"
    }
}
pub fn validate(r: &Request) -> Result<()> {
    model::validate_id(&r.id)?;
    if !action(&r.action)
        || !r.person.is_empty()
        || !r.filename.is_empty()
        || r.target_person.is_some()
        || r.target_folder.is_some()
        || r.payload.is_some()
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "永久删除不接受目标或自定义执行参数",
        ));
    }
    if (r.action == "clear-staging" && !r.files.is_empty())
        || (r.action == "delete-staged" && (r.files.is_empty() || r.files.len() > 500))
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "请选择 1–500 个文件；清空范围由服务器完整扫描",
        ));
    }
    Ok(())
}
/// Strict scan is intentionally separate from paginated list; special/incomplete entries fail closed.
pub fn scan(config: &Config) -> Result<Vec<SelectedFile>> {
    let root = staging::root(config);
    let mut pending = vec![root.clone()];
    let mut rows = BTreeMap::new();
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if dir == root && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::from(e).at(dir.display().to_string())),
        };
        files::parent_identity(&dir.join("probe").to_string_lossy())?;
        for entry in entries {
            let p = entry?.path();
            count += 1;
            if count > 100_000 {
                return Err(Error::new(
                    413,
                    "scan_limit",
                    "暂存区超出完整扫描限制，不能清空",
                ));
            }
            let stat = p.symlink_metadata()?;
            let path = p
                .to_str()
                .ok_or_else(|| Error::conflict("暂存区包含无法显示的文件名"))?
                .to_owned();
            if stat.is_symlink() || (!stat.is_dir() && !stat.is_file()) {
                return Err(Error::conflict("暂存区含符号链接或特殊条目，不能安全清空").at(path));
            }
            if stat.is_dir() {
                pending.push(p);
            } else {
                rows.insert(
                    path.clone(),
                    SelectedFile {
                        vid: path.clone(),
                        version: files::fingerprint(&path, &stat),
                        path,
                    },
                );
            }
        }
    }
    Ok(rows.into_values().collect())
}
fn legacy_guard(config: &Config) -> Result<()> {
    let directory = config.base.join("staging-operations");
    let entries = match fs::read_dir(&directory) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            return Err(Error::conflict("旧暂存回执目录无效"));
        };
        model::validate_id(id)?;
        let (raw, v) = registration::document(
            config,
            &format!("staging-operations/{id}/operation.json"),
            false,
        )?;
        if raw.is_none()
            || !matches!(v["state"].as_str(), Some("preview" | "finished"))
            || v["result"]["status"] == "recovery_needed"
        {
            return Err(Error::new(
                503,
                "legacy_recovery_required",
                "存在旧暂存操作未核对，禁止新永久删除",
            )
            .at(entry.path().display().to_string()));
        }
    }
    Ok(())
}
fn table_delta(
    table: db::Table,
    rows: Vec<Value>,
    after: Vec<Value>,
    paths: Vec<String>,
    vids: Vec<String>,
) -> db::Delta {
    db::Delta {
        tables: vec![db::TableDelta {
            table,
            key_columns: vec!["vid".into()],
            scope: rows.iter().map(|r| json!({"vid":r["vid"]})).collect(),
            before: rows.clone(),
            after: after.clone(),
        }],
        guards: vec![db::Guard::LocalFiles {
            table,
            paths,
            vids,
            before: rows,
            after,
        }],
    }
}

fn matches_history(config: &Config, file: &FileMove, row: &Value) -> bool {
    row["staged_path"] == file.src
        || row["dst"] == file.src
        || row["win_dst"] == metadata::win(config, &file.src)
}
/// Only affected records enter the preview hash. Background health/queue work on other
/// videos must neither invalidate a confirmation nor be overwritten by its saved snapshot.
fn projection(config: &Config, file: &FileMove, name: &str, value: &Value) -> Result<Value> {
    if name == "archive-history.json" {
        return Ok(Value::Array(
            value
                .as_array()
                .ok_or_else(|| Error::conflict("归档历史格式无效"))?
                .iter()
                .filter(|r| matches_history(config, file, r))
                .cloned()
                .collect(),
        ));
    }
    let map = value
        .as_object()
        .ok_or_else(|| Error::conflict("暂存元数据格式无效"))?;
    let mut selected = serde_json::Map::new();
    match name {
        "staging-origins.json" => {
            if let Some(v) = map.get(&file.src) {
                selected.insert(file.src.clone(), v.clone());
            }
        }
        "video-health.json" => {
            if let Some(records) = map.get("records") {
                for (id, row) in records
                    .as_object()
                    .ok_or_else(|| Error::conflict("体检记录格式无效"))?
                {
                    if row["path"] == file.src || row["path"] == metadata::win(config, &file.src) {
                        selected.insert(id.clone(), row.clone());
                    }
                }
            }
        }
        "video-path-overrides.json" => {
            for (id, path) in map {
                if file.vids.contains(id)
                    || *path == file.src
                    || *path == metadata::win(config, &file.src)
                {
                    selected.insert(id.clone(), path.clone());
                }
            }
        }
        _ => return Err(Error::conflict("未知暂存 JSON 记录")),
    }
    Ok(Value::Object(selected))
}
fn document_state(
    config: &Config,
    file: &FileMove,
    doc: &metadata::Document,
) -> Result<(Option<String>, Value, Value, Value)> {
    let (raw, value) =
        registration::document(config, &doc.name, doc.name == "archive-history.json")?;
    let before: Value = serde_json::from_str(
        doc.before
            .as_deref()
            .ok_or_else(|| Error::conflict("缺少 JSON 原值"))?,
    )?;
    let after: Value = serde_json::from_str(
        doc.after
            .as_deref()
            .ok_or_else(|| Error::conflict("缺少 JSON 结果"))?,
    )?;
    let current = projection(config, file, &doc.name, &value)?;
    if current != before && current != after {
        return Err(Error::conflict("相关暂存记录被修改，保留恢复状态").at(&doc.name));
    }
    Ok((raw, value, current, after))
}
fn inspect_document(config: &Config, file: &FileMove, doc: &metadata::Document) -> Result<()> {
    document_state(config, file, doc).map(|_| ())
}
fn apply_document(config: &Config, file: &FileMove, doc: &metadata::Document) -> Result<()> {
    let (raw, mut value, current, after) = document_state(config, file, doc)?;
    if current == after {
        return Ok(());
    }
    if doc.name == "archive-history.json" {
        let mut replacements = after
            .as_array()
            .ok_or_else(|| Error::conflict("归档记录恢复格式无效"))?
            .iter();
        for row in value.as_array_mut().unwrap() {
            if matches_history(config, file, row) {
                *row = replacements
                    .next()
                    .ok_or_else(|| Error::conflict("归档记录范围变化"))?
                    .clone();
            }
        }
        if replacements.next().is_some() {
            return Err(Error::conflict("归档记录数量变化"));
        }
    } else {
        let target = if doc.name == "video-health.json" {
            &mut value["records"]
        } else {
            &mut value
        };
        let map = target
            .as_object_mut()
            .ok_or_else(|| Error::conflict("暂存记录恢复格式无效"))?;
        for key in current.as_object().unwrap().keys() {
            map.remove(key);
        }
        map.extend(after.as_object().unwrap().clone());
    }
    metadata::apply_document(
        config,
        &metadata::Document {
            name: doc.name.clone(),
            before: raw,
            after: Some(serde_json::to_string_pretty(&value)?),
        },
    )
}
struct PlanContext {
    faces_videos: Vec<Value>,
    faces_by_vid: HashMap<String, Vec<usize>>,
    faces_by_path: HashMap<String, Vec<usize>>,
    jobs_conn: Option<rusqlite::Connection>,
    ledger_conn: Option<rusqlite::Connection>,
    history: Vec<Value>,
    history_by_staged_path: HashMap<String, Vec<usize>>,
    history_by_dst: HashMap<String, Vec<usize>>,
    history_by_win_dst: HashMap<String, Vec<usize>>,
    health_records: serde_json::Map<String, Value>,
    health_by_path: HashMap<String, Vec<String>>,
    overrides: serde_json::Map<String, Value>,
    overrides_by_path: HashMap<String, Vec<String>>,
}

impl PlanContext {
    fn load(config: &Config) -> Result<Self> {
        let faces_conn = db::open(&config.base.join("faces.db"))?;
        let faces_videos = db::rows(&faces_conn, "SELECT * FROM videos ORDER BY vid", [])?;
        let mut faces_by_vid: HashMap<String, Vec<usize>> = HashMap::new();
        let mut faces_by_path: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, row) in faces_videos.iter().enumerate() {
            if let Some(vid) = row["vid"].as_str() {
                faces_by_vid.entry(vid.to_owned()).or_default().push(idx);
            }
            if let Some(path) = row["path"].as_str() {
                faces_by_path.entry(path.to_owned()).or_default().push(idx);
            }
        }

        let jobs_path = config.base.join("processing/processing.db");
        let jobs_conn = if jobs_path.exists() {
            Some(db::open(&jobs_path)?)
        } else {
            None
        };
        let ledger_conn = db::open(&config.ledger).ok();

        let (_, history_val) = registration::document(config, "archive-history.json", true)?;
        let history = match history_val {
            Value::Array(items) => items,
            _ => return Err(Error::conflict("归档历史格式无效")),
        };
        let mut history_by_staged_path: HashMap<String, Vec<usize>> = HashMap::new();
        let mut history_by_dst: HashMap<String, Vec<usize>> = HashMap::new();
        let mut history_by_win_dst: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, row) in history.iter().enumerate() {
            if let Some(s) = row["staged_path"].as_str() {
                history_by_staged_path.entry(s.to_owned()).or_default().push(idx);
            }
            if let Some(s) = row["dst"].as_str() {
                history_by_dst.entry(s.to_owned()).or_default().push(idx);
            }
            if let Some(s) = row["win_dst"].as_str() {
                history_by_win_dst.entry(s.to_owned()).or_default().push(idx);
            }
        }

        let (_, mut health_val) = registration::document(config, "video-health.json", false)?;
        let health_records = match health_val.get_mut("records") {
            Some(v) => std::mem::take(
                v.as_object_mut()
                    .ok_or_else(|| Error::conflict("体检记录格式无效"))?,
            ),
            None => serde_json::Map::new(),
        };
        let mut health_by_path: HashMap<String, Vec<String>> = HashMap::new();
        for (id, row) in &health_records {
            if let Some(p) = row["path"].as_str() {
                health_by_path.entry(p.to_owned()).or_default().push(id.clone());
            }
        }

        let (_, overrides_val) =
            registration::document(config, "video-path-overrides.json", false)?;
        let overrides = match overrides_val {
            Value::Object(map) => map,
            _ => return Err(Error::conflict("暂存元数据格式无效")),
        };
        let mut overrides_by_path: HashMap<String, Vec<String>> = HashMap::new();
        for (id, path) in &overrides {
            if let Some(p) = path.as_str() {
                overrides_by_path.entry(p.to_owned()).or_default().push(id.clone());
            }
        }

        Ok(Self {
            faces_videos,
            faces_by_vid,
            faces_by_path,
            jobs_conn,
            ledger_conn,
            history,
            history_by_staged_path,
            history_by_dst,
            history_by_win_dst,
            health_records,
            health_by_path,
            overrides,
            overrides_by_path,
        })
    }
}

fn domain(
    config: &Config,
    file: &FileMove,
    operation: &str,
    origins: &Value,
    ctx: &mut PlanContext,
) -> Result<DomainSnapshot> {
    let win_src = metadata::win(config, &file.src);
    let paths = vec![file.src.clone(), win_src.clone()];

    let mut face_indices = BTreeSet::new();
    for v in &file.vids {
        if let Some(indices) = ctx.faces_by_vid.get(v) {
            face_indices.extend(indices.iter().copied());
        }
    }
    for p in &paths {
        if let Some(indices) = ctx.faces_by_path.get(p) {
            face_indices.extend(indices.iter().copied());
        }
    }
    let videos: Vec<Value> = face_indices
        .into_iter()
        .map(|idx| ctx.faces_videos[idx].clone())
        .collect();
    let faces_delta = table_delta(
        db::Table::Videos,
        videos.clone(),
        videos,
        paths.clone(),
        file.vids.clone(),
    );

    let jobs_delta = if let Some(conn) = &ctx.jobs_conn {
        let mut by_vid = BTreeMap::new();
        for p in &paths {
            for r in db::rows(conn, "SELECT * FROM tasks WHERE path=?", [p])? {
                if let Some(vid) = r["vid"].as_str() {
                    by_vid.insert(vid.to_owned(), r);
                }
            }
        }
        for v in &file.vids {
            for r in db::rows(conn, "SELECT * FROM tasks WHERE vid=?", [v])? {
                if let Some(vid) = r["vid"].as_str() {
                    by_vid.insert(vid.to_owned(), r);
                }
            }
        }
        let rows: Vec<Value> = by_vid.into_values().collect();
        let after = rows
            .iter()
            .map(|r| {
                let mut r = r.clone();
                r["stage"] = json!("excluded");
                r["mtime_ns"] = json!("0");
                r
            })
            .collect();
        Some(table_delta(
            db::Table::Tasks,
            rows,
            after,
            paths.clone(),
            file.vids.clone(),
        ))
    } else {
        None
    };

    let mut documents = Vec::with_capacity(4);

    // archive-history.json
    {
        let mut candidates = BTreeSet::new();
        if let Some(indices) = ctx.history_by_staged_path.get(&file.src) {
            candidates.extend(indices.iter().copied());
        }
        for p in &paths {
            if let Some(indices) = ctx.history_by_dst.get(p) {
                candidates.extend(indices.iter().copied());
            }
            if let Some(indices) = ctx.history_by_win_dst.get(p) {
                candidates.extend(indices.iter().copied());
            }
        }
        let before_rows: Vec<Value> = candidates
            .iter()
            .map(|&i| &ctx.history[i])
            .filter(|r| matches_history(config, file, r))
            .cloned()
            .collect();
        for &i in &candidates {
            let row = &mut ctx.history[i];
            if row["staged_path"] == file.src {
                row["staged_state"] = json!("deleted");
                row["last_staging_operation"] = json!(operation);
            } else if paths
                .iter()
                .any(|p| row["dst"] == *p || row["win_dst"] == *p)
            {
                row["file_state"] = json!("deleted");
                row["last_staging_operation"] = json!(operation);
            }
        }
        let after_rows: Vec<Value> = candidates
            .iter()
            .map(|&i| &ctx.history[i])
            .filter(|r| matches_history(config, file, r))
            .cloned()
            .collect();
        documents.push(metadata::Document {
            name: "archive-history.json".into(),
            before: Some(serde_json::to_string(&Value::Array(before_rows))?),
            after: Some(serde_json::to_string(&Value::Array(after_rows))?),
        });
    }

    // video-health.json
    {
        let mut keys = BTreeSet::new();
        for p in &paths {
            if let Some(ids) = ctx.health_by_path.get(p) {
                keys.extend(ids.iter().cloned());
            }
        }
        let mut before_map = serde_json::Map::new();
        let mut after_map = serde_json::Map::new();
        for id in keys {
            if let Some(row) = ctx.health_records.get_mut(&id) {
                before_map.insert(id.clone(), row.clone());
                row["status"] = json!("missing");
                row["detail"] = json!("文件已从回收站永久删除。");
                row["hidden"] = json!(false);
                after_map.insert(id, row.clone());
            }
        }
        documents.push(metadata::Document {
            name: "video-health.json".into(),
            before: Some(serde_json::to_string(&Value::Object(before_map))?),
            after: Some(serde_json::to_string(&Value::Object(after_map))?),
        });
    }

    // staging-origins.json
    {
        let mut before_map = serde_json::Map::new();
        let mut after_entry = match origins.as_object().and_then(|m| m.get(&file.src)) {
            Some(entry) => {
                if !entry.is_object() {
                    return Err(Error::conflict("暂存来源记录格式无效").at(&file.src));
                }
                before_map.insert(file.src.clone(), entry.clone());
                entry.clone()
            }
            None => json!({"source":"unknown","original_path":null}),
        };
        after_entry["deleted_by"] = json!(operation);
        let mut after_map = serde_json::Map::new();
        after_map.insert(file.src.clone(), after_entry);
        documents.push(metadata::Document {
            name: "staging-origins.json".into(),
            before: Some(serde_json::to_string(&Value::Object(before_map))?),
            after: Some(serde_json::to_string(&Value::Object(after_map))?),
        });
    }

    // video-path-overrides.json
    {
        let mut keys = BTreeSet::new();
        for id in &file.vids {
            if ctx.overrides.contains_key(id) {
                keys.insert(id.clone());
            }
        }
        for p in &paths {
            if let Some(ids) = ctx.overrides_by_path.get(p) {
                keys.extend(ids.iter().cloned());
            }
        }
        let mut selected = serde_json::Map::new();
        for id in keys {
            if let Some(val) = ctx.overrides.get(&id) {
                selected.insert(id, val.clone());
            }
        }
        let serialized = Some(serde_json::to_string(&Value::Object(selected))?);
        documents.push(metadata::Document {
            name: "video-path-overrides.json".into(),
            before: serialized.clone(),
            after: serialized,
        });
    }

    let ledger = ctx
        .ledger_conn
        .as_ref()
        .and_then(|conn| {
            (|| -> Result<ledger::Delta> {
                let assets = db::rows(
                    conn,
                    "SELECT * FROM asset WHERE path=? ORDER BY id",
                    [&win_src],
                )?;
                if assets.len() > 1 {
                    return Err(Error::conflict("暂存路径对应多条 Peach 记录").at(&file.src));
                }
                let after: Vec<_> = assets
                    .iter()
                    .map(|a| {
                        let mut a = a.clone();
                        if a["disposal"].is_null() {
                            a["disposal"] = json!("trash");
                        }
                        a
                    })
                    .collect();
                let mut guards = vec![db::Guard::AssetPath {
                    path: win_src,
                    before: assets.clone(),
                    after: after.clone(),
                }];
                for asset in &assets {
                    let links = db::rows(
                        conn,
                        "SELECT * FROM asset_entity WHERE asset_id=? ORDER BY entity_id,role,source",
                        [db::integer(&asset["id"])?],
                    )?;
                    guards.push(db::Guard::AssetLinks {
                        asset_id: asset["id"].clone(),
                        before: links.clone(),
                        after: links,
                    });
                }
                Ok(ledger::Delta {
                    changes: db::Delta {
                        tables: vec![db::TableDelta {
                            table: db::Table::Asset,
                            key_columns: vec!["id".into()],
                            scope: assets.iter().map(|a| json!({"id":a["id"]})).collect(),
                            before: assets,
                            after,
                        }],
                        guards,
                    },
                    creators: vec![],
                })
            })()
            .ok()
        });

    Ok(DomainSnapshot {
        metadata: metadata::Snapshot {
            documents,
            record_deltas: vec![],
            artifact_documents: vec![],
            videos: vec![],
            jobs: vec![],
            faces_delta: Some(faces_delta),
            jobs_delta,
        },
        ledger,
    })
}
pub fn plan(config: &Config, request: Request) -> Result<Plan> {
    validate(&request)?;
    legacy_guard(config)?;
    let selected = if request.action == "clear-staging" {
        scan(config)?
    } else {
        request.files.clone()
    };
    if selected.is_empty() {
        return Err(Error::conflict("暂存区没有可操作文件"));
    }
    let (_, origins) = registration::document(config, "staging-origins.json", false)?;
    let index = registration::SourceIndex::load(
        config,
        &selected.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
    )?;
    let mut ctx = PlanContext::load(config)?;
    let mut items = vec![];
    let mut files = vec![];
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    let mut snapshot_bytes = 0usize;
    for chosen in selected {
        if !seen.insert(chosen.path.clone()) {
            return Err(Error::conflict("重复选择暂存文件"));
        }
        let pinned = PinnedDelete::open(config, &chosen.path, None)?;
        let proof = pinned.proof()?;
        pinned.verify(&proof)?;
        if proof["version"] != chosen.version {
            return Err(Error::conflict("暂存文件已变化").at(&chosen.path));
        }
        let stat = fs::symlink_metadata(&chosen.path)?;
        // Resolve only actual staged locations. Origin audit IDs may point at canonical duplicates.
        let file = FileMove {
            src: chosen.path.clone(),
            dst: String::new(),
            vids: index.ids_for_path(&chosen.path),
            version: chosen.version,
            size: stat.len(),
        };
        total = total
            .checked_add(file.size)
            .ok_or_else(|| Error::conflict("总大小溢出"))?;
        let item = Item {
            proof,
            origin: staging::origin(config, &file.src, &origins)?,
            domain: domain(config, &file, &request.id, &origins, &mut ctx)?,
        };
        snapshot_bytes = snapshot_bytes
            .saturating_add(serde_json::to_vec(&item)?.len())
            .saturating_add(serde_json::to_vec(&file)?.len());
        if snapshot_bytes > 64 * 1024 * 1024 {
            return Err(Error::new(
                413,
                "scope_too_large",
                "删除恢复材料超过 64 MiB，请分批处理",
            ));
        }
        items.push(item);
        files.push(file);
    }
    let data = json!({"items":items,"confirmation":confirmation(&request.action)});
    if serde_json::to_vec(&data)?.len() > 64 * 1024 * 1024 {
        return Err(Error::new(
            413,
            "scope_too_large",
            "删除恢复材料超过 64 MiB，请分批处理",
        ));
    }
    let mut plan = Plan {
        id: request.id.clone(),
        action: request.action.clone(),
        person: String::new(),
        target_person: String::new(),
        request,
        files,
        total_bytes: total,
        directories: vec![],
        ledger_version: hash(&items.iter().map(|i| &i.domain.ledger).collect::<Vec<_>>()),
        metadata_version: hash(&items.iter().map(|i| &i.domain.metadata).collect::<Vec<_>>()),
        version: String::new(),
        execution: Some(ExecutionIntent {
            scopes: vec![],
            failure_policy: FailurePolicy::StopIrreversible,
            stores: AffectedStores {
                faces: true,
                jobs: config.base.join("processing/processing.db").exists(),
                ledger: true,
            },
            data,
            result: json!({}),
        }),
    };
    plan.version = hash(&plan);
    Ok(plan)
}
fn items(plan: &Plan) -> Result<Vec<Item>> {
    Ok(serde_json::from_value(
        plan.execution
            .as_ref()
            .ok_or_else(|| Error::conflict("缺少不可逆计划"))?
            .data["items"]
            .clone(),
    )?)
}
fn subplan(plan: &Plan, index: usize) -> Plan {
    let mut p = plan.clone();
    p.id = format!("{}:delete:{}", plan.id, index);
    p.files = vec![plan.files[index].clone()];
    p
}
fn event(engine: &mut Engine, plan: &Plan, index: usize, phase: &str, extra: Value) -> Result<()> {
    let mut v = json!({"file_index":index,"src":plan.files[index].src,"irreversible":true});
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().cloned().unwrap_or_default());
    engine.store.step(&plan.id, "running", phase, v)
}
fn finished(engine: &mut Engine, plan: &Plan) -> Result<Value> {
    let mut rows = vec![];
    let mut done = 0;
    let mut failed = 0;
    for (index, file) in plan.files.iter().enumerate() {
        let step = engine.store.latest_file_step(&plan.id, index)?;
        let phase = step
            .as_ref()
            .and_then(|s| s["state"].as_str())
            .unwrap_or("not_started");
        if phase == "complete" {
            done += 1;
        }
        if phase == "failed" {
            failed += 1;
        }
        rows.push(json!({"file_index":index,"src":file.src,"status":phase,"error":step.as_ref().and_then(|s|s.get("error")),"irreversible":phase=="complete"}));
    }
    let result = json!({"id":plan.id,"ok":done==plan.files.len(),"action":plan.action,"status":if done==plan.files.len(){"complete"}else{"partial"},"changed":done,"completed":done,"failed":failed,"total":plan.files.len(),"remaining":plan.files.len()-done,"files":rows,"warning":if done>0{Some("已删除的文件内容不可恢复")}else{None}});
    engine.store.complete(plan, &result)?;
    Ok(result)
}
pub fn apply(engine: &mut Engine, plan: &Plan, gate: WriteGate) -> Result<Value> {
    let fresh = match self::plan(&engine.config, plan.request.clone()) {
        Ok(p) => p,
        Err(e) => {
            gate.release()?;
            return Err(e);
        }
    };
    if fresh.metadata_version != plan.metadata_version || fresh.files != plan.files {
        gate.release()?;
        return Err(Error::conflict(
            "暂存范围、相关记录或权限已变化，请重新预览",
        ));
    }
    if let Err(e) = engine.store.admit(
        plan,
        json!({"schema":"staging-delete-v1","gate":gate.evidence()?,"items":items(plan)?}),
    ) {
        let failure = Error::new(
            503,
            "recovery_required",
            format!("删除意图持久化结果未知：{e}"),
        );
        let _ = engine.store.fail(&plan.id, &failure, true);
        return Err(failure);
    }
    let outcome = run(engine, plan, gate, false);
    if let Err(error) = &outcome {
        // Journal/receipt failures can occur outside the item loop. Do not strand a
        // finished worker in a misleading running state; keep its admitted gate.
        if engine
            .store
            .get(&plan.id)?
            .is_some_and(|record| record.status != "complete")
        {
            engine.store.fail(&plan.id, error, true)?;
        }
    }
    outcome
}
pub fn recover(engine: &mut Engine, plan: &Plan, gate: WriteGate) -> Result<()> {
    let evidence = engine
        .store
        .evidence(&plan.id)?
        .ok_or_else(|| Error::conflict("缺少删除恢复材料"))?;
    let mut signed = plan.clone();
    signed.version.clear();
    if hash(&signed) != plan.version
        || evidence["schema"] != "staging-delete-v1"
        || evidence["items"] != serde_json::to_value(items(plan)?)?
    {
        return Err(Error::conflict("不可逆删除恢复材料与原计划不一致"));
    }
    run(engine, plan, gate, true).map(|_| ())
}
fn run(engine: &mut Engine, plan: &Plan, gate: WriteGate, recovering: bool) -> Result<Value> {
    engine.require_resolved_mutation(&plan.id, None)?;
    let entries = items(plan)?;
    for (index, item) in entries.iter().enumerate() {
        let latest = engine.store.latest_file_step(&plan.id, index)?;
        if latest.as_ref().is_some_and(|s| s["state"] == "complete") {
            continue;
        }
        if latest.as_ref().is_some_and(|s| s["state"] == "failed") {
            let result = finished(engine, plan)?;
            gate.release()?;
            return Ok(result);
        }
        if recovering && latest.is_none() {
            // Never start a later item after interrupted batch.
            let result = finished(engine, plan)?;
            gate.release()?;
            return Ok(result);
        }
        if let Err(cause) = one(engine, plan, index, item, recovering) {
            let sub = subplan(plan, index);
            let unlink = engine
                .store
                .latest_step(&plan.id, &format!("unlink_intent_{index}"))?;
            if unlink.is_none() {
                if let Some(delta) = item.domain.ledger.as_ref() {
                    let _ = ledger::cancel_delta(&engine.config, &sub, delta);
                }
                event(
                    engine,
                    plan,
                    index,
                    "file_failed",
                    json!({"state":"failed","error":cause,"bytes_preserved":true}),
                )?;
                let result = finished(engine, plan)?;
                gate.release()?;
                return Ok(result);
            }
            let error = Error::new(
                503,
                "recovery_required",
                format!(
                    "{}；不可逆删除结果需要核对，已删除内容不能回退",
                    cause.error
                ),
            )
            .at(&plan.files[index].src)
            .during(cause.step.unwrap_or_else(|| "staging_delete".into()));
            let error = if cause.mutation_outcome.is_some() {
                error.ambiguous_mutation()
            } else {
                error
            };
            engine.store.fail(&plan.id, &error, true)?;
            return Err(error);
        }
    }
    let result = finished(engine, plan)?;
    crate::fault::checkpoint(&engine.config, "delete_result_committed")?;
    gate.release()?;
    Ok(result)
}
fn best_effort_trash_peach(config: &Config, src: &str) {
    if let Ok(mut conn) = db::open(&config.ledger)
        && let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
    {
        let path = metadata::win(config, src);
        let _ = tx.execute(
            "UPDATE asset SET disposal='trash' WHERE path=?1 AND disposal IS NULL",
            [&path],
        );
        let _ = tx.commit();
    }
}
fn one(
    engine: &mut Engine,
    plan: &Plan,
    index: usize,
    item: &Item,
    recovering: bool,
) -> Result<()> {
    let sub = subplan(plan, index);
    let file = &plan.files[index];
    let unlink_intent = engine
        .store
        .latest_step(&plan.id, &format!("unlink_intent_{index}"))?
        .is_some();
    let removed = engine
        .store
        .latest_step(&plan.id, &format!("unlink_done_{index}"))?
        .is_some();
    let pinned = PinnedDelete::open(&engine.config, &file.src, Some(&item.proof["parent"]))?;
    if removed && pinned.present() {
        return Err(Error::conflict("已删除路径被重新占用，不能重删"));
    }
    let mutation_started: bool = engine.store.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM steps WHERE operation_id=? AND phase='filesystem_mutation_intent' AND json_extract(evidence,'$.file_index')=?)",
        rusqlite::params![plan.id, index as i64], |row| row.get(0))?;
    if unlink_intent && !removed && pinned.present() && mutation_started {
        return Err(Error::new(
            503,
            "outcome_unknown",
            "删除系统调用已开始但内容仍存在，禁止自动重放",
        ));
    }
    // A durable media-mutation marker is always written before entering the syscall.
    // Its absence under the recovered process authority proves this item never entered
    // unlink; an admitted, still-identical file can therefore continue exactly once.
    let needs_unlink = !unlink_intent || (!mutation_started && pinned.present());
    if !mutation_started && !pinned.present() {
        return Err(Error::conflict("删除调用开始前文件消失，保留核对状态"));
    }
    if needs_unlink {
        pinned.verify(&item.proof)?;
    }
    if !unlink_intent {
        event(
            engine,
            plan,
            index,
            "delete_item_intent",
            json!({"state":"running","proof":item.proof,"domain":item.domain}),
        )?;
        crate::fault::checkpoint(&engine.config, "delete_item_intent")?;
    }
    if let Some(delta) = item.domain.ledger.as_ref() {
        match ledger::inspect_delta(&engine.config, &sub, delta) {
            Ok(state) => {
                if state == "absent" {
                    let _ = ledger::reserve_delta(&engine.config, &sub, delta);
                }
                crate::fault::checkpoint(&engine.config, "delete_ledger_reserved")?;
                if state != "committed" && ledger::apply_delta(&engine.config, &sub, delta).is_err()
                {
                    best_effort_trash_peach(&engine.config, &file.src);
                }
            }
            Err(_) => {
                crate::fault::checkpoint(&engine.config, "delete_ledger_reserved")?;
                best_effort_trash_peach(&engine.config, &file.src);
            }
        }
    } else {
        crate::fault::checkpoint(&engine.config, "delete_ledger_reserved")?;
        best_effort_trash_peach(&engine.config, &file.src);
    }
    crate::fault::checkpoint(&engine.config, "delete_ledger_committed")?;
    // Check both stores before unlink. Their writes are forward-only after the byte boundary.
    metadata::inspect_domain(&engine.config, &sub, &item.domain.metadata, false)?;
    if item.domain.metadata.jobs_delta.is_some() {
        metadata::inspect_domain(&engine.config, &sub, &item.domain.metadata, true)?;
    }
    for doc in &item.domain.metadata.documents {
        inspect_document(&engine.config, file, doc)?;
    }
    if needs_unlink {
        pinned.verify(&item.proof)?;
        engine.store.step(
            &plan.id,
            "running",
            &format!("unlink_intent_{index}"),
            json!({"file_index":index,"src":file.src,"state":"running","proof":item.proof}),
        )?;
        crate::fault::checkpoint(&engine.config, "delete_before_unlink")?;
        let config = engine.config.clone();
        pinned.unlink(&config, &item.proof, |phase| {
            event(
                engine,
                plan,
                index,
                phase,
                json!({"state":"running","step":"staging_unlink"}),
            )
        })?;
        crate::fault::checkpoint(&engine.config, "delete_after_unlink")?;
    } else if !removed && !recovering {
        return Err(Error::conflict("删除意图需要恢复核对"));
    }
    if !removed {
        engine.store.step(&plan.id,"running",&format!("unlink_done_{index}"),json!({"file_index":index,"src":file.src,"state":"deleted_pending_records","bytes_deleted":true}))?;
    }
    if !metadata::inspect_domain(&engine.config, &sub, &item.domain.metadata, false)? {
        metadata::apply_faces(&engine.config, &sub, &item.domain.metadata)?;
    }
    crate::fault::checkpoint(&engine.config, "delete_faces_committed")?;
    if item.domain.metadata.jobs_delta.is_some()
        && !metadata::inspect_domain(&engine.config, &sub, &item.domain.metadata, true)?
    {
        metadata::apply_jobs(&engine.config, &sub, &item.domain.metadata)?;
    }
    crate::fault::checkpoint(&engine.config, "delete_jobs_committed")?;
    for doc in &item.domain.metadata.documents {
        apply_document(&engine.config, file, doc)?;
        crate::fault::checkpoint(&engine.config, "delete_json_replaced")?;
    }
    event(
        engine,
        plan,
        index,
        "delete_item_complete",
        json!({"state":"complete","bytes_deleted":true}),
    )?;
    crate::fault::checkpoint(&engine.config, "delete_item_complete")?;
    Ok(())
}

pub fn status(connection: &rusqlite::Connection, record: &crate::store::Record) -> Result<Value> {
    use rusqlite::OptionalExtension;
    let mut rows = vec![];
    let mut done = 0;
    let mut failed = 0;
    for (index, file) in record.plan.files.iter().enumerate() {
        let raw:Option<String>=connection.query_row("SELECT evidence FROM steps WHERE operation_id=? AND json_extract(evidence,'$.file_index')=? ORDER BY revision DESC LIMIT 1",rusqlite::params![record.plan.id,index as i64],|r|r.get(0)).optional()?;
        let step: Value = raw
            .as_ref()
            .map(|s| serde_json::from_str(s))
            .transpose()?
            .unwrap_or(Value::Null);
        let state = if record.status == "rejected" {
            "rejected"
        } else if record.status == "queued" && step.is_null() {
            "queued"
        } else {
            step["state"].as_str().unwrap_or("not_started")
        };
        if state == "complete" {
            done += 1;
        }
        if state == "failed" {
            failed += 1;
        }
        rows.push(json!({"file_index":index,"src":file.src,"status":if record.status=="recovery_needed" && !["complete","failed","not_started"].contains(&state){"recovery_needed"}else{state},"error":step["error"],"bytes_deleted":step["bytes_deleted"],"irreversible":true}));
    }
    let detail = record
        .error_detail
        .clone()
        .or_else(|| record.error.as_ref().map(crate::model::OperationError::from_error));
    let mut out = json!({
        "id": record.plan.id,
        "action": record.plan.action,
        "status": record.status,
        "phase": record.phase,
        "revision": record.revision,
        "io_state": if record.status == "recovery_needed" {
            "unknown"
        } else if record.status == "queued" {
            "queued"
        } else if ["complete", "not_started", "cancelled", "rejected"].contains(&record.status.as_str()) {
            "idle"
        } else {
            "running"
        },
        "completed": done,
        "committed": done,
        "total": record.plan.files.len(),
        "failed": if record.error.is_some() || detail.is_some() { failed.max(1) } else { failed },
        "files": rows,
        "result": record.result,
        "error": record.error.as_ref().map(|e| &e.error),
        "failure": record.error,
        "irreversible": true
    });
    if let Some(op_err) = detail {
        if out["error"].is_null() {
            out["error"] = json!(op_err.message);
        }
        out["operation_error"] = json!(op_err);
    }
    Ok(out)
}

/// Read old receipts with the same no-follow, bounded control reader; never replay a legacy writer.
pub fn historical_status(config: &Config, id: &str) -> Result<Value> {
    model::validate_id(id)?;
    let (raw, value) = registration::document(
        config,
        &format!("staging-operations/{id}/operation.json"),
        false,
    )?;
    if raw.is_some() {
        return Ok(
            json!({"id":id,"legacy":true,"status":value["result"]["status"].as_str().or(value["state"].as_str()),"result":value["result"],"total":value["plan"]["rows"].as_array().map(Vec::len)}),
        );
    }
    match crate::store::status(&config.state_db(), id) {
        Err(e) if e.status == 404 => {
            let (raw, old) = registration::document(
                config,
                &format!("person-operations/{id}/operation.json"),
                false,
            )?;
            if raw.is_none() {
                return Err(e);
            }
            Ok(json!({"id":id,"legacy":true,"status":old["status"],"result":old["result"]}))
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processing_scheduler;
    use rusqlite::{Connection, params};
    use std::path::PathBuf;

    struct Fixture {
        root: PathBuf,
        config: Config,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root = fs::canonicalize("/tmp")
                .unwrap()
                .join(format!("face-staging-delete-{label}-{}", uuid::Uuid::new_v4()));
            let base = root.join("base");
            let media = root.join("media");
            let ledger = root.join("ledger.db");
            fs::create_dir_all(base.join("processing")).unwrap();
            fs::create_dir_all(media.join("pikpak/.face-cleanup-staging/sub")).unwrap();

            let faces = Connection::open(base.join("faces.db")).unwrap();
            faces
                .execute_batch(
                    "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT, status TEXT DEFAULT 'pending');",
                )
                .unwrap();
            drop(faces);

            let peach = Connection::open(&ledger).unwrap();
            peach
                .execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql"))
                .unwrap();
            drop(peach);

            let config = Config {
                base,
                media,
                ledger,
                bind: "127.0.0.1:0".into(),
                token: None,
                fixture: Some(root.clone()),
                parity_root: None,
            };
            drop(processing_scheduler::open_or_init(&config).unwrap());
            Self { root, config }
        }

        fn add_staged_file(&self, rel: &str, bytes: &[u8]) -> SelectedFile {
            let p = staging::root(&self.config).join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, bytes).unwrap();
            let stat = fs::metadata(&p).unwrap();
            let path = p.to_string_lossy().to_string();
            SelectedFile {
                vid: path.clone(),
                version: files::fingerprint(&path, &stat),
                path,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn plan_multi_file_captures_all_domains_and_sequential_history() {
        let fx = Fixture::new("multi");
        let f0 = fx.add_staged_file("sub/a.mp4", b"video-a");
        let f1 = fx.add_staged_file("b.mp4", b"video-b");
        let f2 = fx.add_staged_file("c.mp4", b"video-c");
        let win0 = metadata::win(&fx.config, &f0.path);
        let win1 = metadata::win(&fx.config, &f1.path);
        let win2 = metadata::win(&fx.config, &f2.path);

        let faces = Connection::open(fx.config.base.join("faces.db")).unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection, status) VALUES(?, ?, ?, ?, ?)",
                params!["vid-0", &f0.path, "a.mp4", "c0", "pending"],
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection, status) VALUES(?, ?, ?, ?, ?)",
                params!["vid-1", &win1, "b.mp4", "c1", "done"],
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection, status) VALUES(?, ?, ?, ?, ?)",
                params!["vid-other", "/tmp/unrelated.mp4", "u.mp4", "c9", "done"],
            )
            .unwrap();

        let proc_conn = processing_scheduler::open_or_init(&fx.config).unwrap();
        for (vid, path, name) in [
            ("vid-0", f0.path.as_str(), "a.mp4"),
            ("vid-1", win1.as_str(), "b.mp4"),
            ("vid-2-override", "/some/other/path.mp4", "c.mp4"),
            ("vid-unrelated", "/tmp/unrelated-task.mp4", "u.mp4"),
        ] {
            proc_conn
                .execute(
                    "INSERT INTO tasks(vid, path, name, size, mtime_ns, batch_id, created_at, updated_at, stage) VALUES(?, ?, ?, 10, '123', 'b1', 1.0, 1.0, 'review')",
                    params![vid, path, name],
                )
                .unwrap();
        }

        let peach = Connection::open(&fx.config.ledger).unwrap();
        peach
            .execute(
                "INSERT INTO entity(id, kind, canonical_name, normalized_name, created_at, updated_at) VALUES(10, 'creator', 'P', 'p', 't', 't')",
                [],
            )
            .unwrap();
        peach
            .execute(
                "INSERT INTO asset(id, location, path, disposal) VALUES(1, 'local', ?, NULL)",
                params![&win0],
            )
            .unwrap();
        peach
            .execute(
                "INSERT INTO asset(id, location, path, disposal) VALUES(2, 'local', ?, 'archive')",
                params![&win2],
            )
            .unwrap();
        peach
            .execute(
                "INSERT INTO asset_entity(asset_id, entity_id, role, source) VALUES(1, 10, 'subject', 'manual')",
                [],
            )
            .unwrap();

        fs::write(
            fx.config.base.join("archive-history.json"),
            serde_json::to_string_pretty(&json!([
                {"vid": "vid-0", "staged_path": &f0.path, "dst": &f1.path, "win_dst": &win1},
                {"vid": "vid-1", "dst": &f1.path, "win_dst": &win1},
                {"vid": "vid-unrelated", "staged_path": "/unrelated", "dst": "/unrelated-dst"}
            ]))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            fx.config.base.join("video-health.json"),
            serde_json::to_string_pretty(&json!({
                "records": {
                    "h0": {"path": &f0.path, "status": "ok", "hidden": true},
                    "h1": {"path": &win1, "status": "ok", "hidden": true},
                    "h2": {"path": "/unrelated", "status": "ok"}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            fx.config.base.join("staging-origins.json"),
            serde_json::to_string_pretty(&json!({
                &f0.path: {"source": "review", "original_path": "/orig/a.mp4"}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            fx.config.base.join("video-path-overrides.json"),
            serde_json::to_string_pretty(&json!({
                "vid-2-override": &f2.path,
                "vid-win": &win1,
                "vid-other": "/unrelated"
            }))
            .unwrap(),
        )
        .unwrap();

        let op_id = "11111111-1111-4111-8111-111111111111".to_string();
        let req = Request {
            id: op_id.clone(),
            action: "delete-staged".into(),
            person: String::new(),
            filename: String::new(),
            files: vec![f0.clone(), f1.clone(), f2.clone()],
            target_person: None,
            target_folder: None,
            payload: None,
        };
        let p = plan(&fx.config, req).unwrap();
        assert_eq!(p.files.len(), 3);
        assert_eq!(p.files[2].vids, vec!["vid-2-override".to_string()]);

        let items = items(&p).unwrap();
        assert_eq!(items.len(), 3);

        // Item 0: archive-history row 0 matches staged_path == f0.path -> sets staged_state="deleted"
        let h0 = items[0]
            .domain
            .metadata
            .documents
            .iter()
            .find(|d| d.name == "archive-history.json")
            .unwrap();
        let h0_after: Value = serde_json::from_str(h0.after.as_deref().unwrap()).unwrap();
        assert_eq!(h0_after[0]["staged_state"], "deleted");
        assert!(h0_after[0].get("file_state").is_none());

        // Item 1: row 0 already has staged_state="deleted" from item 0, and now matches dst == f1.path
        let h1 = items[1]
            .domain
            .metadata
            .documents
            .iter()
            .find(|d| d.name == "archive-history.json")
            .unwrap();
        let h1_before: Value = serde_json::from_str(h1.before.as_deref().unwrap()).unwrap();
        let h1_after: Value = serde_json::from_str(h1.after.as_deref().unwrap()).unwrap();
        assert_eq!(h1_before[0]["staged_state"], "deleted");
        assert_eq!(h1_after[0]["staged_state"], "deleted");
        assert_eq!(h1_after[0]["file_state"], "deleted");
        assert_eq!(h1_after[1]["file_state"], "deleted");

        // Item 0 ledger: disposal NULL -> "trash" with 1 asset_entity link guard
        let l0 = items[0].domain.ledger.as_ref().unwrap();
        assert_eq!(l0.changes.tables[0].after[0]["disposal"], "trash");
        assert_eq!(l0.changes.guards.len(), 2);

        // Item 2 ledger: existing disposal "archive" is preserved
        let l2 = items[2].domain.ledger.as_ref().unwrap();
        assert_eq!(l2.changes.tables[0].after[0]["disposal"], "archive");

        // Item 2 jobs_delta matched via vid-2-override
        let j2 = items[2].domain.metadata.jobs_delta.as_ref().unwrap();
        assert_eq!(j2.tables[0].after[0]["vid"], "vid-2-override");
        assert_eq!(j2.tables[0].after[0]["stage"], "excluded");
        assert_eq!(j2.tables[0].after[0]["mtime_ns"], "0");

        // Item 1 origin defaulted when absent from staging-origins.json
        let o1 = items[1]
            .domain
            .metadata
            .documents
            .iter()
            .find(|d| d.name == "staging-origins.json")
            .unwrap();
        let o1_before: Value = serde_json::from_str(o1.before.as_deref().unwrap()).unwrap();
        let o1_after: Value = serde_json::from_str(o1.after.as_deref().unwrap()).unwrap();
        assert_eq!(o1_before, json!({}));
        assert_eq!(o1_after[&f1.path]["deleted_by"], op_id);

        // Verify clear-staging matches the exact same scanned files
        let clear_req = Request {
            id: "22222222-2222-4222-8222-222222222222".into(),
            action: "clear-staging".into(),
            person: String::new(),
            filename: String::new(),
            files: vec![],
            target_person: None,
            target_folder: None,
            payload: None,
        };
        let cp = plan(&fx.config, clear_req).unwrap();
        assert_eq!(cp.files.len(), 3);
    }

    #[test]
    fn plan_rejects_invalid_health_records_and_origin_entries() {
        let fx = Fixture::new("invalid");
        let f0 = fx.add_staged_file("a.mp4", b"video-a");
        fs::write(
            fx.config.base.join("video-health.json"),
            r#"{"records": []}"#,
        )
        .unwrap();
        let req = Request {
            id: "33333333-3333-4333-8333-333333333333".into(),
            action: "delete-staged".into(),
            person: String::new(),
            filename: String::new(),
            files: vec![f0.clone()],
            target_person: None,
            target_folder: None,
            payload: None,
        };
        let err = plan(&fx.config, req.clone()).unwrap_err();
        assert!(err.error.contains("体检记录格式无效"), "{}", err.error);

        fs::remove_file(fx.config.base.join("video-health.json")).unwrap();
        fs::write(
            fx.config.base.join("staging-origins.json"),
            serde_json::to_string(&json!({&f0.path: "bad"})).unwrap(),
        )
        .unwrap();
        let err = plan(&fx.config, req).unwrap_err();
        assert!(err.error.contains("暂存来源记录格式无效"), "{}", err.error);
    }
}
