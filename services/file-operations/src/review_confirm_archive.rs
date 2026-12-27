//! Direct review confirmation + async archive (`review-confirm-archive`).
//! Bypasses `archive::preview` / `integration-queue.json` completely, querying only the
//! requested `vids` via indexed SQLite lookups and reusing the core file-move, #37 directory
//! creation, keep-both / exact-duplicate staging, Peach ledger sync, and optional watermark rule.
use crate::{
    archive_ledger, archive_resolution,
    config::Config,
    db, files, metadata,
    model::{
        AffectedStores, Error, ExecutionIntent, FailurePolicy, FileMove, MoveScope, Plan, Request,
        Result, ScopeRoot, hash,
    },
    native::DomainSnapshot,
    permissions, person_registration,
    record_store::{
        DocId, JsonRecordStore, MetadataStore as _, PersonKey, RecordDelta, RecordKey,
        append_archive_history_upsert_delta, append_video_path_override_deltas,
        path_rewrite_record_deltas,
    },
    review,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const CHUNK_SIZE: usize = 250;

fn payload(request: &Request) -> Result<&Value> {
    request
        .payload
        .as_ref()
        .filter(|v| v.is_object())
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少确认归档参数"))
}

fn parse_conflict_policy(body: &Value) -> Result<&'static str> {
    match body.get("conflict_policy").and_then(Value::as_str) {
        None | Some("") | Some("keep-both") => Ok("keep-both"),
        Some("stage-duplicate-if-exact") => Ok("stage-duplicate-if-exact"),
        Some("auto") => Ok("auto"),
        Some(_) => Err(Error::new(
            400,
            "invalid_request",
            "conflict_policy 参数无效（仅支持 keep-both / stage-duplicate-if-exact / auto）",
        )),
    }
}

fn query_videos_for(
    config: &Config,
    vids: &[String],
    paths: &[String],
) -> Result<Vec<Value>> {
    let faces_path = config.base.join("faces.db");
    if !faces_path.exists() {
        return Ok(vec![]);
    }
    let conn = db::open_readonly(&faces_path)?;
    let mut by_vid = BTreeMap::<String, Value>::new();
    for chunk in vids.chunks(CHUNK_SIZE) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT * FROM videos WHERE vid IN ({placeholders}) ORDER BY vid");
        for row in db::rows(&conn, &sql, rusqlite::params_from_iter(chunk.iter()))? {
            if let Some(vid) = row["vid"].as_str() {
                by_vid.insert(vid.to_owned(), row);
            }
        }
    }
    for chunk in paths.chunks(CHUNK_SIZE) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT * FROM videos WHERE path IN ({placeholders}) ORDER BY vid");
        for row in db::rows(&conn, &sql, rusqlite::params_from_iter(chunk.iter()))? {
            if let Some(vid) = row["vid"].as_str() {
                by_vid.insert(vid.to_owned(), row);
            }
        }
    }
    Ok(by_vid.into_values().collect())
}

fn query_tasks_for(
    config: &Config,
    vids: &[String],
    paths: &[String],
) -> Result<Vec<Value>> {
    let jobs_path = config.base.join("processing/processing.db");
    if !jobs_path.exists() {
        return Ok(vec![]);
    }
    let conn = db::open_readonly(&jobs_path)?;
    let mut by_vid = BTreeMap::<String, Value>::new();
    for chunk in vids.chunks(CHUNK_SIZE) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT * FROM tasks WHERE vid IN ({placeholders}) ORDER BY vid");
        for row in db::rows(&conn, &sql, rusqlite::params_from_iter(chunk.iter()))? {
            if let Some(vid) = row["vid"].as_str() {
                by_vid.insert(vid.to_owned(), row);
            }
        }
    }
    for chunk in paths.chunks(CHUNK_SIZE) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT * FROM tasks WHERE path IN ({placeholders}) ORDER BY vid");
        for row in db::rows(&conn, &sql, rusqlite::params_from_iter(chunk.iter()))? {
            if let Some(vid) = row["vid"].as_str() {
                by_vid.insert(vid.to_owned(), row);
            }
        }
    }
    Ok(by_vid.into_values().collect())
}

fn query_path_collisions(
    config: &Config,
    dst_paths: &[String],
) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut check_paths = BTreeSet::new();
    for p in dst_paths {
        check_paths.insert(p.clone());
        check_paths.insert(metadata::win(config, p));
    }
    let all_paths: Vec<String> = check_paths.into_iter().collect();
    if all_paths.is_empty() {
        return Ok(rows);
    }
    let faces_path = config.base.join("faces.db");
    if faces_path.exists() {
        let conn = db::open_readonly(&faces_path)?;
        for chunk in all_paths.chunks(CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT vid, path FROM videos WHERE path IN ({placeholders})");
            rows.extend(db::rows(
                &conn,
                &sql,
                rusqlite::params_from_iter(chunk.iter()),
            )?);
        }
    }
    let jobs_path = config.base.join("processing/processing.db");
    if jobs_path.exists() {
        let conn = db::open_readonly(&jobs_path)?;
        for chunk in all_paths.chunks(CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT vid, path FROM tasks WHERE path IN ({placeholders})");
            rows.extend(db::rows(
                &conn,
                &sql,
                rusqlite::params_from_iter(chunk.iter()),
            )?);
        }
    }
    Ok(rows)
}

pub fn validate(request: &Request) -> Result<()> {
    crate::model::validate_id(&request.id)?;
    if request.action != "review-confirm-archive"
        || !request.person.is_empty()
        || !request.filename.is_empty()
        || !request.files.is_empty()
        || request.target_person.is_some()
        || request.target_folder.is_some()
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "确认归档范围必须由原生计划确定",
        ));
    }
    let body = payload(request)?;
    review::vids(&body["vids"])?;
    parse_conflict_policy(body)?;
    if let Some(tk) = body.get("target_kind").filter(|v| !v.is_null())
        && !tk
            .as_str()
            .is_some_and(|s| matches!(s, "creator" | "person" | "channel"))
    {
        return Err(Error::new(400, "invalid_request", "target_kind 参数无效"));
    }
    if body
        .get("source")
        .and_then(Value::as_str)
        .is_some_and(|s| s != "review")
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "直连确认归档仅允许来自人工确认界面 (source=review)",
        ));
    }
    let is_channel = crate::model::is_channel_row(body);
    let raw_creator = body["creator"]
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
                if is_channel {
                    "请输入有效频道名称，不能包含路径分隔符"
                } else {
                    "请输入有效人物名，不能包含路径分隔符"
                },
            )
        })?;
    files::validate_name(raw_creator)?;
    if body["review_session"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
        || !body["review_tokens"].is_object()
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "缺少核对会话或视频交付凭据",
        ));
    }
    Ok(())
}

pub fn plan(config: &Config, request: Request) -> Result<Plan> {
    validate(&request)?;
    plan_inner(config, request, false)
}

pub(crate) fn plan_retry(config: &Config, request: Request) -> Result<Plan> {
    plan_inner(config, request, true)
}

fn plan_inner(config: &Config, request: Request, is_retry: bool) -> Result<Plan> {
    let body = payload(&request)?;
    let ids = review::vids(&body["vids"])?;
    let id_set: BTreeSet<String> = ids.iter().cloned().collect();
    let conflict_policy = parse_conflict_policy(body)?;
    if let Some(tk) = body.get("target_kind").filter(|v| !v.is_null())
        && !tk
            .as_str()
            .is_some_and(|s| matches!(s, "creator" | "person" | "channel"))
    {
        return Err(Error::new(400, "invalid_request", "target_kind 参数无效"));
    }
    let at = match body["at"].as_str() {
        Some(s) => s.to_owned(),
        None => review::now_utc()?,
    };
    let is_channel = crate::model::is_channel_row(body);
    let target_kind = if is_channel { "channel" } else { "creator" };
    let name = if is_channel {
        review::channel_spelling(config, &body["creator"])?
    } else {
        person_registration::existing_spelling(config, &review::creator(config, &body["creator"])?)?
    };

    let (_, queue) = review::read(config, "integration-queue.json", json!([]))?;
    let (_, history) = review::read(config, "archive-history.json", json!([]))?;
    let active_history_vids: BTreeSet<&str> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["undone"] != true)
        .filter_map(|row| row["vid"].as_str())
        .collect();
    if ids.iter().any(|vid| active_history_vids.contains(vid.as_str())) {
        return Err(Error::conflict("部分视频已归档，请刷新后检查归档记录"));
    }
    let queued_vids: BTreeSet<&str> = queue
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["vid"].as_str())
        .collect();
    if ids.iter().any(|vid| queued_vids.contains(vid.as_str())) {
        return Err(Error::conflict("部分视频已在旧待归档队列中，请刷新后核对"));
    }

    let source_id = body["source_id"].as_str().unwrap_or("");
    let origin = json!({"source": "review", "source_id": source_id, "return_href": "/review"});

    let validated_tasks: Vec<Value> = if is_retry {
        crate::review_sessions::resolve_live_tasks(config, body)?
    } else {
        crate::review_sessions::validate(config, body)?
    };
    let live_tasks: Vec<Value> = validated_tasks
        .into_iter()
        .map(|mut task| {
            if task["data"].is_object() {
                task["data"] = json!(serde_json::to_string(&task["data"]).unwrap());
            }
            task
        })
        .collect();

    let sources = review::sources_for_vids(config, &id_set)?;
    let scan_dirs = review::read_scan_dirs(config);
    let hidden_candidates = crate::video_health::hidden_candidates(config)?;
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

    let mut selected_paths = BTreeSet::new();
    let mut verified = Vec::with_capacity(ids.len());
    for vid in &ids {
        let src = review::source_with_scan_dirs(config, vid, &sources, &scan_dirs)
            .ok_or_else(|| Error::conflict("源视频无法读取，请核对路径"))?;
        let stat = review::safe_source(config, &src)?;
        if stat.len() == 0 {
            return Err(Error::conflict("源文件为 0 字节，无法归档").at(&src));
        }
        if hidden_candidates.contains(vid.as_str())
            && review::health_hidden(config, vid, &src, &stat)?
        {
            return Err(Error::conflict("视频体检连续确认异常，请到回收站查看记录"));
        }
        if !selected_paths.insert(src.clone()) {
            return Err(Error::conflict("多个所选编号指向同一个物理文件"));
        }
        let task = live_tasks.iter().find(|t| t["vid"] == *vid);
        if !is_retry {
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
                if expected["path"] != src
                    || review::number(&expected["size"]) != Some(stat.len() as i64)
                    || expected["mtime_ns"].as_str() != Some(files::mtime_ns(&stat).as_str())
                {
                    return Err(Error::new(
                        409,
                        "source_changed",
                        "视频文件已变化，请重新分析后核对",
                    )
                    .at(&src));
                }
            }
        }
        if !is_channel && !requested_keys.is_empty() {
            let task_data_parsed = task.and_then(|t| review::task_data(t).ok());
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
                                Some(review::read(config, "watermarks/results.json", json!({}))?.1);
                        }
                        if let Some(wm_rec) = cached_wm_results.as_ref().map(|m| &m[vid])
                            && wm_rec.is_object()
                            && wm_rec["path"] == src
                            && review::number(&wm_rec["size"]) == Some(stat.len() as i64)
                            && wm_rec["mtime_ns"].as_str() == Some(files::mtime_ns(&stat).as_str())
                        {
                            candidate = find_candidate(wm_rec["candidates"].as_array(), key);
                        }
                    }
                    if let Some(found) = candidate {
                        let replace = matched_by_key[idx].as_ref().is_none_or(|prev| {
                            review::number(&found["frames"]).unwrap_or(0)
                                > review::number(&prev["frames"]).unwrap_or(0)
                        });
                        if replace {
                            matched_by_key[idx] = Some(found);
                        }
                    }
                }
            }
        let note = task
            .and_then(|t| t["note"].as_str())
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        verified.push((vid.clone(), src, stat, note));
    }

    let mut rules = Vec::new();
    if !is_channel && !requested_keys.is_empty() {
        for candidate in matched_by_key {
            let candidate =
                candidate.ok_or_else(|| Error::conflict("选中视频中没有可保存的对应水印证据"))?;
            rules.push(candidate);
        }
    }

    // Targeted indexed queries on faces.db / processing.db for all aliases of selected source paths.
    let mut query_paths = Vec::with_capacity(verified.len() * 2);
    for (_, src, _, _) in &verified {
        query_paths.push(src.clone());
        query_paths.push(metadata::win(config, src));
    }
    let videos = query_videos_for(config, &ids, &query_paths)?;
    let jobs = query_tasks_for(config, &ids, &query_paths)?;

    let mut vids_by_src = BTreeMap::<String, Vec<String>>::new();
    for row in &videos {
        if let (Some(row_vid), Some(row_path)) = (row["vid"].as_str(), row["path"].as_str()) {
            let win_key = metadata::win(config, row_path);
            vids_by_src
                .entry(row_path.to_owned())
                .or_default()
                .push(row_vid.to_owned());
            vids_by_src
                .entry(win_key)
                .or_default()
                .push(row_vid.to_owned());
        }
    }

    let target_base = archive_resolution::target_dir(config, target_kind, &name);
    let mut dir_cache = BTreeMap::<PathBuf, BTreeMap<String, Vec<PathBuf>>>::new();
    let mut planned_targets = BTreeSet::<String>::new();
    let mut permission_cache = BTreeMap::new();

    let mut moves = Vec::with_capacity(verified.len());
    let mut scopes = Vec::with_capacity(verified.len());
    let mut planned_rows = Vec::with_capacity(verified.len());
    let mut rule_guards = Vec::with_capacity(verified.len());

    for (vid, src, stat, note) in &verified {
        let file_name = Path::new(src)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::conflict("源文件名无效").at(src))?
            .to_owned();
        let mut all_vids = BTreeSet::new();
        all_vids.insert(vid.clone());
        if let Some(aliases) = vids_by_src.get(src) {
            all_vids.extend(aliases.iter().cloned());
        }
        if let Some(aliases) = vids_by_src.get(&metadata::win(config, src)) {
            all_vids.extend(aliases.iter().cloned());
        }
        let vid_list: Vec<String> = all_vids.into_iter().collect();

        let original_dst = target_base.join(&file_name);
        let existing_entries = archive_resolution::existing_target_entries(
            config,
            target_kind,
            &name,
            &file_name,
            &mut dir_cache,
        )?;
        let orig_folded = files::folded_path(&original_dst);
        let has_collision = !existing_entries.is_empty() || planned_targets.contains(&orig_folded);

        let mut operation = "archive";
        let mut renamed_keep_both = false;
        let mut exact_duplicate = false;
        let mut canonical_dst: Option<String> = None;
        let mut canonical_version: Option<String> = None;
        let mut final_dst = original_dst.clone();

        if has_collision {
            let file_version_probe = files::fingerprint(src, stat);
            if matches!(conflict_policy, "stage-duplicate-if-exact" | "auto")
                && existing_entries.len() == 1
            {
                let matched = &existing_entries[0];
                let matched_str = matched.to_string_lossy().to_string();
                if let Ok(target_stat) = files::regular_stat(&matched_str)
                    && target_stat.len() == stat.len()
                    && target_stat.len() > 0
                {
                    let target_ver = files::fingerprint(&matched_str, &target_stat);
                    let probe_move = FileMove {
                        vids: vid_list.clone(),
                        src: src.clone(),
                        dst: matched_str.clone(),
                        size: stat.len(),
                        version: file_version_probe,
                    };
                    if files::identical_files(config, &probe_move, &matched_str, &target_ver).is_ok() {
                        operation = "stage-duplicate";
                        exact_duplicate = true;
                        canonical_dst = Some(matched_str);
                        canonical_version = Some(target_ver);
                        final_dst = config
                            .media
                            .join("pikpak/.face-cleanup-staging/archive-duplicates")
                            .join(&request.id)
                            .join(&hash(&json!(vid_list))[..16])
                            .join(&file_name);
                    }
                }
            }
            if operation != "stage-duplicate" {
                let alt = archive_resolution::unique_alternate_name_for(
                    config,
                    target_kind,
                    &name,
                    &file_name,
                    vid,
                    &planned_targets,
                    &mut dir_cache,
                )?;
                final_dst = target_base.join(&alt);
                renamed_keep_both = true;
            }
        }

        if operation != "stage-duplicate" {
            planned_targets.insert(files::folded_path(&final_dst));
        }
        let dst_str = final_dst.to_string_lossy().to_string();
        permissions::require_move_permissions_cached(
            Path::new(src),
            &final_dst,
            &mut permission_cache,
        )?;

        let file_version = files::fingerprint(src, stat);
        moves.push(FileMove {
            vids: vid_list.clone(),
            src: src.clone(),
            dst: dst_str.clone(),
            size: stat.len(),
            version: file_version.clone(),
        });
        scopes.push(MoveScope {
            source: ScopeRoot::Unorganized,
            destination: if operation == "stage-duplicate" {
                ScopeRoot::Staging
            } else if is_channel {
                ScopeRoot::Channel(name.clone())
            } else {
                ScopeRoot::Person(name.clone())
            },
        });
        rule_guards.push(json!({
            "vid": vid,
            "src": src,
            "dst": dst_str,
            "size": stat.len(),
            "fingerprint": file_version,
        }));

        let mut row = json!({
            "vid": vid,
            "name": file_name,
            "creator": name,
            "src": src,
            "original_path": src,
            "dst": canonical_dst.as_deref().unwrap_or(&dst_str),
            "original_dst": original_dst.to_string_lossy(),
            "size": stat.len(),
            "size_gb": (stat.len() as f64 / 1073741824.0 * 100.0).round() / 100.0,
            "mtime": files::mtime_ns(stat).parse::<i128>().unwrap_or(0) / 1_000_000,
            "at": at,
            "batch_id": request.id,
            "operation": operation,
            "renamed_keep_both": renamed_keep_both,
            "exact_duplicate": exact_duplicate,
            "conflict_policy": conflict_policy,
            "status": "ok",
        });
        if is_channel {
            row["target_kind"] = json!("channel");
        }
        if let Some(canon) = &canonical_dst {
            row["canonical"] = json!(canon);
        }
        if let Some(cv) = &canonical_version {
            row["canonical_version"] = json!(cv);
        }
        if let Some(note_text) = note {
            row["note"] = json!(note_text);
        }
        for (k, v) in origin.as_object().unwrap() {
            row[k] = v.clone();
        }
        planned_rows.push(row);
    }

    // Targeted local DB destination collision check (only checks planned dsts, never full scan).
    let dst_strings: Vec<String> = moves.iter().map(|f| f.dst.clone()).collect();
    for collision in query_path_collisions(config, &dst_strings)? {
        let col_path = collision["path"].as_str().map(files::folded_name);
        if moves.iter().any(|file| {
            col_path.as_deref().is_some_and(|p| {
                p == files::folded_name(&file.dst)
                    || p == files::folded_name(&metadata::win(config, &file.dst))
            }) && !file.vids.iter().any(|id| collision["vid"] == *id)
        }) {
            return Err(Error::conflict("目标路径已有其他本地视频或任务记录"));
        }
    }

    let ledger_rows: Vec<Value> = planned_rows
        .iter()
        .zip(&moves)
        .map(|(row, file)| {
            let mut val = row.clone();
            if row["operation"] == "stage-duplicate" {
                val["canonical"] = row["dst"].clone();
            }
            val["dst"] = json!(file.dst);
            val
        })
        .collect();
    let ledger = if config.ledger.exists() {
        let prepared = archive_ledger::prepare(config, &ledger_rows, &at, &request.id)?;
        if let Some(entries) = prepared["files"].as_array() {
            let conn = db::open_readonly(&config.ledger)?;
            for (idx, entry) in entries.iter().enumerate() {
                if entry["skipped"] == true {
                    continue;
                }
                if entry["entity_matches"]
                    .as_array()
                    .is_some_and(|rows| rows.len() > 1)
                {
                    return Err(Error::new(
                        409,
                        "ledger_conflict",
                        "Peach 人物或频道记录不唯一",
                    ));
                }
                let dst_name = Path::new(&moves[idx].dst)
                    .file_name()
                    .and_then(|s| s.to_str());
                for stub in entry["new_path_assets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    crate::archive_cancel::is_pure_scanner_stub(
                        &conn,
                        stub,
                        &entry["asset"],
                        dst_name,
                        Some(moves[idx].size as i64),
                    )
                    .map_err(|_| {
                        Error::new(
                            409,
                            "ledger_conflict",
                            "Peach 目标路径已有非扫描占位资产记录",
                        )
                        .at(&moves[idx].dst)
                    })?;
                }
            }
        }
        prepared
    } else {
        Value::Null
    };

    let mut optional_rule = Value::Null;
    let mut initial_result = json!({
        "ok": true,
        "id": request.id,
        "action": "review-confirm-archive",
        "saga_state": "planned",
        "creator": name,
        "target_kind": target_kind,
        "vids": ids,
        "moved": 0,
        "archived": 0,
        "staged": 0,
        "keep_both": 0,
        "errors": [],
    });
    if let Some(mark) = rules.first().cloned() {
        let mut opt = json!({
            "creator": name,
            "target_kind": target_kind,
            "mark": mark,
            "vids": ids,
            "guards": { "files": rule_guards },
            "at": at,
            "parent_id": request.id,
        });
        if rules.len() > 1 {
            opt["marks"] = json!(rules);
        }
        optional_rule = opt;
        initial_result["rule_warning"] = json!("归档已完成，账号规则尚未确认保存");
    }

    let total_bytes = moves.iter().map(|f| f.size).sum();
    let mut directories = BTreeSet::new();
    for file in &moves {
        let mut parent = Path::new(&file.dst).parent();
        while let Some(path) = parent {
            match path.symlink_metadata() {
                Ok(meta) => {
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return Err(
                            Error::conflict("目标父目录无效").at(path.display().to_string())
                        );
                    }
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    directories.insert(path.to_string_lossy().to_string());
                    parent = path.parent();
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    let mut directories = directories.into_iter().collect::<Vec<_>>();
    directories.sort_by_key(|p| Path::new(p).components().count());

    let jobs_path = config.base.join("processing/processing.db");
    let data = json!({
        "rows": planned_rows,
        "ledger": ledger,
        "videos": videos,
        "jobs": jobs,
        "creator": name,
        "target_kind": target_kind,
        "conflict_policy": conflict_policy,
        "optional_rule": optional_rule,
        "at": at,
    });

    Ok(Plan {
        id: request.id.clone(),
        request,
        version: String::new(),
        action: "review-confirm-archive".into(),
        person: if is_channel {
            String::new()
        } else {
            name.clone()
        },
        target_person: String::new(),
        files: moves,
        total_bytes,
        directories,
        ledger_version: String::new(),
        metadata_version: String::new(),
        execution: Some(ExecutionIntent {
            scopes,
            failure_policy: FailurePolicy::ContinueUnchanged,
            stores: AffectedStores {
                faces: config.base.join("faces.db").exists(),
                jobs: jobs_path.exists(),
                ledger: config.ledger.exists(),
            },
            data,
            result: initial_result,
        }),
    })
}

pub fn revalidate(config: &Config, plan: &Plan) -> Result<()> {
    let intent = plan
        .execution
        .as_ref()
        .ok_or_else(|| Error::conflict("确认归档计划缺少执行证据"))?;
    for (index, row) in intent.data["rows"].as_array().unwrap().iter().enumerate() {
        let _ = row;
        let file = &plan.files[index];
        let stat = review::safe_source(config, &file.src)?;
        if files::fingerprint(&file.src, &stat) != file.version {
            return Err(Error::conflict("源视频已变化"));
        }
    }
    Ok(())
}

pub fn snapshot(config: &Config, plan: &Plan, successful: &[usize]) -> Result<DomainSnapshot> {
    let data = &plan
        .execution
        .as_ref()
        .ok_or_else(|| Error::conflict("确认归档意图缺失"))?
        .data;
    let mut accepted = BTreeSet::new();
    for &i in successful {
        if i >= plan.files.len() || !accepted.insert(i) {
            return Err(Error::conflict("归档提交范围无效"));
        }
    }
    let mut selected_plan = plan.clone();
    selected_plan.files = successful.iter().map(|&i| plan.files[i].clone()).collect();
    let selected = |r: &Value| {
        successful.iter().find_map(|&i| {
            (plan.files[i].vids.iter().any(|id| r["vid"] == *id)
                || r["path"] == plan.files[i].src
                || r["path"] == metadata::win(config, &plan.files[i].src))
            .then_some(&plan.files[i])
        })
    };

    let videos = data["videos"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| selected(r).is_some())
        .cloned()
        .collect::<Vec<_>>();
    let mut after_videos = videos.clone();
    for row in &mut after_videos {
        let f = selected(row).unwrap();
        row["path"] = json!(f.dst);
        if row.get("name").is_some() {
            row["name"] = json!(Path::new(&f.dst).file_name().unwrap().to_string_lossy());
        }
        if row.get("collection").is_some() {
            row["collection"] = json!(Path::new(&f.dst).parent().unwrap().to_string_lossy());
        }
    }

    let jobs = data["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| selected(r).is_some())
        .cloned()
        .collect::<Vec<_>>();
    let mut after_jobs = jobs.clone();
    for row in &mut after_jobs {
        let f = selected(row).unwrap();
        row["path"] = json!(f.dst);
        row["name"] = json!(Path::new(&f.dst).file_name().unwrap().to_string_lossy());
        row["stage"] = json!("excluded");
        let old = review::task_data(row)?;
        row["data"] = json!(serde_json::to_string(&metadata::transform(
            config,
            &old,
            &selected_plan
        ))?);
    }

    let mut record_deltas = Vec::new();
    if !successful.is_empty() {
        let store = JsonRecordStore::new(config.clone());
        let at = data["at"].as_str().unwrap_or("");
        let name = data["creator"].as_str().unwrap_or("");
        let target_kind = crate::model::target_kind_str(&data["target_kind"]);
        let is_channel = target_kind == "channel";

        let history_rows = store
            .load_doc_opt(DocId::ArchiveHistory)?
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let mut history_seen = BTreeSet::<(String, String)>::new();
        for &i in successful {
            let mut row = data["rows"][i].clone();
            row["original_path"] = json!(plan.files[i].src);
            row["manifest"] = json!(format!("rust:{}", plan.id));
            row["win_dst"] = json!(metadata::win(config, row["dst"].as_str().unwrap()));
            if row["operation"] == "stage-duplicate" {
                row["staged_path"] = json!(plan.files[i].dst);
            }
            row["operation_id"] = json!(plan.id);
            append_archive_history_upsert_delta(
                &history_rows,
                &plan.id,
                row,
                &mut history_seen,
                &mut record_deltas,
            );
        }

        let mut staged_seen = BTreeSet::new();
        for &i in successful {
            if data["rows"][i]["operation"] == "stage-duplicate" {
                let f = &plan.files[i];
                if !staged_seen.insert(f.dst.clone()) {
                    continue;
                }
                let key = RecordKey::StagedPath(f.dst.clone());
                let before = store.read_record(DocId::StagingOrigins, &key)?;
                let after = Some(json!({
                    "operation": plan.id,
                    "action": "stage-duplicate",
                    "original_path": f.src,
                    "person": "",
                    "vids": f.vids,
                    "source": "native-receipt"
                }));
                if before != after {
                    record_deltas.push(RecordDelta {
                        doc: DocId::StagingOrigins,
                        key,
                        before,
                        after,
                    });
                }
            }
        }

        let mut override_seen = BTreeSet::new();
        for &i in successful {
            append_video_path_override_deltas(
                &store,
                &plan.files[i].vids,
                &plan.files[i].dst,
                &mut override_seen,
                &mut record_deltas,
            )?;
        }

        if is_channel {
            let (_, channels) = review::read(config, "channels-manual.json", json!([]))?;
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
            if old.as_ref() != Some(&next_channel) {
                record_deltas.push(RecordDelta {
                    doc: DocId::ChannelsManual,
                    key: RecordKey::Person(PersonKey::channel(name)),
                    before: old,
                    after: Some(next_channel),
                });
            }
        } else {
            let (_, people) = review::read(config, "people-manual.json", json!([]))?;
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
                "rep_thumb": old.as_ref().map(|v| v["rep_thumb"].clone()).unwrap_or(Value::Null),
            });
            if old.as_ref() != Some(&next_person) {
                record_deltas.push(RecordDelta {
                    doc: DocId::PeopleManual,
                    key: RecordKey::Person(PersonKey::creator(name)),
                    before: old,
                    after: Some(next_person),
                });
            }
            let (_, deleted) = review::read(config, "people-deleted.json", json!({}))?;
            if let Some(old_deleted) = deleted.as_object().unwrap().get(name).cloned() {
                record_deltas.push(RecordDelta {
                    doc: DocId::PeopleDeleted,
                    key: RecordKey::Person(PersonKey::creator(name)),
                    before: Some(old_deleted),
                    after: None,
                });
            }
        }

        record_deltas.extend(path_rewrite_record_deltas(
            config,
            &selected_plan,
            &[
                DocId::Report,
                DocId::ClaimsDetail,
                DocId::Clusters,
                DocId::TemplateOverrides,
                DocId::WatermarkMappings,
            ],
        )?);
    }

    let vids = successful
        .iter()
        .flat_map(|&i| plan.files[i].vids.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let paths = successful
        .iter()
        .flat_map(|&i| {
            [
                plan.files[i].src.clone(),
                plan.files[i].dst.clone(),
                metadata::win(config, &plan.files[i].src),
                metadata::win(config, &plan.files[i].dst),
            ]
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let faces_guard = db::Guard::LocalFiles {
        table: db::Table::Videos,
        vids: vids.clone(),
        paths: paths.clone(),
        before: videos.clone(),
        after: after_videos.clone(),
    };
    let jobs_guard = db::Guard::LocalFiles {
        table: db::Table::Tasks,
        vids,
        paths,
        before: jobs.clone(),
        after: after_jobs.clone(),
    };
    let ledger = if data["ledger"].is_null() {
        None
    } else {
        Some(archive_ledger::delta(&data["ledger"], successful)?)
    };

    Ok(DomainSnapshot {
        metadata: metadata::Snapshot {
            record_deltas,
            artifact_documents: vec![],
            faces_delta: if plan.execution.as_ref().unwrap().stores.faces {
                Some(db::Delta {
                    guards: vec![faces_guard],
                    tables: vec![archive_ledger::table(
                        db::Table::Videos,
                        vec!["vid".into()],
                        videos,
                        after_videos,
                    )],
                })
            } else {
                None
            },
            jobs_delta: if plan.execution.as_ref().unwrap().stores.jobs {
                Some(db::Delta {
                    guards: vec![jobs_guard],
                    tables: vec![archive_ledger::table(
                        db::Table::Tasks,
                        vec!["vid".into()],
                        jobs,
                        after_jobs,
                    )],
                })
            } else {
                None
            },
        },
        ledger,
    })
}

pub fn result(plan: &Plan, successful: &[usize], failures: &[Value]) -> Value {
    let data = &plan.execution.as_ref().unwrap().data;
    let rows = data["rows"].as_array().unwrap();
    let mut moved = 0usize;
    let mut staged = 0usize;
    let mut keep_both = 0usize;
    let mut moved_vids = Vec::new();
    let mut results = Vec::new();
    for &i in successful {
        let row = &rows[i];
        let op = row["operation"].as_str().unwrap_or("archive");
        if op == "stage-duplicate" {
            staged += 1;
        } else {
            moved += 1;
        }
        if row["renamed_keep_both"] == true {
            keep_both += 1;
        }
        if let Some(vid) = row["vid"].as_str() {
            moved_vids.push(vid.to_owned());
        }
        results.push(json!({
            "vid": row["vid"],
            "src": plan.files[i].src,
            "dst": plan.files[i].dst,
            "operation": op,
            "renamed_keep_both": row["renamed_keep_both"],
            "exact_duplicate": row["exact_duplicate"],
            "status": "done",
        }));
    }
    let mut errors = Vec::new();
    let mut failure_rows = Vec::new();
    for failure in failures {
        let idx = failure["file_index"].as_u64().map(|n| n as usize);
        let vid = idx
            .and_then(|i| rows.get(i))
            .and_then(|r| r["vid"].as_str())
            .or_else(|| failure["vid"].as_str())
            .unwrap_or("");
        let msg = failure["error"]["error"]
            .as_str()
            .unwrap_or("归档失败")
            .to_owned();
        if !errors.contains(&msg) {
            errors.push(msg.clone());
        }
        let mut item = failure.clone();
        item["vid"] = json!(vid);
        failure_rows.push(item);
    }
    let mut out = json!({
        "ok": failures.is_empty(),
        "id": plan.id,
        "action": "review-confirm-archive",
        "saga_state": if failures.is_empty() || !successful.is_empty() { "done" } else { "failed" },
        "creator": data["creator"],
        "target_kind": data["target_kind"],
        "vids": moved_vids,
        "archived": moved,
        "moved": moved,
        "staged": staged,
        "keep_both": keep_both,
        "results": results,
        "failures": failure_rows,
        "errors": errors,
        "manifest": format!("rust:{}", plan.id),
    });
    if data["optional_rule"].is_object() && !successful.is_empty() {
        out["rule_warning"] = json!("归档已完成，账号规则尚未确认保存");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive_api, engine::Engine, files::WriteGate, native, store};
    use rusqlite::Connection;
    use std::fs;

    struct TestFixture {
        root: PathBuf,
        config: Config,
    }

    impl TestFixture {
        fn new(tag: &str) -> Self {
            let tmp = fs::canonicalize("/tmp").unwrap();
            let root = tmp.join(format!("face-admin-person-fileops-rca-{tag}-{}", uuid::Uuid::new_v4()));
            let base = root.join("base");
            let media = root.join("media");
            let ledger = root.join("ledger.db");
            fs::create_dir_all(base.join("processing")).unwrap();
            fs::create_dir_all(base.join("watermarks")).unwrap();
            fs::create_dir_all(media.join("pikpak/My Telegram/sub")).unwrap();
            fs::create_dir_all(media.join("pikpak/creators")).unwrap();
            fs::write(root.join(".fileops-fixture"), "person file operations").unwrap();

            let faces_conn = Connection::open(base.join("faces.db")).unwrap();
            faces_conn
                .execute_batch("CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT, name TEXT, collection TEXT);")
                .unwrap();
            let config = Config {
                base,
                media,
                ledger,
                bind: "127.0.0.1:0".into(),
                token: None,
                fixture: Some(root.clone()),
                parity_root: None,
            };
            let _ = crate::processing_scheduler::open_or_init(&config).unwrap();
            let ledger_conn = Connection::open(&config.ledger).unwrap();
            ledger_conn
                .execute_batch(
                    "CREATE TABLE asset(id INTEGER PRIMARY KEY, location TEXT DEFAULT 'R', path TEXT, name TEXT, medium TEXT DEFAULT 'video', size INTEGER, disposal TEXT);
                     CREATE TABLE entity(id INTEGER PRIMARY KEY, kind TEXT, canonical_name TEXT, normalized_name TEXT, metadata_json TEXT, created_at TEXT, updated_at TEXT);
                     CREATE TABLE entity_alias(entity_id INTEGER, alias TEXT, PRIMARY KEY(entity_id, alias));
                     CREATE TABLE asset_entity(asset_id INTEGER, entity_id INTEGER, role TEXT, source TEXT, confidence REAL, metadata_json TEXT, first_seen_at TEXT, last_seen_at TEXT, PRIMARY KEY(asset_id, entity_id, role));",
                )
                .unwrap();

            Self { root, config }
        }

        fn add_video(&self, vid: &str, name: &str, content: &[u8], data: Value) -> PathBuf {
            let file_path = self.config.media.join("pikpak/My Telegram/sub").join(name);
            fs::create_dir_all(file_path.parent().unwrap()).unwrap();
            fs::write(&file_path, content).unwrap();
            let stat = fs::metadata(&file_path).unwrap();
            let path_str = file_path.to_string_lossy().to_string();
            let win_path = metadata::win(&self.config, &path_str);

            let faces = Connection::open(self.config.base.join("faces.db")).unwrap();
            faces
                .execute(
                    "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                    rusqlite::params![vid, &path_str, name, "My Telegram/sub"],
                )
                .unwrap();
            let proc = Connection::open(self.config.base.join("processing/processing.db")).unwrap();
            proc.execute(
                "INSERT INTO tasks(vid, path, name, size, mtime_ns, stage, retry_stage, batch_id, created_at, updated_at, manual, deferred, note, data)
                 VALUES(?, ?, ?, ?, ?, 'review', '', 'b1', 1.0, 1.0, 0, 0, '', ?)",
                rusqlite::params![
                    vid,
                    &path_str,
                    name,
                    stat.len() as i64,
                    files::mtime_ns(&stat),
                    serde_json::to_string(&data).unwrap(),
                ],
            )
            .unwrap();
            let ledger = Connection::open(&self.config.ledger).unwrap();
            ledger
                .execute(
                    "INSERT INTO asset(path, name, size) VALUES(?, ?, ?)",
                    rusqlite::params![win_path, name, stat.len() as i64],
                )
                .unwrap();
            file_path
        }

        fn fingerprint(&self, path: &Path) -> Value {
            let stat = fs::metadata(path).unwrap();
            json!({
                "path": path.to_string_lossy(),
                "size": stat.len(),
                "mtime_ns": files::mtime_ns(&stat),
            })
        }

        fn review_scope(&self, engine: &mut Engine, target_vids: &[&str]) -> (String, Value, Value) {
            let page = archive_api::execute(
                engine,
                "review-page",
                json!({"view": "all", "limit": 50}),
            )
            .unwrap();
            let session = page["session"].as_str().unwrap().to_owned();
            let group = json!({
                "key": page["group"]["key"].as_str().unwrap_or("none"),
                "deferred": false,
            });
            let mut tokens = serde_json::Map::new();
            for row in page["rows"].as_array().unwrap() {
                if let (Some(v), Some(tok)) = (row["vid"].as_str(), row["review_token"].as_str())
                    && target_vids.contains(&v)
                {
                    tokens.insert(v.to_owned(), json!(tok));
                }
            }
            assert_eq!(tokens.len(), target_vids.len(), "missing review tokens in page: {page}");
            (session, Value::Object(tokens), group)
        }
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn filename_suggestion_groups_stored_none_and_requires_explicit_archive() {
        let fx = TestFixture::new("filename-suggestion");
        let name = "AnotherArtist_clip.mp4";
        let source = fx.add_video(
            "v1",
            name,
            b"fixture-video",
            json!({
                "kind":"none", "ready":true, "text_complete":true, "face_complete":true,
                "watermark":{"status":"done","candidates":[{
                    "key":"a".repeat(64), "kind":"text", "platform":"unknown",
                    "text":"anotherartist", "frames":3, "score":0.95
                }]}
            }),
        );
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["v1"]);
        assert_eq!(group["key"], "person:AnotherArtist");
        let destination = fx.config.creators().join("AnotherArtist").join(name);
        assert!(source.exists() && !destination.exists());
        let result = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id":uuid::Uuid::new_v4().to_string(), "vids":["v1"],
                "creator":"AnotherArtist", "target_kind":"creator", "source":"review",
                "source_id":group["key"], "review_session":session, "review_tokens":tokens,
                "review_group":group, "fingerprints":{"v1":fx.fingerprint(&source)}
            }),
        )
        .unwrap();
        assert_eq!(result["archived"], 1);
        assert!(destination.exists());
        let (_, mappings) =
            review::read(&fx.config, "watermarks/mappings.json", json!({})).unwrap();
        assert_eq!(mappings, json!({}));
    }

    #[test]
    fn person_direct_confirm_archive_and_optional_rule_bypass_queue() {
        let fx = TestFixture::new("person");
        let wm_key = "a".repeat(64);
        let p1 = fx.add_video(
            "v1",
            "clip1.mp4",
            b"video-bytes-one",
            json!({
                "kind": "none",
                "ready": true,
                "text_complete": true,
                "face_complete": true,
                "watermark": {
                    "status": "done",
                    "candidates": [{
                        "key": wm_key,
                        "kind": "account",
                        "platform": "onlyfans",
                        "token": "@alice",
                        "text": "onlyfans.com/alice",
                        "frames": 4
                    }]
                }
            }),
        );
        // Second unrelated pending task carrying the same watermark key -> should be requeued by optional_rule
        let _p2 = fx.add_video(
            "v2",
            "clip2.mp4",
            b"video-bytes-two",
            json!({
                "kind": "none",
                "ready": true,
                "text_complete": true,
                "face_complete": true,
                "watermark": {
                    "status": "done",
                    "candidates": [{
                        "key": wm_key,
                        "kind": "account",
                        "platform": "onlyfans",
                        "token": "@alice",
                        "text": "onlyfans.com/alice",
                        "frames": 3
                    }]
                }
            }),
        );

        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["v1"]);
        let op_id = uuid::Uuid::new_v4().to_string();
        let res = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": op_id,
                "vids": ["v1"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "source_id": "none",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "watermark_keys": [&wm_key],
                "fingerprints": { "v1": fx.fingerprint(&p1) },
            }),
        )
        .unwrap();

        assert_eq!(res["ok"], true);
        assert_eq!(res["moved"], 1);
        assert_eq!(res["archived"], 1);
        assert!(res.get("rule_warning").is_none(), "rule should save cleanly: {res}");

        let dst = fx.config.creators().join("Alice/clip1.mp4");
        assert!(!p1.exists());
        assert!(dst.exists());
        // Never writes integration-queue.json
        assert!(!fx.config.base.join("integration-queue.json").exists());

        // Watermark mapping saved and v2 requeued
        let (_, mappings) = review::read(&fx.config, "watermarks/mappings.json", json!({})).unwrap();
        assert_eq!(mappings[&wm_key]["creator"], "Alice");
        let proc = Connection::open(fx.config.base.join("processing/processing.db")).unwrap();
        let v1_stage: String = proc
            .query_row("SELECT stage FROM tasks WHERE vid='v1'", [], |r| r.get(0))
            .unwrap();
        let v2_stage: String = proc
            .query_row("SELECT stage FROM tasks WHERE vid='v2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v1_stage, "excluded");
        assert_eq!(v2_stage, "queued");

        // Peach ledger updated with 1 creator entity + 1 link
        let ledger = Connection::open(&fx.config.ledger).unwrap();
        let entity_cnt: i64 = ledger
            .query_row("SELECT count(*) FROM entity WHERE kind='creator' AND canonical_name='Alice'", [], |r| r.get(0))
            .unwrap();
        let link_cnt: i64 = ledger
            .query_row("SELECT count(*) FROM asset_entity WHERE role='creator'", [], |r| r.get(0))
            .unwrap();
        let asset_path: String = ledger
            .query_row("SELECT path FROM asset WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entity_cnt, 1);
        assert_eq!(link_cnt, 1);
        assert_eq!(asset_path, metadata::win(&fx.config, &dst.to_string_lossy()));

        // Outbox saga reached 'done'
        let state_db = Connection::open(fx.config.state_db()).unwrap();
        let saga: String = state_db
            .query_row("SELECT saga_state FROM archive_outbox WHERE op_id=?", [&op_id], |r| r.get(0))
            .unwrap();
        assert_eq!(saga, "done");
    }

    #[test]
    fn channel_confirm_archive_creates_missing_collection_root() {
        let fx = TestFixture::new("channel");
        assert!(!fx.config.channels().exists(), "channels/ must start absent");
        let src = fx.add_video("vc1", "ch1.mp4", b"channel-video", json!({"kind": "none", "ready": true}));

        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vc1"]);
        let op_id = uuid::Uuid::new_v4().to_string();
        let res = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": op_id,
                "vids": ["vc1"],
                "creator": "StudioX",
                "target_kind": "channel",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vc1": fx.fingerprint(&src) },
            }),
        )
        .unwrap();

        assert_eq!(res["ok"], true);
        assert_eq!(res["moved"], 1);
        assert_eq!(res["target_kind"], "channel");
        let dst = fx.config.channels().join("StudioX/ch1.mp4");
        assert!(dst.exists());
        assert!(!src.exists());

        let ledger = Connection::open(&fx.config.ledger).unwrap();
        let studio_cnt: i64 = ledger
            .query_row("SELECT count(*) FROM entity WHERE kind='studio' AND canonical_name='StudioX'", [], |r| r.get(0))
            .unwrap();
        let studio_link: i64 = ledger
            .query_row("SELECT count(*) FROM asset_entity WHERE role='studio'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(studio_cnt, 1);
        assert_eq!(studio_link, 1);
    }

    #[test]
    fn name_collision_defaults_to_keep_both_and_supports_exact_duplicate_staging() {
        let fx = TestFixture::new("collision");
        fs::create_dir_all(fx.config.creators().join("Bob")).unwrap();
        let existing_dst = fx.config.creators().join("Bob/same.mp4");
        fs::write(&existing_dst, b"identical-content").unwrap();

        // 1. Default keep-both preserves both files even if content differs or matches
        let src1 = fx.add_video("vk1", "same.mp4", b"different-content", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (s1, t1, g1) = fx.review_scope(&mut engine, &["vk1"]);
        let res1 = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vk1"],
                "creator": "Bob",
                "target_kind": "creator",
                "source": "review",
                "review_session": s1,
                "review_tokens": t1,
                "review_group": g1,
                "fingerprints": { "vk1": fx.fingerprint(&src1) },
            }),
        )
        .unwrap();
        assert_eq!(res1["ok"], true);
        assert_eq!(res1["moved"], 1);
        assert_eq!(res1["keep_both"], 1);
        assert_eq!(res1["staged"], 0);
        assert!(existing_dst.exists());
        assert_eq!(fs::read(&existing_dst).unwrap(), b"identical-content");
        let kept_dst = PathBuf::from(res1["results"][0]["dst"].as_str().unwrap());
        assert!(kept_dst.exists());
        assert!(kept_dst.file_name().unwrap().to_string_lossy().contains("保留两份"));

        // 2. With conflict_policy = "stage-duplicate-if-exact", exact duplicate verified via identical_files goes to staging
        let src2 = fx.add_video("vk2", "same.mp4", b"identical-content", json!({"kind": "none", "ready": true}));
        let (s2, t2, g2) = fx.review_scope(&mut engine, &["vk2"]);
        let res2 = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vk2"],
                "creator": "Bob",
                "target_kind": "creator",
                "source": "review",
                "review_session": s2,
                "review_tokens": t2,
                "review_group": g2,
                "conflict_policy": "stage-duplicate-if-exact",
                "fingerprints": { "vk2": fx.fingerprint(&src2) },
            }),
        )
        .unwrap();
        assert_eq!(res2["ok"], true);
        assert_eq!(res2["staged"], 1);
        assert_eq!(res2["moved"], 0);
        assert!(!src2.exists());
        let staged_dst = PathBuf::from(res2["results"][0]["dst"].as_str().unwrap());
        assert!(staged_dst.exists());
        assert!(staged_dst.to_string_lossy().contains(".face-cleanup-staging"));
    }

    #[test]
    fn duplicate_op_id_replays_idempotently_and_rejects_scope_change() {
        let fx = TestFixture::new("idempotent");
        let src = fx.add_video("vid1", "one.mp4", b"bytes-1", json!({"kind": "none", "ready": true}));
        let fp = fx.fingerprint(&src);
        let op_id = uuid::Uuid::new_v4().to_string();

        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vid1"]);
        let req_body = json!({
            "operation_id": op_id,
            "vids": ["vid1"],
            "creator": "Carol",
            "target_kind": "creator",
            "source": "review",
            "review_session": session,
            "review_tokens": tokens,
            "review_group": group,
            "fingerprints": { "vid1": fp },
        });
        let first = archive_api::execute(&mut engine, "review-confirm-archive", req_body.clone()).unwrap();
        let replay = archive_api::execute(&mut engine, "review-confirm-archive", req_body).unwrap();
        assert_eq!(first, replay);

        // Changing creator with the same op_id must 409 Conflict
        let err = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": op_id,
                "vids": ["vid1"],
                "creator": "OtherPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vid1": fp },
            }),
        )
        .unwrap_err();
        assert_eq!(err.status, 409);

        let ledger = Connection::open(&fx.config.ledger).unwrap();
        let link_cnt: i64 = ledger
            .query_row("SELECT count(*) FROM asset_entity", [], |r| r.get(0))
            .unwrap();
        assert_eq!(link_cnt, 1);
    }

    #[test]
    fn crash_recovery_at_planned_moved_and_ledgered_converges_without_duplicate_links() {
        for crash_phase in ["admitted", "saga_moved", "saga_ledgered"] {
            let fx = TestFixture::new(&format!("crash-{crash_phase}"));
            let src = fx.add_video("vc", "crash.mp4", b"crash-bytes", json!({"kind": "none", "ready": true}));
            let mut engine = Engine::new(fx.config.clone()).unwrap();
            let (session, tokens, group) = fx.review_scope(&mut engine, &["vc"]);
            let op_id = uuid::Uuid::new_v4().to_string();
            let req_payload = json!({
                "vids": ["vc"],
                "creator": "CrashPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vc": fx.fingerprint(&src) },
            });
            let req = archive_api::request(op_id.clone(), "review-confirm-archive", req_payload);
            let plan = native::plan(&fx.config, req).unwrap();
            let domain = native::snapshot(&fx.config, &plan, &[0]).unwrap();

            let gate = WriteGate::acquire(&fx.config, &plan.id).unwrap();
            let evidence = json!({
                "schema": 2,
                "domain": domain,
                "files": [{
                    "file_index": 0,
                    "src": plan.files[0].src,
                    "dst": plan.files[0].dst,
                    "source_identity": files::identity(&fs::metadata(&src).unwrap()),
                    "move_evidence": files::MoveEvidence {
                        source_parent: files::parent_identity(&plan.files[0].src).unwrap(),
                        destination_parent: Value::Null,
                        copy: None,
                        restored: None,
                    }
                }],
                "gate": gate.evidence().unwrap(),
            });
            engine.store.admit(&plan, evidence).unwrap();
            // Inject fault at the specified Saga boundary
            fs::write(
                fx.root.join("rust-fault.json"),
                json!({"phase": crash_phase, "mode": "error"}).to_string(),
            )
            .unwrap();
            if crash_phase == "admitted" {
                assert!(crate::fault::checkpoint(&fx.config, "admitted").is_err());
            } else {
                assert!(engine.execute(&plan, &domain).is_err());
            }
            // Clear fault and simulate process restart via Engine::new()
            fs::remove_file(fx.root.join("rust-fault.json")).unwrap();
            drop(engine);
            drop(gate);

            let recovered = Engine::new(fx.config.clone()).unwrap();
            let rec = recovered.store.get(&op_id).unwrap().unwrap();
            assert_eq!(rec.status, "complete", "phase {crash_phase} failed to converge");
            let saga = store::saga_state(&recovered.store.db, &op_id).unwrap();
            assert_eq!(saga.as_deref(), Some("done"));
            assert!(!src.exists());
            assert!(fx.config.creators().join("CrashPerson/crash.mp4").exists());

            let ledger = Connection::open(&fx.config.ledger).unwrap();
            let ent_cnt: i64 = ledger
                .query_row("SELECT count(*) FROM entity WHERE canonical_name='CrashPerson'", [], |r| r.get(0))
                .unwrap();
            let link_cnt: i64 = ledger
                .query_row("SELECT count(*) FROM asset_entity", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ent_cnt, 1, "duplicate entity on {crash_phase}");
            assert_eq!(link_cnt, 1, "duplicate link on {crash_phase}");
        }
    }

    #[test]
    fn queued_cancel_fences_without_unarchive_and_done_unarchives_cleanly() {
        let fx = TestFixture::new("cancel-vs-unarchive");
        let src_q = fx.add_video("vq", "queued.mp4", b"queued-bytes", json!({"kind": "none", "ready": true}));
        let src_d = fx.add_video("vd", "done.mp4", b"done-bytes", json!({"kind": "none", "ready": true}));

        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vq", "vd"]);
        drop(engine);

        // 1. Enqueue vq as 'queued', then cancel before execution -> cancelled without touching files
        let queued_id = uuid::Uuid::new_v4().to_string();
        let body_q = json!({
            "vids": ["vq"],
            "creator": "UndoPerson",
            "target_kind": "creator",
            "source": "review",
            "review_session": session,
            "review_tokens": {"vq": tokens["vq"]},
            "review_group": group,
            "fingerprints": { "vq": fx.fingerprint(&src_q) },
        });
        let placeholder = archive_api::request(queued_id.clone(), "review-confirm-archive", body_q.clone());
        let placeholder_plan = Plan {
            id: queued_id.clone(),
            request: placeholder,
            version: String::new(),
            action: "review-confirm-archive".into(),
            person: String::new(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store::enqueue_idempotent_archive(
            &fx.config.state_db(),
            &queued_id,
            "review-confirm-archive",
            &body_q,
            &placeholder_plan,
        )
        .unwrap();

        let cancel_res = store::cancel_queued_archive(&fx.config.state_db(), &queued_id).unwrap();
        assert_eq!(cancel_res["cancelled"], true);
        assert_eq!(cancel_res["saga_state"], "cancelled");
        assert!(src_q.exists(), "cancelled queued op must never move source file");

        // Late execution of fenced queued_id must be rejected
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let late_err = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": queued_id,
                "vids": ["vq"],
                "creator": "UndoPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": {"vq": tokens["vq"]},
                "review_group": group,
                "fingerprints": { "vq": fx.fingerprint(&src_q) },
            }),
        )
        .unwrap_err();
        assert_eq!(late_err.status, 409);

        // 2. Confirm-archive vd to done, then cancel returns can_unarchive=true, then archive-unarchive restores it
        let done_id = uuid::Uuid::new_v4().to_string();
        let done_res = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": done_id,
                "vids": ["vd"],
                "creator": "UndoPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": {"vd": tokens["vd"]},
                "review_group": group,
                "fingerprints": { "vd": fx.fingerprint(&src_d) },
            }),
        )
        .unwrap();
        assert_eq!(done_res["ok"], true);
        assert!(!src_d.exists());

        let after_done_cancel = store::cancel_queued_archive(&fx.config.state_db(), &done_id).unwrap();
        assert_eq!(after_done_cancel["cancelled"], false);
        assert_eq!(after_done_cancel["can_unarchive"], true);

        let unarchive_res = archive_api::execute(
            &mut engine,
            "archive-unarchive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vid": "vd",
                "op_id": done_id,
            }),
        )
        .unwrap();
        assert_eq!(unarchive_res["ok"], true);
        assert_eq!(unarchive_res["auto_opt_out"], true);
        assert!(src_d.exists(), "archive-unarchive must restore original path");
        let proc = Connection::open(fx.config.base.join("processing/processing.db")).unwrap();
        let (stage, auto_opt_out): (String, i64) = proc
            .query_row("SELECT stage, auto_opt_out FROM tasks WHERE vid='vd'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(stage, "review");
        assert_eq!(auto_opt_out, 1);

        // Verify archive-records reports completed history and no dead letters
        let recs = archive_api::records(&fx.config).unwrap();
        assert_eq!(recs["counts"]["dead_letters"], 0);
        assert_eq!(recs["counts"]["history"], 1);
    }

    #[test]
    fn dead_letter_records_surface_failed_op_and_clear_after_server_retry_succeeds() {
        let fx = TestFixture::new("dead-letter");
        let src = fx.add_video("vdl", "dl.mp4", b"dl-bytes", json!({"kind": "none", "ready": true}));
        let fp = fx.fingerprint(&src);
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vdl"]);

        // Simulate a transient writer_busy rejection after enqueue -> retryable=true
        let bad_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "operation_id": bad_id,
            "vids": ["vdl"],
            "creator": "RetryPerson",
            "target_kind": "creator",
            "source": "review",
            "review_session": session,
            "review_tokens": tokens,
            "review_group": group,
            "fingerprints": { "vdl": fp },
        });
        let placeholder = archive_api::request(bad_id.clone(), "review-confirm-archive", body.clone());
        let placeholder_plan = Plan {
            id: bad_id.clone(),
            request: placeholder,
            version: String::new(),
            action: "review-confirm-archive".into(),
            person: String::new(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store::enqueue_idempotent_archive(
            &fx.config.state_db(),
            &bad_id,
            "review-confirm-archive",
            &body,
            &placeholder_plan,
        )
        .unwrap();

        let op_err = crate::model::OperationError::from_error(&Error::new(
            503,
            "writer_busy",
            "执行队列繁忙，请稍后重试",
        ));
        assert!(op_err.retryable);
        engine.store.reject(&bad_id, &op_err).unwrap();

        let before = archive_api::records(&fx.config).unwrap();
        assert_eq!(before["counts"]["dead_letters"], 1);
        assert_eq!(before["dead_letters"][0]["id"], bad_id);
        assert_eq!(before["dead_letters"][0]["code"], "writer_busy");
        assert_eq!(before["dead_letters"][0]["retryable"], true);

        // Server-side retry derives deterministic retry_id from bad_id, executes, and clears dead letter
        let ok_res = archive_api::execute(
            &mut engine,
            "archive-retry",
            json!({ "op_id": bad_id }),
        )
        .unwrap();
        assert_eq!(ok_res["ok"], true);
        assert_eq!(ok_res["moved"], 1);
        let retry_id_1 = ok_res["id"].as_str().unwrap().to_owned();
        assert_ne!(retry_id_1, bad_id);
        // Replaying archive-retry with same op_id returns the exact same deterministic retry_id & receipt
        let replay = archive_api::execute(
            &mut engine,
            "archive-retry",
            json!({ "op_id": bad_id }),
        )
        .unwrap();
        assert_eq!(replay["id"], retry_id_1);

        let after = archive_api::records(&fx.config).unwrap();
        assert_eq!(after["counts"]["dead_letters"], 0);
        assert_eq!(after["counts"]["history"], 1);
    }

    #[test]
    fn non_retryable_review_errors_are_blocked_from_server_retry() {
        for code in [
            "interrupted_before_start",
            "review_material_changed",
            "review_session_expired",
            "review_not_viewed",
        ] {
            let fx = TestFixture::new(&format!("nonretry-{code}"));
            let src = fx.add_video("vnr", "nr.mp4", b"nr-bytes", json!({"kind": "none", "ready": true}));
            let mut engine = Engine::new(fx.config.clone()).unwrap();
            let (session, tokens, group) = fx.review_scope(&mut engine, &["vnr"]);
            let op_id = uuid::Uuid::new_v4().to_string();
            let body = json!({
                "vids": ["vnr"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vnr": fx.fingerprint(&src) },
            });
            let placeholder = archive_api::request(op_id.clone(), "review-confirm-archive", body.clone());
            let placeholder_plan = Plan {
                id: op_id.clone(),
                request: placeholder,
                version: String::new(),
                action: "review-confirm-archive".into(),
                person: String::new(),
                target_person: String::new(),
                files: vec![],
                total_bytes: 0,
                directories: vec![],
                ledger_version: String::new(),
                metadata_version: String::new(),
                execution: None,
            };
            store::enqueue_idempotent_archive(
                &fx.config.state_db(),
                &op_id,
                "review-confirm-archive",
                &body,
                &placeholder_plan,
            )
            .unwrap();
            let op_err = crate::model::OperationError::from_error(&Error::new(
                409,
                code,
                "人工决定或材料已变化",
            ));
            engine.store.reject(&op_id, &op_err).unwrap();

            let recs = archive_api::records(&fx.config).unwrap();
            assert_eq!(recs["counts"]["dead_letters"], 1);
            assert_eq!(recs["dead_letters"][0]["retryable"], false, "code {code} must not be retryable");

            let retry_err = archive_api::execute(&mut engine, "archive-retry", json!({ "op_id": op_id })).unwrap_err();
            assert_eq!(retry_err.status, 409);
        }
    }

    #[test]
    fn partial_failure_filters_retryable_subset_per_item() {
        let fx = TestFixture::new("partial-per-item");
        let s1 = fx.add_video("vpf1", "pf1.mp4", b"pf1-bytes", json!({"kind": "none", "ready": true}));
        let s2 = fx.add_video("vpf2", "pf2.mp4", b"pf2-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vpf1", "vpf2"]);

        let op_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "vids": ["vpf1", "vpf2"],
            "creator": "PartialFilterPerson",
            "target_kind": "creator",
            "source": "review",
            "review_session": session,
            "review_tokens": tokens,
            "review_group": group,
            "fingerprints": { "vpf1": fx.fingerprint(&s1), "vpf2": fx.fingerprint(&s2) },
        });
        let plan = native::plan(
            &fx.config,
            archive_api::request(op_id.clone(), "review-confirm-archive", body),
        )
        .unwrap();
        let partial_res = json!({
            "ok": false,
            "id": op_id,
            "action": "review-confirm-archive",
            "vids": [],
            "moved": 0,
            "staged": 0,
            "failures": [
                {
                    "vid": "vpf1",
                    "error": { "code": "source_changed", "error": "源文件已变化" }
                },
                {
                    "vid": "vpf2",
                    "error": { "code": "storage_unavailable", "error": "存储暂不可用" }
                }
            ],
            "errors": ["源文件已变化", "存储暂不可用"]
        });
        engine.store.admit(&plan, json!({"schema": 2})).unwrap();
        engine.store.complete(&plan, &partial_res).unwrap();

        let recs = archive_api::records(&fx.config).unwrap();
        assert_eq!(recs["counts"]["dead_letters"], 1);
        assert_eq!(recs["dead_letters"][0]["status"], "partial_failed");
        assert_eq!(recs["dead_letters"][0]["retryable"], true);
        assert_eq!(recs["dead_letters"][0]["code"], "storage_unavailable");

        // Retry only archives the retryable item (vpf2) and leaves non-retryable vpf1 untouched
        let res = archive_api::execute(&mut engine, "archive-retry", json!({ "op_id": op_id })).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["vids"], json!(["vpf2"]));
        assert!(s1.exists(), "non-retryable vpf1 must NOT be moved by retry");
        assert!(!s2.exists(), "retryable vpf2 should be archived");
    }

    #[test]
    fn progress_none_handles_empty_table_and_latest_unarchive_without_503_or_409() {
        let fx = TestFixture::new("progress-none");
        let src = fx.add_video("vpn", "pn.mp4", b"pn-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();

        // 1. Empty operations table -> Ok({"job": null}), never 503 no query solution
        let empty = archive_api::progress(&fx.config, None).unwrap();
        assert_eq!(empty["job"], Value::Null);

        // 2. Confirm-archive then archive-unarchive (so latest row in operations is archive-unarchive)
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vpn"]);
        let confirm_id = uuid::Uuid::new_v4().to_string();
        archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": confirm_id,
                "vids": ["vpn"],
                "creator": "ProgPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vpn": fx.fingerprint(&src) },
            }),
        )
        .unwrap();
        archive_api::execute(
            &mut engine,
            "archive-unarchive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vid": "vpn",
                "op_id": confirm_id,
            }),
        )
        .unwrap();

        // progress(None) must skip archive-unarchive and return confirm_id cleanly (not 409)
        let latest = archive_api::progress(&fx.config, None).unwrap();
        assert_eq!(latest["job"]["id"], confirm_id);
        assert_eq!(latest["job"]["status"], "complete");
    }

    #[test]
    fn target_ledger_asset_with_links_returns_409_conflict_and_preserves_existing_ledger_rows() {
        let fx = TestFixture::new("ledger-conflict");
        let src = fx.add_video("vlc", "rated.mp4", b"new-source-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vlc"]);

        // Seed an existing Peach asset at target path (empty disk at creators/RatedCreator/rated.mp4)
        // with an entity link (rating/creator link) that MUST NOT be deleted!
        let target_dst = fx.config.creators().join("RatedCreator/rated.mp4");
        let win_dst = metadata::win(&fx.config, &target_dst.to_string_lossy());
        let ledger = Connection::open(&fx.config.ledger).unwrap();
        ledger
            .execute(
                "INSERT INTO entity(id, kind, canonical_name, normalized_name) VALUES(99, 'creator', 'RatedCreator', 'ratedcreator')",
                [],
            )
            .unwrap();
        ledger
            .execute(
                "INSERT INTO asset(id, path, name, size) VALUES(888, ?, 'rated.mp4', 999)",
                [&win_dst],
            )
            .unwrap();
        ledger
            .execute(
                "INSERT INTO asset_entity(asset_id, entity_id, role, source) VALUES(888, 99, 'creator', 'peach-manual')",
                [],
            )
            .unwrap();
        drop(ledger);

        let err = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vlc"],
                "creator": "RatedCreator",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vlc": fx.fingerprint(&src) },
            }),
        )
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "ledger_conflict");
        assert!(src.exists(), "source file must remain untouched on ledger_conflict");

        let ledger = Connection::open(&fx.config.ledger).unwrap();
        let target_asset_exists: bool = ledger
            .query_row("SELECT EXISTS(SELECT 1 FROM asset WHERE id=888)", [], |r| r.get(0))
            .unwrap();
        let target_link_exists: bool = ledger
            .query_row("SELECT EXISTS(SELECT 1 FROM asset_entity WHERE asset_id=888 AND entity_id=99)", [], |r| r.get(0))
            .unwrap();
        assert!(target_asset_exists, "existing Peach asset must be preserved");
        assert!(target_link_exists, "existing Peach asset_entity link must be preserved");
    }

    #[test]
    fn gate_acquired_concurrent_cancel_and_planning_crash_restart_preserve_writer() {
        // 1. Concurrent cancel while gate+planning is active returns cancelled=false, does not lock writes
        let fx = TestFixture::new("gate-cancel");
        let src = fx.add_video("vgc", "gate.mp4", b"gate-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vgc"]);
        let op_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "vids": ["vgc"],
            "creator": "GatePerson",
            "target_kind": "creator",
            "source": "review",
            "review_session": session,
            "review_tokens": tokens,
            "review_group": group,
            "fingerprints": { "vgc": fx.fingerprint(&src) },
        });
        let placeholder = archive_api::request(op_id.clone(), "review-confirm-archive", body.clone());
        let placeholder_plan = Plan {
            id: op_id.clone(),
            request: placeholder,
            version: String::new(),
            action: "review-confirm-archive".into(),
            person: String::new(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store::enqueue_idempotent_archive(
            &fx.config.state_db(),
            &op_id,
            "review-confirm-archive",
            &body,
            &placeholder_plan,
        )
        .unwrap();
        // Acquire gate and claim queued->running/planning (same sequence as execute_direct_inner)
        let gate = WriteGate::acquire(&fx.config, &op_id).unwrap();
        engine.store.claim_queued_for_execution(&op_id).unwrap();
        engine.store.remember_gate(&op_id, &gate.evidence().unwrap()).unwrap();
        let cancel_while_planning = store::cancel_queued_archive(&fx.config.state_db(), &op_id).unwrap();
        assert_eq!(cancel_while_planning["cancelled"], false);
        assert_eq!(cancel_while_planning["status"], "running");

        // Simulate crash during planning (evidence IS NULL, gate held) and restart
        drop(engine);
        drop(gate);
        let mut restarted = Engine::new(fx.config.clone()).unwrap();
        assert!(!restarted.store.blocked().unwrap(), "planning crash must not lock global writes");
        assert_eq!(restarted.store.get(&op_id).unwrap().unwrap().status, "rejected");

        // Subsequent archive write succeeds cleanly with fresh op_id
        let next_res = archive_api::execute(
            &mut restarted,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vgc"],
                "creator": "GatePerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vgc": fx.fingerprint(&src) },
            }),
        )
        .unwrap();
        assert_eq!(next_res["ok"], true);

        // 2. Non-review-confirm-archive action cannot be cancelled via cancel_queued_archive
        let other_id = uuid::Uuid::new_v4().to_string();
        let other_plan = Plan {
            id: other_id.clone(),
            request: archive_api::request(other_id.clone(), "archive", json!({})),
            version: String::new(),
            action: "archive".into(),
            person: String::new(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store::enqueue_idempotent_archive(
            &fx.config.state_db(),
            &other_id,
            "archive",
            &json!({}),
            &other_plan,
        )
        .unwrap();
        let err = store::cancel_queued_archive(&fx.config.state_db(), &other_id).unwrap_err();
        assert_eq!(err.status, 409);
    }

    #[test]
    fn missing_or_invalid_delivery_token_and_bad_source_or_target_kind_rejected() {
        let fx = TestFixture::new("delivery-guard");
        let src = fx.add_video("vdg", "dg.mp4", b"dg-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vdg"]);

        // 1. source="all" rejected
        let err_src = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vdg"],
                "creator": "Alice",
                "source": "all",
                "review_session": session,
                "review_tokens": tokens,
                "fingerprints": { "vdg": fx.fingerprint(&src) },
            }),
        )
        .unwrap_err();
        assert_eq!(err_src.status, 400);

        // 2. unknown target_kind rejected
        let err_tk = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vdg"],
                "creator": "Alice",
                "target_kind": "unknown_kind",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "fingerprints": { "vdg": fx.fingerprint(&src) },
            }),
        )
        .unwrap_err();
        assert_eq!(err_tk.status, 400);

        // 3. bogus review_token rejected 409
        let err_tok = archive_api::execute(
            &mut engine,
            "review-confirm-archive",
            json!({
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "vids": ["vdg"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": { "vdg": uuid::Uuid::new_v4().to_string() },
                "review_group": group,
                "fingerprints": { "vdg": fx.fingerprint(&src) },
            }),
        )
        .unwrap_err();
        assert_eq!(err_tok.status, 409);
        assert_eq!(err_tok.code, "review_not_viewed");
    }

    #[test]
    fn partial_failure_only_marks_succeeded_vids_in_session_and_dispositions() {
        let fx = TestFixture::new("partial-fail");
        let s1 = fx.add_video("vp1", "ok.mp4", b"ok-bytes", json!({"kind": "none", "ready": true}));
        let s2 = fx.add_video("vp2", "fail.mp4", b"fail-bytes", json!({"kind": "none", "ready": true}));
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let (session, tokens, group) = fx.review_scope(&mut engine, &["vp1", "vp2"]);

        let op_id = uuid::Uuid::new_v4().to_string();
        let req = archive_api::request(
            op_id.clone(),
            "review-confirm-archive",
            json!({
                "vids": ["vp1", "vp2"],
                "creator": "PartialPerson",
                "target_kind": "creator",
                "source": "review",
                "review_session": session,
                "review_tokens": tokens,
                "review_group": group,
                "fingerprints": { "vp1": fx.fingerprint(&s1), "vp2": fx.fingerprint(&s2) },
            }),
        );
        let plan = native::plan(&fx.config, req).unwrap();
        let domain = native::snapshot(&fx.config, &plan, &[0, 1]).unwrap();
        // Mutate vp2 source AFTER plan so vp2 fails pre-move under ContinueUnchanged while vp1 succeeds
        fs::write(&s2, b"mutated-after-plan").unwrap();
        let gate = WriteGate::acquire(&fx.config, &op_id).unwrap();
        let evidence = json!({
            "schema": 2,
            "domain": domain,
            "files": [
                {"file_index": 0, "src": plan.files[0].src, "dst": plan.files[0].dst, "source_identity": files::identity(&fs::metadata(&s1).unwrap()), "move_evidence": files::MoveEvidence { source_parent: files::parent_identity(&plan.files[0].src).unwrap(), destination_parent: Value::Null, copy: None, restored: None }},
                {"file_index": 1, "src": plan.files[1].src, "dst": plan.files[1].dst, "source_identity": files::identity(&fs::metadata(&s2).unwrap()), "move_evidence": files::MoveEvidence { source_parent: files::parent_identity(&plan.files[1].src).unwrap(), destination_parent: Value::Null, copy: None, restored: None }}
            ],
            "gate": gate.evidence().unwrap(),
        });
        engine.store.admit(&plan, evidence).unwrap();
        let res = engine.execute(&plan, &domain).unwrap();
        gate.release().unwrap();

        assert_eq!(res["ok"], false);
        assert_eq!(res["vids"], json!(["vp1"]));
        assert_eq!(res["failures"].as_array().unwrap().len(), 1);
        assert_eq!(res["failures"][0]["vid"], "vp2");

        // review-page with same session: vp1 is excluded/completed, vp2 remains visible!
        let page_after = archive_api::execute(
            &mut engine,
            "review-page",
            json!({"session": session, "view": "all", "group": group["key"], "limit": 50}),
        )
        .unwrap();
        let visible_vids: Vec<&str> = page_after["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["vid"].as_str())
            .collect();
        assert!(!visible_vids.contains(&"vp1"));
        assert!(visible_vids.contains(&"vp2"), "failed vp2 must stay visible: {visible_vids:?}");
    }

    #[test]
    fn operations_db_remains_v11_compatible_for_rollback() {
        let fx = TestFixture::new("v11-compat");
        let engine = Engine::new(fx.config.clone()).unwrap();
        let version: i64 = engine
            .store
            .db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 11, "SCHEMA_VERSION must remain 11 for safe rollback");
    }
    #[test]
    fn companion_cross_batch_and_reverse() {
        for split in [true, false] {
            let fx = TestFixture::new("companion");
            let a = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let b = fx.add_video("v2", "two.mp4", b"two", json!({"ready":true,"kind":"none"}));
            let cover = a.with_extension("jpg");
            let shared = a.parent().unwrap().join("photo.png");
            fs::write(&cover, b"cover").unwrap();
            fs::write(&shared, b"shared").unwrap();
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let mut ops = vec![];
            for (vid, path, name) in [
                ("v1", &a, "First"),
                ("v2", &b, if split { "Second" } else { "First" }),
            ] {
                let (session, tokens, group) = fx.review_scope(&mut e, &[vid]);
                let id = uuid::Uuid::new_v4().to_string();
                let result=archive_api::execute(&mut e,"review-confirm-archive",json!({"operation_id":id,"vids":[vid],"creator":name,"target_kind":"creator","source":"review","review_session":session,"review_tokens":tokens,"review_group":group,"fingerprints":{(vid):fx.fingerprint(path)}})).unwrap();
                assert_eq!(result["ok"], true);
                assert!(!cover.exists(), "{:?}", result["companions"]);
                assert_eq!(shared.exists(), vid == "v1" || split);
                ops.push((id, vid));
            }
            for (id, vid) in ops {
                archive_api::execute(
                    &mut e,
                    "archive-unarchive",
                    json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":vid,"op_id":id}),
                )
                .unwrap();
                assert!(cover.exists());
                assert_eq!(shared.exists(), split || vid == "v2");
            }
        }
    }
    #[test]
    fn companion_image_pack_ledger_and_collision() {
        for kind in ["creator", "peach", "stage"] {
            let fx = TestFixture::new("pack");
            let dir = fx.config.media.join("pikpak/My Telegram/sub");
            let src = dir.join("image.jpg");
            fs::write(&src, b"content").unwrap();
            fs::write(dir.join("note.txt"), b"aux").unwrap();
            let conn = Connection::open(&fx.config.ledger).unwrap();
            conn.execute(
                "INSERT INTO asset(id,path,medium,name) VALUES(1,?,'image','image.jpg')",
                [metadata::win(&fx.config, src.to_str().unwrap())],
            )
            .unwrap();
            let dst = fx.config.creators().join("Pack");
            fs::create_dir_all(&dst).unwrap();
            fs::write(dst.join("IMAGE.JPG"), b"old").unwrap();
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let listed = crate::companions::list(&fx.config, "sub", 0).unwrap();
            let item = &listed["items"][0];
            let req:crate::model::Request=serde_json::from_value(json!({"id":uuid::Uuid::new_v4().to_string(),"action":"image-pack","person":"Pack","payload":{"kind":kind,"dir":item["dir"],"version":item["version"]}})).unwrap();
            let plan = e.preview(req.clone()).unwrap();
            let parsed: crate::model::Plan = serde_json::from_value(plan.clone()).unwrap();
            let (_, paths, people) = crate::locks::entities_from_plan(&parsed);
            assert_eq!(paths.len(), 2);
            if kind == "creator" {
                assert_eq!(people, vec!["Pack"])
            }
            assert!(src.exists());
            let ver = plan["version"].as_str().unwrap().to_owned();
            let result = e.apply(req.clone(), ver.clone()).unwrap();
            assert_eq!(result["changed"], 2);
            assert_eq!(e.apply(req, ver).unwrap(), result);
            assert!(!dir.exists());
            assert_eq!(
                conn.query_row("SELECT count(*) FROM asset", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
            let target = PathBuf::from(plan["files"][0]["dst"].as_str().unwrap());
            assert_eq!(fs::read(&target).unwrap(), b"content");
            assert_eq!(
                conn.query_row("SELECT path FROM asset", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                metadata::win(&fx.config, target.to_str().unwrap())
            );
            if kind == "stage" {
                Connection::open(fx.config.base.join("faces.db"))
                    .unwrap()
                    .execute_batch("CREATE TABLE faces(vid TEXT,thumb TEXT)")
                    .unwrap();
                let files = crate::staging::list(&fx.config, 0, "").unwrap();
                let item = &files["rows"][0];
                let r:crate::model::Request=serde_json::from_value(json!({"id":uuid::Uuid::new_v4().to_string(),"action":"restore-files","person":"","files":[{"vid":item["vid"],"path":item["path"],"version":item["version"]}]})).unwrap();
                let preview = e.preview(r.clone()).unwrap();
                e.apply(r, preview["version"].as_str().unwrap().into())
                    .unwrap();
                assert_eq!(fs::read(&src).unwrap(), b"content");
            }
            if kind == "creator" {
                assert_eq!(target.file_name().unwrap(), "image (2).jpg");
                assert_eq!(
                    conn.query_row(
                        "SELECT count(*) FROM asset_entity WHERE role='creator'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                    1
                );
            }
        }
    }
    fn archive_single(fx: &TestFixture, e: &mut Engine, path: &std::path::Path) -> String {
        let (session, tokens, group) = fx.review_scope(e, &["v1"]);
        let id = uuid::Uuid::new_v4().to_string();
        let result=archive_api::execute(e,"review-confirm-archive",json!({
 "operation_id":id,"vids":["v1"],"creator":"First","target_kind":"creator","source":"review",
 "review_session":session,"review_tokens":tokens,"review_group":group,"fingerprints":{"v1":fx.fingerprint(path)}})).unwrap();
        assert_eq!(result["ok"], true);
        id
    }
    #[test]
    fn companion_alias_and_pre_tracking_history_hold_shared_files() {
        for source in ["legacy-history", "previous-schema", "legacy-handoff"] {
            let fx = TestFixture::new("alias");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let dir = video.parent().unwrap();
            let shared = dir.join("shared.png");
            fs::write(&shared, b"shared").unwrap();
            fs::write(video.with_extension("jpg"), b"dedicated").unwrap();
            let alias = dir.to_string_lossy().to_uppercase();
            let old = format!("{alias}/earlier.mp4");
            let e = Engine::new(fx.config.clone()).unwrap();
            match source {
                "legacy-history" => {
                    fs::write(fx.config.base.join("archive-history.json"),json!([{"vid":"earlier","original_path":old,"dst":"/other/earlier.mp4","creator":"Other","operation_id":"legacy"}]).to_string()).unwrap();
                }
                "previous-schema" => {
                    e.store
                        .db
                        .execute(
                            "INSERT INTO companion_videos VALUES(?,?,'/other/earlier.mp4')",
                            rusqlite::params![old, alias],
                        )
                        .unwrap();
                }
                _ => {
                    e.store.db.execute("INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES('legacy','hash',?,'complete','complete','{}')",[json!({"action":"review-peach-handoff","files":[{"src":old}]}).to_string()]).unwrap();
                }
            }
            e.store
                .db
                .execute("DELETE FROM companion_legacy", [])
                .unwrap();
            drop(e);
            let mut e = Engine::new(fx.config.clone()).unwrap();
            archive_single(&fx, &mut e, &video);
            assert!(shared.is_file(), "{source}");
            assert!(fx.config.creators().join("First/one.jpg").is_file());
        }
    }
    #[test]
    fn companion_keep_both_restores_exact_sidecar_and_only_its_creator_link() {
        let fx = TestFixture::new("sidecar-undo");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        let cover = video.with_extension("jpg");
        fs::write(&cover, b"cover").unwrap();
        let db = Connection::open(&fx.config.ledger).unwrap();
        let old = metadata::win(&fx.config, cover.to_str().unwrap()).to_uppercase();
        db.execute(
            "INSERT INTO asset(id,path,name,medium) VALUES(10,?,'ONE.JPG','image')",
            [old],
        )
        .unwrap();
        db.execute_batch("INSERT INTO entity(id,kind,canonical_name,normalized_name) VALUES(99,'creator','Existing','existing'); INSERT INTO asset_entity(asset_id,entity_id,role,source) VALUES(10,99,'creator','manual')").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        let links = || {
            db.query_row(
                "SELECT count(*) FROM asset_entity WHERE asset_id=10",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(links(), 2);
        assert!(!cover.exists());
        fs::create_dir_all(video.parent().unwrap()).unwrap();
        fs::write(&video, b"replacement").unwrap();
        archive_api::execute(
            &mut e,
            "archive-unarchive",
            json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
        )
        .unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"replacement");
        assert!(!cover.exists());
        let restored = fs::read_dir(video.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p != &video && p.extension().unwrap() == "mp4")
            .unwrap();
        assert_eq!(fs::read(restored.with_extension("jpg")).unwrap(), b"cover");
        assert_eq!(links(), 1);
        assert_eq!(
            db.query_row(
                "SELECT source FROM asset_entity WHERE asset_id=10",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "manual"
        );
        assert_eq!(
            db.query_row("SELECT path FROM asset WHERE id=10", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            metadata::win(&fx.config, restored.with_extension("jpg").to_str().unwrap())
        );
    }
    #[test]
    fn companion_folded_target_and_creator_rollback() {
        let fx = TestFixture::new("rollback");
        let dir = fx.config.media.join("pikpak/My Telegram/sub");
        let pic = dir.join("Café.jpg");
        fs::write(&pic, b"picture").unwrap();
        let conn = Connection::open(&fx.config.ledger).unwrap();
        let src = metadata::win(&fx.config, pic.to_str().unwrap())
            .to_uppercase()
            .replace("É", "E\u{301}");
        let dst = metadata::win(
            &fx.config,
            fx.config
                .creators()
                .join("First/Café.jpg")
                .to_str()
                .unwrap(),
        )
        .to_lowercase();
        conn.execute(
            "INSERT INTO asset(id,path,medium) VALUES(10,?,'image')",
            [&src],
        )
        .unwrap();
        let mut engine = Engine::new(fx.config.clone()).unwrap();
        let item = crate::companions::list(&fx.config, "sub", 0).unwrap()["items"][0].clone();
        let request = || {
            serde_json::from_value::<crate::model::Request>(json!({"id":uuid::Uuid::new_v4().to_string(),"action":"image-pack","person":"First","payload":{"kind":"creator","dir":item["dir"],"version":item["version"]}})).unwrap()
        };
        let req = request();
        let preview = engine.preview(req.clone()).unwrap();
        conn.execute(
            "INSERT INTO asset(id,path,medium) VALUES(11,?,'image')",
            [&dst],
        )
        .unwrap();
        assert!(
            engine
                .apply(req, preview["version"].as_str().unwrap().into())
                .is_err()
        );
        assert!(pic.is_file());
        conn.execute_batch("DELETE FROM asset WHERE id=11; CREATE TRIGGER fail_link AFTER INSERT ON asset_entity BEGIN SELECT RAISE(ABORT,'fixture link failure'); END;").unwrap();
        let req = request();
        let preview = engine.preview(req.clone()).unwrap();
        assert!(
            engine
                .apply(req, preview["version"].as_str().unwrap().into())
                .is_err()
        );
        assert_eq!(fs::read(&pic).unwrap(), b"picture");
        assert_eq!(
            conn.query_row("SELECT path FROM asset WHERE id=10", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            src
        );
        assert_eq!(
            conn.query_row(
                "SELECT (SELECT count(*) FROM asset_entity)+(SELECT count(*) FROM entity)",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    fn shared_pair(fx: &TestFixture) -> (Engine, PathBuf, PathBuf, String, String) {
        let a = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        let b = fx.add_video("v2", "two.mp4", b"two", json!({"ready":true,"kind":"none"}));
        let shared = a.parent().unwrap().join("shared.jpg");
        fs::write(&shared, b"shared").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let first = archive_single(fx, &mut e, &a);
        let (session, tokens, group) = fx.review_scope(&mut e, &["v2"]);
        let second = uuid::Uuid::new_v4().to_string();
        let result = archive_api::execute(
            &mut e,
            "review-confirm-archive",
            json!({
                "operation_id":second,"vids":["v2"],"creator":"First","target_kind":"creator",
                "source":"review","review_session":session,"review_tokens":tokens,
                "review_group":group,"fingerprints":{"v2":fx.fingerprint(&b)}
            }),
        )
        .unwrap();
        assert_eq!(result["companions"]["moved"], 1);
        assert!(!shared.exists());
        (e, a, shared, first, second)
    }
    fn undo_shared(e: &mut Engine, vid: &str, op: &str) -> Value {
        let result = archive_api::execute(
            e,
            "archive-unarchive",
            json!({
                "operation_id":uuid::Uuid::new_v4().to_string(),"vid":vid,"op_id":op
            }),
        )
        .unwrap();
        assert_eq!(result["ok"], true);
        result
    }
    #[test]
    fn shared_undo_preserves_rearchived_owner_until_latest_undo() {
        let fx = TestFixture::new("shared-rearchive");
        let (mut e, a, shared, first, second) = shared_pair(&fx);
        undo_shared(&mut e, "v1", &first);
        let latest = archive_single(&fx, &mut e, &a);
        assert_ne!(latest, first);
        undo_shared(&mut e, "v2", &second);
        assert!(!shared.exists());
        let archived = fx.config.creators().join("First/shared.jpg");
        assert_eq!(fs::read(&archived).unwrap(), b"shared");
        undo_shared(&mut e, "v1", &latest);
        assert_eq!(fs::read(shared).unwrap(), b"shared");
        assert!(!archived.exists());
    }
    #[test]
    fn shared_undo_remembers_earlier_keep_both_across_restart() {
        let fx = TestFixture::new("shared-replacement");
        let (mut e, a, shared, first, second) = shared_pair(&fx);
        fs::create_dir_all(a.parent().unwrap()).unwrap();
        fs::write(&a, b"unrelated").unwrap();
        assert_eq!(undo_shared(&mut e, "v1", &first)["renamed_keep_both"], true);
        drop(e);
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let result = undo_shared(&mut e, "v2", &second);
        assert_eq!(fs::read(a).unwrap(), b"unrelated");
        assert!(!shared.exists());
        assert_eq!(result["companions"]["held"], 1);
        assert_eq!(
            fs::read(fx.config.creators().join("First/shared.jpg")).unwrap(),
            b"shared"
        );
    }
    fn rejected_video_undo(e: &mut Engine, op: &str) {
        let error = archive_api::execute(e, "archive-unarchive", json!({
            "operation_id": uuid::Uuid::new_v4().to_string(), "vid": "v1", "op_id": op
        })).unwrap_err();
        assert_eq!(error.code, "recovery_required");
    }

    #[test]
    fn shared_undo_rejects_replacement_between_move_and_receipt() {
        for force_copy in [false, true] {
            let fx = TestFixture::new("shared-receipt-race");
            let (mut e, a, shared, first, _second) = shared_pair(&fx);
            replace_at_receipt(&fx, &a, false, force_copy, || {
                rejected_video_undo(&mut e, &first)
            });
            assert!(e.store.blocked().unwrap());
            assert_eq!(fs::read(&a).unwrap(), b"new");
            assert!(
                !shared.exists(),
                "replacement certified as owner, force_copy={force_copy}"
            );
            assert_eq!(
                fs::read(fx.config.creators().join("First/shared.jpg")).unwrap(),
                b"shared"
            );
        }
    }
    #[test]
    fn shared_undo_accepts_verified_copy_identity() {
        let fx = TestFixture::new("shared-copy");
        let (mut e, _, shared, first, second) = shared_pair(&fx);
        let fault = fx.root.join("rust-fault.json");
        fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
        undo_shared(&mut e, "v1", &first);
        fs::remove_file(fault).unwrap();
        undo_shared(&mut e, "v2", &second);
        assert_eq!(fs::read(shared).unwrap(), b"shared");
    }
    fn replace_at_receipt<T>(
        fx: &TestFixture,
        path: &std::path::Path,
        child: bool,
        force_copy: bool,
        operation: impl FnOnce() -> T,
    ) -> T {
        let fault = fx.root.join("rust-fault.json");
        let reached = fx.root.join("rust-fault-reached.json");
        let replacement = fx.root.join("replacement");
        fs::write(&replacement, b"new").unwrap();
        let pause = json!({
            "phase":"final_receipt_intent", "mode":"pause",
            "milliseconds":750, "force_copy":force_copy
        });
        fs::write(&fault, pause.to_string()).unwrap();
        let result = std::thread::scope(|scope| {
            let swap = scope.spawn(|| {
                let start = std::time::Instant::now();
                for _ in 0..=usize::from(child) {
                    while !reached.exists() {
                        assert!(start.elapsed() < std::time::Duration::from_secs(8));
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    fs::remove_file(&reached).unwrap();
                }
                assert_eq!(fs::read(path).unwrap(), b"one");
                fs::rename(&replacement, path).unwrap();
            });
            let result = operation();
            swap.join().unwrap();
            result
        });
        fs::remove_file(fault).unwrap();
        result
    }
    #[test]
    fn dedicated_undo_rejects_video_swapped_at_receipt() {
        for force_copy in [false, true] {
            let fx = TestFixture::new("dedicated-video-race");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let cover = video.with_extension("jpg");
            fs::write(&cover, b"cover").unwrap();
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let op = archive_single(&fx, &mut e, &video);
            replace_at_receipt(&fx, &video, false, force_copy, || {
                rejected_video_undo(&mut e, &op)
            });
            assert_eq!(fs::read(&video).unwrap(), b"new");
            assert!(!cover.exists());
            assert_eq!(
                fs::read(fx.config.creators().join("First/one.jpg")).unwrap(),
                b"cover"
            );
            assert!(e.store.blocked().unwrap());
        }
    }
    #[test]
    fn dedicated_undo_rejects_image_swapped_at_child_receipt() {
        for force_copy in [false, true] {
            let fx = TestFixture::new("dedicated-image-race");
            let video = fx.add_video("v1", "one.mp4", b"vid", json!({"ready":true,"kind":"none"}));
            let cover = video.with_extension("jpg");
            fs::write(&cover, b"one").unwrap();
            let archived = fx.config.creators().join("First/one.jpg");
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let op = replace_at_receipt(&fx, &archived, true, force_copy, || {
                archive_single(&fx, &mut e, &video)
            });
            let receipt = e.store.get(&op).unwrap().unwrap().result.unwrap();
            assert_eq!(receipt["companions"]["moved"], 0);
            assert_eq!(receipt["companions"]["held"], 1);
            assert_eq!(
                e.store.db.query_row("SELECT count(*) FROM companion_owned", [], |r| r.get::<_, i64>(0)).unwrap(),
                0
            );
            drop(e);
            let mut e = Engine::new(fx.config.clone()).unwrap();
            undo_shared(&mut e, "v1", &op);
            assert_eq!(fs::read(&video).unwrap(), b"vid");
            assert!(!cover.exists());
            assert_eq!(fs::read(archived).unwrap(), b"new");
        }
    }
    #[test]
    fn forward_parent_swap_holds_all_companions_and_rejects_undo() {
        for force_copy in [false, true] {
            let fx = TestFixture::new("forward-parent-swap");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let cover = video.with_extension("jpg");
            let shared = video.parent().unwrap().join("shared.png");
            fs::write(&cover, b"cover").unwrap();
            fs::write(&shared, b"shared").unwrap();
            let dest = fx.config.creators().join("First");
            let archived = dest.join("one.mp4");
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let op = replace_at_receipt(&fx, &archived, false, force_copy, || {
                archive_single(&fx, &mut e, &video)
            });
            let receipt = e.store.get(&op).unwrap().unwrap().result.unwrap();
            assert_eq!(receipt["companions"]["moved"], 0);
            assert_eq!(receipt["companions"]["held"], 2);
            assert_eq!(fs::read(&cover).unwrap(), b"cover");
            assert_eq!(fs::read(&shared).unwrap(), b"shared");
            assert!(!dest.join("one.jpg").exists() && !dest.join("shared.png").exists());
            drop(e);
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let undo = archive_api::execute(
                &mut e,
                "archive-unarchive",
                json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
            );
            assert_eq!(undo.unwrap_err().status, 409);
            assert_eq!(fs::read(archived).unwrap(), b"new");
            assert!(!video.exists());
        }
    }
    #[test]
    fn forward_verified_video_replaced_after_commit_blocks_undo() {
        let fx = TestFixture::new("forward-late-swap");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        let archived = fx.config.creators().join("First/one.mp4");
        let other = fx.root.join("replacement");
        fs::write(&other, b"new").unwrap();
        fs::rename(other, &archived).unwrap();
        let undo = archive_api::execute(
            &mut e,
            "archive-unarchive",
            json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
        );
        assert_eq!(undo.unwrap_err().status, 409);
        assert_eq!(fs::read(archived).unwrap(), b"new");
        assert!(!video.exists());
    }
    #[test]
    fn forward_verified_copy_follows_and_restores_both_companions() {
        let fx = TestFixture::new("forward-copy");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        let cover = video.with_extension("jpg");
        let shared = video.parent().unwrap().join("shared.png");
        fs::write(&cover, b"cover").unwrap();
        fs::write(&shared, b"shared").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let fault = fx.root.join("rust-fault.json");
        fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        fs::remove_file(fault).unwrap();
        assert_eq!(
            e.store.get(&op).unwrap().unwrap().result.unwrap()["companions"]["moved"],
            2
        );
        let result = undo_shared(&mut e, "v1", &op);
        assert_eq!(result["companions"]["moved"], 2);
        assert_eq!(fs::read(&cover).unwrap(), b"cover");
        assert_eq!(fs::read(&shared).unwrap(), b"shared");
    }
    #[test]
    fn legacy_three_column_proof_undo_checks_original_move_evidence() {
        for force_copy in [false, true] {
            for replace in [false, true] {
                let fx = TestFixture::new("legacy-proof");
                let video =
                    fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
                let cover = video.with_extension("jpg");
                fs::write(&cover, b"cover").unwrap();
                let mut e = Engine::new(fx.config.clone()).unwrap();
                let fault = fx.root.join("rust-fault.json");
                fs::write(&fault, json!({"force_copy":force_copy}).to_string()).unwrap();
                let op = archive_single(&fx, &mut e, &video);
                fs::remove_file(fault).unwrap();
                drop(e);
                {
                    let db = Connection::open(fx.config.state_db()).unwrap();
                    db.execute_batch("ALTER TABLE companion_proofs RENAME TO current_proofs;
                        CREATE TABLE companion_proofs(dst TEXT PRIMARY KEY,src TEXT NOT NULL,op TEXT NOT NULL);
                        INSERT INTO companion_proofs SELECT dst,src,op FROM current_proofs;
                        DROP TABLE current_proofs;").unwrap();
                    assert_eq!(
                        db.query_row("SELECT count(*) FROM companion_proofs", [], |r| r
                            .get::<_, i64>(0))
                            .unwrap(),
                        1
                    );
                }
                let archived = fx.config.creators().join("First/one.mp4");
                if replace {
                    let other = fx.root.join("replacement");
                    fs::write(&other, b"new").unwrap();
                    fs::rename(other, &archived).unwrap();
                }
                let mut e = Engine::new(fx.config.clone()).unwrap();
                let result = archive_api::execute(
                    &mut e,
                    "archive-unarchive",
                    json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
                );
                if replace {
                    assert_eq!(result.unwrap_err().status, 409);
                    assert_eq!(fs::read(archived).unwrap(), b"new");
                    assert!(!video.exists() && !cover.exists());
                } else {
                    assert_eq!(result.unwrap()["ok"], true);
                    assert_eq!(fs::read(video).unwrap(), b"one");
                    assert_eq!(fs::read(cover).unwrap(), b"cover");
                    assert!(!archived.exists());
                }
            }
        }
    }
    #[test]
    fn companion_reverse_child_swap_keeps_ownership_and_peach_before_image() {
        let fx = TestFixture::new("reverse-swap");
        let video = fx.add_video("v1", "one.mp4", b"vid", json!({"ready":true,"kind":"none"}));
        let cover = video.with_extension("jpg");
        fs::write(&cover, b"one").unwrap();
        let db = Connection::open(&fx.config.ledger).unwrap();
        db.execute(
            "INSERT INTO asset(id,path,medium,name) VALUES(10,?,'image','one.jpg')",
            [metadata::win(&fx.config, cover.to_str().unwrap())],
        )
        .unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        let old = db
            .query_row("SELECT path FROM asset WHERE id=10", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap();
        let result =
            replace_at_receipt(&fx, &cover, true, false, || undo_shared(&mut e, "v1", &op));
        assert_eq!(fs::read(&cover).unwrap(), b"new");
        assert_eq!(result["companions"]["moved"], 0);
        assert_eq!(result["companions"]["held"], 1);
        assert_eq!(
            e.store
                .db
                .query_row("SELECT count(*) FROM companion_owned", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT path FROM asset WHERE id=10", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            old
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM asset_entity WHERE asset_id=10",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
    #[test]
    fn companion_copy_rejects_same_metadata_rewrite_and_parent_swap() {
        for tamper in ["bytes", "legacy", "parent"] {
            let fx = TestFixture::new("copy-rewrite");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let fault = fx.root.join("rust-fault.json");
            fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
            let op = archive_single(&fx, &mut e, &video);
            fs::remove_file(fault).unwrap();
            let dir = fx.config.creators().join("First");
            let archived = dir.join("one.mp4");
            let before = fx.fingerprint(&archived);
            if tamper == "parent" {
                let old = dir.with_file_name("old");
                fs::rename(&dir, &old).unwrap();
                fs::create_dir(&dir).unwrap();
                fs::rename(old.join("one.mp4"), &archived).unwrap();
            } else {
                let time = fs::metadata(&archived).unwrap().modified().unwrap();
                fs::write(&archived, b"new").unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&archived)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
            }
            assert_eq!(fx.fingerprint(&archived), before);
            if tamper != "bytes" {
                e.store
                    .db
                    .execute("UPDATE companion_proofs SET version=NULL", [])
                    .unwrap();
            }
            let undo = archive_api::execute(
                &mut e,
                "archive-unarchive",
                json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
            );
            assert_eq!(undo.unwrap_err().status, 409);
            assert!(archived.exists() && !video.exists());
        }
    }
    #[test]
    fn companion_replay_preserves_child_counts() {
        let fx = TestFixture::new("replay");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        fs::write(video.with_extension("jpg"), b"cover").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        for reverse in [false, true] {
            let id = if reverse {
                undo_shared(&mut e, "v1", &op)["id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            } else {
                op.clone()
            };
            let result = e.store.get(&id).unwrap().unwrap().result.unwrap();
            assert_eq!(result["companions"]["moved"], 1);
            e.store
                .db
                .execute(
                    "UPDATE operations SET result=json_remove(result,'$.companions') WHERE id=?",
                    [&id],
                )
                .unwrap();
            e.store
                .db
                .execute("INSERT INTO companion_pending VALUES(?)", [&id])
                .unwrap();
            drop(e);
            e = Engine::new(fx.config.clone()).unwrap();
            assert_eq!(
                e.store.get(&id).unwrap().unwrap().result.unwrap()["companions"],
                result["companions"]
            );
        }
    }
    #[test]
    fn companion_tracked_rename_can_undo_but_replacement_cannot() {
        for replace in [false, true] {
            let fx = TestFixture::new("tracked-rename");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            fs::write(video.with_extension("jpg"), b"cover").unwrap();
            Connection::open(fx.config.base.join("faces.db"))
                .unwrap()
                .execute_batch("CREATE TABLE faces(vid TEXT,thumb TEXT)")
                .unwrap();
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let op = archive_single(&fx, &mut e, &video);
            let src = fx.config.creators().join("First/one.mp4");
            let dst = src.with_file_name("renamed.mp4");
            let req:crate::model::Request=serde_json::from_value(json!({"id":uuid::Uuid::new_v4().to_string(),"action":"rename-file","person":"First","filename":"renamed.mp4","files":[{"vid":"v1","path":src,"version":files::fingerprint(src.to_str().unwrap(),&fs::metadata(&src).unwrap())}]})).unwrap();
            let preview = e.preview(req.clone()).unwrap();
            e.apply(req, preview["version"].as_str().unwrap().to_string())
                .unwrap();
            if replace {
                let other = fx.root.join("other");
                fs::write(&other, b"new").unwrap();
                fs::rename(other, &dst).unwrap();
            }
            let res = archive_api::execute(
                &mut e,
                "archive-unarchive",
                json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
            );
            if replace {
                assert_eq!(res.unwrap_err().status, 409);
                assert_eq!(fs::read(dst).unwrap(), b"new");
            } else {
                assert_eq!(res.unwrap()["ok"], true);
                assert_eq!(fs::read(video.with_extension("jpg")).unwrap(), b"cover");
            }
        }
    }
    #[test]
    fn copied_companion_rewrite_preserving_metadata_blocks_restore() {
        let fx = TestFixture::new("copy-sidecar");
        let video = fx.add_video("v1", "one.mp4", b"vid", json!({"ready":true,"kind":"none"}));
        let cover = video.with_extension("jpg");
        fs::write(&cover, b"one").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let fault = fx.root.join("rust-fault.json");
        fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        fs::remove_file(fault).unwrap();
        let archived = fx.config.creators().join("First/one.jpg");
        let time = fs::metadata(&archived).unwrap().modified().unwrap();
        fs::write(&archived, b"new").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&archived)
            .unwrap()
            .set_modified(time)
            .unwrap();
        let result = undo_shared(&mut e, "v1", &op);
        assert_eq!(result["companions"]["held"], 1);
        assert!(!cover.exists());
        assert_eq!(fs::read(archived).unwrap(), b"new");
    }
    #[test]
    fn companion_restore_keeps_ledger_refusal_if_original_reappears() {
        let fx = TestFixture::new("return-after-refusal");
        let video = fx.add_video("v1", "one.mp4", b"vid", json!({"ready":true,"kind":"none"}));
        let cover = video.with_extension("jpg");
        fs::write(&cover, b"one").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        let fault = fx.root.join("rust-fault.json");
        let marker = fx.root.join("rust-fault-reached.json");
        let saved = fx.root.join("saved");
        let pause = |phase: &str| {
            fs::write(
                &fault,
                json!({"phase":phase,"mode":"pause","milliseconds":750}).to_string(),
            )
            .unwrap()
        };
        pause("ledger_commit_intent");
        let result = std::thread::scope(|scope| {
            let swap = scope.spawn(|| {
                let start = std::time::Instant::now();
                let wait = || {
                    while !marker.exists() {
                        assert!(start.elapsed() < std::time::Duration::from_secs(10));
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    fs::remove_file(&marker).unwrap();
                };
                wait(); // parent
                wait(); // child, before Peach commit
                fs::rename(&cover, &saved).unwrap();
                fs::write(&cover, b"new").unwrap();
                pause("final_receipt_intent");
                wait();
                fs::rename(&saved, &cover).unwrap();
            });
            let result = undo_shared(&mut e, "v1", &op);
            swap.join().unwrap();
            result
        });
        assert_eq!(result["companions"]["held"], 1);
        assert_eq!(result["companions"]["moved"], 0);
        assert_eq!(
            e.store
                .db
                .query_row("SELECT count(*) FROM companion_owned", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    fn rewrite_at_return(
        fx: &TestFixture,
        path: &std::path::Path,
        child: bool,
        phase: &str,
        operation: impl FnOnce() -> Value,
    ) -> Value {
        let fault = fx.root.join("rust-fault.json");
        let marker = fx.root.join("rust-fault-reached.json");
        fs::write(
            &fault,
            json!({"phase":phase,"mode":"pause","milliseconds":750}).to_string(),
        )
        .unwrap();
        let res = std::thread::scope(|scope| {
            let edit = scope.spawn(|| {
                let start = std::time::Instant::now();
                for _ in 0..=usize::from(child) {
                    while !marker.exists() {
                        assert!(start.elapsed() < std::time::Duration::from_secs(10));
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    fs::remove_file(&marker).unwrap();
                }
                let stat = fs::metadata(path).unwrap();
                assert_eq!(fs::read(path).unwrap(), b"one");
                fs::write(path, b"new").unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(stat.modified().unwrap())
                    .unwrap();
                assert_eq!(
                    files::identity(&stat),
                    files::identity(&fs::metadata(path).unwrap())
                );
            });
            let result = operation();
            edit.join().unwrap();
            result
        });
        fs::remove_file(fault).unwrap();
        res
    }
    #[test]
    fn mixed_copy_rename_preserves_peach_and_holds_only_rewritten_sidecar() {
        for phase in ["final_receipt_intent", "ledger_commit_intent"] {
            let fx = TestFixture::new("mixed-child");
            let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
            let cover = video.with_file_name("a.jpg");
            for name in ["a.jpg", "b.jpg", "c.png", "one.srt"] {
                fs::write(video.with_file_name(name), b"one").unwrap()
            }
            let db = Connection::open(&fx.config.ledger).unwrap();
            db.execute(
                "INSERT INTO asset(id,path,medium,name) VALUES(10,?,'image','a.jpg')",
                [metadata::win(&fx.config, cover.to_str().unwrap())],
            )
            .unwrap();
            let mut e = Engine::new(fx.config.clone()).unwrap();
            let fault = fx.root.join("rust-fault.json");
            fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
            let op = archive_single(&fx, &mut e, &video);
            fs::remove_file(fault).unwrap();
            let old = db
                .query_row("SELECT path FROM asset WHERE id=10", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap();
            let creator_link = || db.query_row(
                "SELECT entity_id,source FROM asset_entity WHERE asset_id=10 AND role='creator'",
                [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            ).unwrap();
            let link = creator_link();
            let result =
                rewrite_at_return(&fx, &cover, true, phase, || undo_shared(&mut e, "v1", &op));
            assert_eq!(result["companions"]["moved"], 3);
            assert_eq!(result["companions"]["held"], 1);
            assert_eq!(fs::read(&cover).unwrap(), b"new");
            assert_eq!(
                e.store
                    .db
                    .query_row("SELECT count(*) FROM companion_owned", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(
                db.query_row("SELECT path FROM asset WHERE id=10", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                old
            );
            assert_eq!(creator_link(), link);
        }
    }
    #[test]
    fn mixed_copy_rename_never_certifies_rewritten_video() {
        let fx = TestFixture::new("mixed-video");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        fs::write(video.with_extension("jpg"), b"cover").unwrap();
        fs::write(video.with_file_name("shared.png"), b"shared").unwrap();
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let fault = fx.root.join("rust-fault.json");
        fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        fs::remove_file(fault).unwrap();
        let db = Connection::open(&fx.config.ledger).unwrap();
        let archived = fx.config.creators().join("First/one.mp4");
        let before_time = fs::metadata(&archived).unwrap().modified().unwrap();
        let ledger_state = || {
            let mut stmt = db.prepare(
                "SELECT a.path,l.entity_id,l.source FROM asset a JOIN asset_entity l ON a.id=l.asset_id
                 WHERE a.medium='video' AND l.role='creator'",
            ).unwrap();
            stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
            }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        let expected = ledger_state();
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].0, metadata::win(&fx.config, archived.to_str().unwrap()));
        let undo_id = uuid::Uuid::new_v4().to_string();
        let result = rewrite_at_return(&fx, &video, false, "final_receipt_intent", || {
            archive_api::execute(
                &mut e,
                "archive-unarchive",
                json!({"operation_id":undo_id,"vid":"v1","op_id":op}),
            )
            .unwrap_or_else(|err| json!({"ok":false,"code":err.code}))
        });
        assert_ne!(result["ok"], true);
        assert_eq!(result["code"], "recovery_required");
        let assert_retained = |engine: &Engine| {
            assert_eq!(ledger_state(), expected);
            let record = engine.store.get(&undo_id).unwrap().unwrap();
            assert_eq!(record.status, "recovery_needed");
            assert!(record.result.is_none());
            assert!(engine.store.evidence(&undo_id).unwrap().unwrap()["domain"].is_object());
            let tracked: i64 = engine.store.db.query_row(
                "SELECT COUNT(*) FROM companion_proofs p
                 JOIN companion_videos v ON v.src=p.src AND v.dst=p.dst
                 WHERE p.op=? AND p.version IS NOT NULL",
                [&op], |r| r.get(0),
            ).unwrap();
            assert_eq!(tracked, 1);
            let state: String = db.query_row(
                "SELECT state FROM _face_admin_person_ops WHERE id=?",
                [&undo_id], |r| r.get(0),
            ).unwrap();
            assert_eq!(state, "cancelled");
            assert_eq!(
                engine
                    .store
                    .db
                    .query_row("SELECT count(*) FROM companion_owned", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert_eq!(fs::read(&video).unwrap(), b"new");
            assert!(!archived.exists());
            assert!(!video.with_extension("jpg").exists());
            assert!(!video.with_file_name("shared.png").exists());
        };
        assert_retained(&e);
        drop(e);
        let e = Engine::new(fx.config.clone()).unwrap();
        assert_retained(&e);
        drop(e);
        // A verified repair lets normal recovery restore the archive without adopting the rewrite.
        fs::write(&video, b"one").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap()
            .set_modified(before_time)
            .unwrap();
        let e = Engine::new(fx.config.clone()).unwrap();
        assert_eq!(
            e.store.get(&undo_id).unwrap().unwrap().status,
            "rolled_back"
        );
        assert_eq!(fs::read(archived).unwrap(), b"one");
        assert_eq!(ledger_state(), expected);
    }
    #[test]
    fn mixed_copy_rename_rejects_video_rewrite_before_peach_commit() {
        let fx = TestFixture::new("mixed-video-preledger");
        let video = fx.add_video("v1", "one.mp4", b"one", json!({"ready":true,"kind":"none"}));
        let mut e = Engine::new(fx.config.clone()).unwrap();
        let fault = fx.root.join("rust-fault.json");
        fs::write(&fault, json!({"force_copy":true}).to_string()).unwrap();
        let op = archive_single(&fx, &mut e, &video);
        fs::remove_file(fault).unwrap();
        let db = Connection::open(&fx.config.ledger).unwrap();
        let path = || {
            db.query_row("SELECT path FROM asset WHERE medium='video'", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let before = path();
        rewrite_at_return(&fx, &video, false, "ledger_commit_intent", || {
            let result = archive_api::execute(
                &mut e,
                "archive-unarchive",
                json!({"operation_id":uuid::Uuid::new_v4().to_string(),"vid":"v1","op_id":op}),
            );
            assert!(result.is_err());
            Value::Null
        });
        assert_eq!(path(), before);
        assert_eq!(fs::read(&video).unwrap(), b"new");
        assert!(!fx.config.creators().join("First/one.mp4").exists());
    }
}
