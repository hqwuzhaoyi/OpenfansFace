//! Native `review-delete`: soft-delete unorganized videos from `/review` to global staging
//! under the shared executor, write lock, fingerprint validation, and Peach synchronization.
use crate::{
    config::Config,
    db, files, metadata,
    model::{
        AffectedStores, Error, ExecutionIntent, FailurePolicy, FileMove, MoveScope, Plan, Request,
        Result, ScopeRoot,
    },
    native::DomainSnapshot,
    person_registration as registration,
    record_store::{
        self, DocId, EntityPreconditionSet, EntityScope, JsonRecordStore, PersonKey, RecordDelta,
        RecordKey, RecordPrecondition,
    },
    review,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

fn payload(request: &Request) -> Result<&Value> {
    request
        .payload
        .as_ref()
        .filter(|v| v.is_object())
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少人工确认删除参数"))
}

pub fn validate(request: &Request) -> Result<()> {
    crate::model::validate_id(&request.id)?;
    if request.action != "review-delete"
        || !request.person.is_empty()
        || !request.filename.is_empty()
        || !request.files.is_empty()
        || request.target_person.is_some()
        || request.target_folder.is_some()
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "人工确认删除不接受人物或目标参数",
        ));
    }
    let body = payload(request)?;
    let ids = review::vids(&body["vids"])?;
    if ids.len() > 500 {
        return Err(Error::new(
            400,
            "invalid_request",
            "一次最多移入回收站 500 个视频",
        ));
    }
    if !body["fingerprints"].is_object()
        && body["review_session"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "缺少文件指纹或核对会话参数",
        ));
    }
    Ok(())
}

pub fn plan(config: &Config, request: Request) -> Result<Plan> {
    validate(&request)?;
    let body = payload(&request)?;
    let ids = review::vids(&body["vids"])?;

    let (_, queue) = review::read(config, "integration-queue.json", json!([]))?;
    if ids.iter().any(|vid| {
        queue
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["vid"] == *vid)
    }) {
        return Err(Error::conflict("部分视频已在待归档队列中，请刷新后核对"));
    }
    let (_, history) = review::read(config, "archive-history.json", json!([]))?;
    if ids.iter().any(|vid| {
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["vid"] == *vid && row["undone"] != true)
    }) {
        return Err(Error::conflict("部分视频已归档，请刷新后检查完成记录"));
    }

    let tasks = crate::review_sessions::resolve_live_tasks(config, body)?;
    let id_set: BTreeSet<String> = ids.iter().cloned().collect();
    let sources = review::sources_for_vids(config, &id_set)?;

    let mut selected_paths = BTreeSet::new();
    let mut verified = Vec::with_capacity(ids.len());
    for vid in &ids {
        let task = tasks.iter().find(|t| t["vid"] == *vid);
        let path = review::source(config, vid, &sources)
            .ok_or_else(|| Error::conflict("源视频无法读取，请核对路径"))?;
        let fingerprint_guard = body.get("fingerprints").and_then(|fp| fp.get(vid));
        let mut expected_list = Vec::with_capacity(2);
        if let Some(fp) = fingerprint_guard.filter(|v| v.is_object()) {
            expected_list.push(fp);
        }
        if let Some(t) = task {
            expected_list.push(t);
        }
        if expected_list.is_empty() {
            return Err(Error::conflict("视频文件指纹缺失，请刷新后核对"));
        }
        for expected in &expected_list {
            if expected["path"] != path {
                return Err(Error::new(
                    409,
                    "source_changed",
                    "源文件已被其他操作移走或删除",
                )
                .at(expected["path"].as_str().unwrap_or(&path)));
            }
        }
        let stat = review::safe_source(config, &path)?;
        if review::health_hidden(config, vid, &path, &stat)? {
            return Err(Error::conflict("视频体检连续确认异常，请到回收站查看记录"));
        }
        if !selected_paths.insert(path.clone()) {
            return Err(Error::conflict("同一个源文件已在本次选择中"));
        }
        for expected in expected_list {
            if review::number(&expected["size"]) != Some(stat.len() as i64)
                || expected["mtime_ns"].as_str() != Some(files::mtime_ns(&stat).as_str())
            {
                return Err(
                    Error::new(409, "source_changed", "视频文件已变化，请刷新后重新核对").at(&path),
                );
            }
        }
        verified.push((vid.clone(), path, stat));
    }

    let all_paths: Vec<String> = verified.iter().map(|(_, p, _)| p.clone()).collect();
    let source_index = registration::SourceIndex::load(config, &all_paths)?;
    let pikpak_root = config.media.join("pikpak");
    let target_root = crate::staging::root(config)
        .join("review-deletions")
        .join(&request.id);

    let mut moves = Vec::with_capacity(verified.len());
    let mut scopes = Vec::with_capacity(verified.len());
    let mut directories = BTreeSet::new();
    let mut total = 0u64;

    for (vid, path, stat) in verified {
        let src_path = Path::new(&path);
        if src_path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
        {
            return Err(Error::conflict("源路径包含非法组件").at(&path));
        }
        let relative = src_path
            .strip_prefix(&pikpak_root)
            .map_err(|_| Error::conflict("视频不在允许删除的未整理目录").at(&path))?;
        let dst = target_root.join(relative);

        let mut file_vids = source_index.ids_for_path(&path);
        if !file_vids.iter().any(|existing| existing == &vid) {
            file_vids.push(vid);
        }
        file_vids.sort();
        file_vids.dedup();

        let scope = MoveScope {
            source: ScopeRoot::Unorganized,
            destination: ScopeRoot::Staging,
        };
        let version = files::fingerprint(&path, &stat);
        let file = FileMove {
            src: path,
            dst: dst.to_string_lossy().into_owned(),
            vids: file_vids,
            size: stat.len(),
            version,
        };
        files::check_move(config, &scope, &file)?;
        total = total
            .checked_add(file.size)
            .ok_or_else(|| Error::conflict("文件总大小超出范围"))?;
        let mut parent = dst.parent();
        while let Some(dir) = parent {
            if dir.exists() {
                break;
            }
            directories.insert(dir.to_string_lossy().into_owned());
            parent = dir.parent();
        }
        moves.push(file);
        scopes.push(scope);
    }

    let faces = db::open(&config.base.join("faces.db"))?;
    let timestamp: String =
        faces.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
    let mut thumbs = BTreeSet::new();
    for file in &moves {
        for vid in &file.vids {
            for row in db::rows(&faces, "SELECT thumb FROM faces WHERE vid=?", [vid])? {
                if let Some(t) = row["thumb"].as_str() {
                    thumbs.insert(t.to_owned());
                }
            }
        }
    }

    let execution = ExecutionIntent {
        scopes,
        failure_policy: FailurePolicy::Rollback,
        stores: AffectedStores {
            faces: true,
            jobs: config.base.join("processing/processing.db").exists(),
            ledger: true,
        },
        data: json!({
            "timestamp": timestamp,
            "affected_thumbs": thumbs,
            "target_directory": target_root.to_string_lossy(),
        }),
        result: json!({
            "ok": true,
            "id": request.id,
            "person": "",
            "staged": true,
            "vids": ids,
        }),
    };
    let plan = Plan {
        id: request.id.clone(),
        action: request.action.clone(),
        person: String::new(),
        target_person: String::new(),
        request,
        version: String::new(),
        files: moves,
        total_bytes: total,
        directories: directories.into_iter().collect(),
        ledger_version: String::new(),
        metadata_version: String::new(),
        execution: Some(execution),
    };
    Ok(plan)
}

pub fn revalidate(config: &Config, plan: &Plan) -> Result<()> {
    let fresh = self::plan(config, plan.request.clone())?;
    if fresh
        .files
        .iter()
        .map(|f| (&f.src, &f.dst, &f.vids, &f.version))
        .collect::<Vec<_>>()
        != plan
            .files
            .iter()
            .map(|f| (&f.src, &f.dst, &f.vids, &f.version))
            .collect::<Vec<_>>()
        || fresh.execution.as_ref().unwrap().data["affected_thumbs"]
            != plan.execution.as_ref().unwrap().data["affected_thumbs"]
    {
        return Err(Error::conflict("文件或核对状态已变化，请重新预览"));
    }
    Ok(())
}

fn encode_query(raw: &str) -> String {
    raw.bytes()
        .map(|c| {
            if c.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&c) {
                (c as char).to_string()
            } else {
                format!("%{c:02X}")
            }
        })
        .collect()
}

fn value_references_plan(
    value: &Value,
    selected_vids: &BTreeSet<&str>,
    src_paths: &BTreeSet<String>,
) -> bool {
    match value {
        Value::String(s) => selected_vids.contains(s.as_str()) || src_paths.contains(s),
        Value::Array(items) => items
            .iter()
            .any(|item| value_references_plan(item, selected_vids, src_paths)),
        Value::Object(map) => map
            .values()
            .any(|v| value_references_plan(v, selected_vids, src_paths)),
        _ => false,
    }
}

pub(crate) fn review_video_record_deltas(
    config: &Config,
    plan: &Plan,
    stage_origins: bool,
) -> Result<Vec<RecordDelta>> {
    let selected_vids: BTreeSet<&str> = plan
        .files
        .iter()
        .flat_map(|f| f.vids.iter().map(String::as_str))
        .collect();
    let src_paths: BTreeSet<String> = plan
        .files
        .iter()
        .flat_map(|f| [f.src.clone(), metadata::win(config, &f.src)])
        .collect();
    let thumbs: Vec<String> = plan
        .execution
        .as_ref()
        .and_then(|e| e.data["affected_thumbs"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| row.as_str().map(str::to_owned))
        .collect();

    let store = JsonRecordStore::new(config.clone());
    let mut deltas = Vec::new();

    // 1. video-path-overrides.json
    let overrides_doc = store.load_doc_opt(DocId::VideoPathOverrides)?;
    let overrides_obj = overrides_doc.as_ref().and_then(Value::as_object);
    let mut override_changes: BTreeMap<String, (Option<Value>, Value)> = BTreeMap::new();
    if let Some(obj) = overrides_obj {
        for (vid, val) in obj {
            if let Some(s) = val.as_str() {
                let next_path = metadata::mapped(config, s, plan);
                if next_path != s {
                    override_changes
                        .insert(vid.clone(), (Some(val.clone()), json!(next_path)));
                }
            }
        }
    }
    for file in &plan.files {
        for vid in &file.vids {
            let before = overrides_obj.and_then(|m| m.get(vid)).cloned();
            let after = json!(file.dst);
            if before.as_ref() != Some(&after) {
                override_changes.insert(vid.clone(), (before, after));
            }
        }
    }
    for (vid, (before, after)) in override_changes {
        deltas.push(RecordDelta {
            doc: DocId::VideoPathOverrides,
            key: RecordKey::Vid(vid),
            before,
            after: Some(after),
        });
    }

    // 2. integration-queue.json
    if let Some(queue_doc) = store.load_doc_opt(DocId::IntegrationQueue)?
        && let Some(arr) = queue_doc.as_array()
    {
        for row in arr {
            if !value_references_plan(row, &selected_vids, &src_paths) {
                continue;
            }
            let Some(vid) = row.get("vid").and_then(Value::as_str) else {
                continue;
            };
            if selected_vids.contains(vid) {
                deltas.push(RecordDelta {
                    doc: DocId::IntegrationQueue,
                    key: RecordKey::Vid(vid.to_owned()),
                    before: Some(row.clone()),
                    after: None,
                });
            } else {
                let next = metadata::transform(config, row, plan);
                if next != *row {
                    deltas.push(RecordDelta {
                        doc: DocId::IntegrationQueue,
                        key: RecordKey::Vid(vid.to_owned()),
                        before: Some(row.clone()),
                        after: Some(next),
                    });
                }
            }
        }
    }

    // 3. claims-detail.json
    if let Some(claims_doc) = store.load_doc_opt(DocId::ClaimsDetail)?
        && let Some(arr) = claims_doc.as_array()
    {
        for row in arr {
            if !value_references_plan(row, &selected_vids, &src_paths) {
                continue;
            }
            let Some(vid) = row.get("vid").and_then(Value::as_str) else {
                continue;
            };
            let key = match row.get("name").and_then(Value::as_str) {
                Some(person) => RecordKey::PersonVid {
                    person: person.to_owned(),
                    vid: vid.to_owned(),
                },
                None => RecordKey::Vid(vid.to_owned()),
            };
            if selected_vids.contains(vid) {
                deltas.push(RecordDelta {
                    doc: DocId::ClaimsDetail,
                    key,
                    before: Some(row.clone()),
                    after: None,
                });
            } else {
                let next = metadata::transform(config, row, plan);
                if next != *row {
                    deltas.push(RecordDelta {
                        doc: DocId::ClaimsDetail,
                        key,
                        before: Some(row.clone()),
                        after: Some(next),
                    });
                }
            }
        }
    }

    // 4. clusters.json
    if let Some(clusters_doc) = store.load_doc_opt(DocId::Clusters)?
        && let Some(arr) = clusters_doc.as_array()
    {
        for cluster in arr {
            if !value_references_plan(cluster, &selected_vids, &src_paths) {
                continue;
            }
            let Some(cid) = cluster.get("cid").and_then(Value::as_str) else {
                continue;
            };
            let transformed = metadata::transform(config, cluster, plan);
            let non_vids_changed = match (cluster.as_object(), transformed.as_object()) {
                (Some(orig_map), Some(next_map)) => orig_map
                    .iter()
                    .filter(|(k, _)| k.as_str() != "vids")
                    .any(|(k, v)| next_map.get(k) != Some(v)),
                _ => false,
            };
            if non_vids_changed {
                let mut next_cluster = transformed;
                if let Some(vids) = next_cluster.get_mut("vids").and_then(Value::as_array_mut) {
                    vids.retain(|item| {
                        !item
                            .get("vid")
                            .and_then(Value::as_str)
                            .is_some_and(|v| selected_vids.contains(v))
                    });
                }
                if next_cluster != *cluster {
                    deltas.push(RecordDelta {
                        doc: DocId::Clusters,
                        key: RecordKey::ClusterId(cid.to_owned()),
                        before: Some(cluster.clone()),
                        after: Some(next_cluster),
                    });
                }
            } else if let Some(vids) = cluster.get("vids").and_then(Value::as_array) {
                for item in vids {
                    if !value_references_plan(item, &selected_vids, &src_paths) {
                        continue;
                    }
                    let Some(vid) = item.get("vid").and_then(Value::as_str) else {
                        continue;
                    };
                    if selected_vids.contains(vid) {
                        deltas.push(RecordDelta {
                            doc: DocId::Clusters,
                            key: RecordKey::ClusterVid {
                                cid: cid.to_owned(),
                                vid: vid.to_owned(),
                            },
                            before: Some(item.clone()),
                            after: None,
                        });
                    } else {
                        let next_item = metadata::transform(config, item, plan);
                        if next_item != *item {
                            deltas.push(RecordDelta {
                                doc: DocId::Clusters,
                                key: RecordKey::ClusterVid {
                                    cid: cid.to_owned(),
                                    vid: vid.to_owned(),
                                },
                                before: Some(item.clone()),
                                after: Some(next_item),
                            });
                        }
                    }
                }
            }
        }
    }

    // 5. report.json
    if let Some(report_doc) = store.load_doc_opt(DocId::Report)?
        && let Some(people) = report_doc.get("identities").and_then(Value::as_array)
    {
        for person in people {
            let thumb = person.get("rep_thumb").and_then(Value::as_str).unwrap_or("");
            let invalid_thumb = !thumb.is_empty()
                && thumbs.iter().any(|raw| {
                    thumb == raw || thumb == format!("/thumb?p={}", encode_query(raw))
                });
            if !invalid_thumb && !value_references_plan(person, &selected_vids, &src_paths) {
                continue;
            }
            let Some(name) = person.get("name").and_then(Value::as_str) else {
                continue;
            };
            let mut next = metadata::transform(config, person, plan);
            if let Some(vids) = next.get_mut("vids").and_then(Value::as_array_mut) {
                let old = vids.len();
                vids.retain(|r| {
                    !r.get("vid")
                        .and_then(Value::as_str)
                        .is_some_and(|v| selected_vids.contains(v))
                });
                if (vids.is_empty() && old > 0) || invalid_thumb {
                    next["rep_thumb"] = Value::Null;
                    next["tpl_faces"] = json!(0);
                }
            } else if invalid_thumb {
                next["rep_thumb"] = Value::Null;
                next["tpl_faces"] = json!(0);
            }
            if next != *person {
                deltas.push(RecordDelta {
                    doc: DocId::Report,
                    key: RecordKey::Person(PersonKey::creator(name)),
                    before: Some(person.clone()),
                    after: Some(next),
                });
            }
        }
    }

    // 6. archive-history.json
    if let Some(history_doc) = store.load_doc_opt(DocId::ArchiveHistory)?
        && let Some(arr) = history_doc.as_array()
    {
        for row in arr {
            if !value_references_plan(row, &selected_vids, &src_paths) {
                continue;
            }
            let Some(vid) = row.get("vid").and_then(Value::as_str) else {
                continue;
            };
            let mut next = metadata::transform(config, row, plan);
            if next["undone"] != true && selected_vids.contains(vid) {
                next["last_file_operation"] = json!(plan.id);
                if stage_origins {
                    next["file_state"] = json!("staged");
                }
            }
            if next != *row {
                deltas.push(RecordDelta {
                    doc: DocId::ArchiveHistory,
                    key: RecordKey::ArchiveEntry {
                        vid: vid.to_owned(),
                        op_id: record_store::extract_archive_op_id(row),
                    },
                    before: Some(row.clone()),
                    after: Some(next),
                });
            }
        }
    }

    // 7. person-rejections.json
    if let Some(rej_doc) = store.load_doc_opt(DocId::PersonRejections)?
        && let Some(obj) = rej_doc.as_object()
    {
        for (raw_key, val) in obj {
            if !value_references_plan(val, &selected_vids, &src_paths) {
                continue;
            }
            let Ok(pair) = serde_json::from_str::<Vec<String>>(raw_key) else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let next = metadata::transform(config, val, plan);
            if next != *val {
                deltas.push(RecordDelta {
                    doc: DocId::PersonRejections,
                    key: RecordKey::PersonVid {
                        person: pair[0].clone(),
                        vid: pair[1].clone(),
                    },
                    before: Some(val.clone()),
                    after: Some(next),
                });
            }
        }
    }

    // 8. staging-origins.json (review-delete only)
    if stage_origins {
        let origins_doc = store.load_doc_opt(DocId::StagingOrigins)?;
        let origins_obj = origins_doc.as_ref().and_then(Value::as_object);
        for file in &plan.files {
            let before = origins_obj.and_then(|m| m.get(&file.dst)).cloned();
            let after = json!({
                "operation": plan.id,
                "action": plan.action,
                "original_path": file.src,
                "person": plan.person,
                "vids": file.vids,
                "source": "native-receipt",
            });
            if before.as_ref() != Some(&after) {
                deltas.push(RecordDelta {
                    doc: DocId::StagingOrigins,
                    key: RecordKey::StagedPath(file.dst.clone()),
                    before,
                    after: Some(after),
                });
            }
        }
    }

    Ok(deltas)
}

pub fn preconditions(config: &Config, plan: &Plan) -> Result<EntityPreconditionSet> {
    let store = JsonRecordStore::new(config.clone());
    let mut scope = EntityScope::new();
    let mut files = Vec::with_capacity(plan.files.len());
    let mut records = Vec::with_capacity(plan.files.len());
    for f in &plan.files {
        scope.paths.insert(PathBuf::from(&f.src));
        scope.paths.insert(PathBuf::from(&f.dst));
        scope.staged_paths.insert(PathBuf::from(&f.dst));
        scope.vids.extend(f.vids.iter().cloned());
        files.push(store.file_precondition(Path::new(&f.src))?);
        records.push(RecordPrecondition::TargetAbsent {
            path: PathBuf::from(&f.dst),
        });
    }
    Ok(EntityPreconditionSet {
        scope,
        files,
        records,
    })
}

pub fn snapshot(config: &Config, plan: &Plan, successful: &[usize]) -> Result<DomainSnapshot> {
    if successful.iter().copied().ne(0..plan.files.len()) {
        return Err(Error::conflict("暂存操作必须提交完整范围"));
    }
    let record_deltas = review_video_record_deltas(config, plan, true)?;
    let (faces_delta, jobs_delta) = crate::person_metadata::db_deltas(config, plan)?;
    Ok(DomainSnapshot {
        metadata: metadata::Snapshot {
            record_deltas,
            artifact_documents: vec![],
            faces_delta,
            jobs_delta,
        },
        ledger: crate::person_ledger::snapshot(config, plan).ok(),
    })
}
