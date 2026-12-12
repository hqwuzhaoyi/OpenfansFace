//! Native `review-peach-handoff`: move unorganized JAV videos from `/review` to `/media/jav/<folder>`
//! under the shared executor, write lock, fingerprint validation, keep-both collision safety, and Peach ledger sync.
use crate::{
    config::Config,
    db, engine, files, jav, metadata,
    model::{
        AffectedStores, Error, ExecutionIntent, FailurePolicy, FileMove, MoveScope, Plan, Request,
        Result, ScopeRoot,
    },
    native::DomainSnapshot,
    person_registration as registration, review,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path},
};

fn payload(request: &Request) -> Result<&Value> {
    request
        .payload
        .as_ref()
        .filter(|v| v.is_object())
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少移交 Peach 参数"))
}

fn parse_target_folder(raw: Option<&str>) -> Result<String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok("Telegram-未整理".to_owned());
    }
    if trimmed.starts_with('/') || trimmed.ends_with('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(Error::new(400, "invalid_request", "目标目录路径无效"));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.is_empty() || parts.len() > 4 {
        return Err(Error::new(400, "invalid_request", "目标目录层级过多或为空"));
    }
    for part in &parts {
        files::validate_name(part)?;
    }
    Ok(parts.join("/"))
}

fn parse_suffix(raw: Option<&str>) -> Result<&'static str> {
    match raw.unwrap_or("").trim() {
        "" => Ok(""),
        "-C" | "-c" => Ok("-C"),
        "-U" | "-u" => Ok("-U"),
        "-UC" | "-uc" | "-Uc" | "-uC" => Ok("-UC"),
        _ => Err(Error::new(400, "invalid_request", "版本后缀仅支持空、-C、-U 或 -UC")),
    }
}

pub fn validate(request: &Request) -> Result<()> {
    crate::model::validate_id(&request.id)?;
    if request.action != "review-peach-handoff"
        || !request.person.is_empty()
        || !request.filename.is_empty()
        || !request.files.is_empty()
        || request.target_person.is_some()
        || request.target_folder.is_some()
    {
        return Err(Error::new(
            400,
            "invalid_request",
            "移交 Peach 不接受人物或顶部目标参数",
        ));
    }
    let body = payload(request)?;
    let ids = review::vids(&body["vids"])?;
    if ids.len() > 500 {
        return Err(Error::new(
            400,
            "invalid_request",
            "一次最多移交 500 个视频",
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
    parse_target_folder(body.get("target_folder").and_then(Value::as_str))?;
    if let Some(items) = body.get("items") {
        let obj = items
            .as_object()
            .ok_or_else(|| Error::new(400, "invalid_request", "items 参数必须是对象"))?;
        for (vid, entry) in obj {
            if !ids.iter().any(|id| id == vid) {
                continue;
            }
            if let Some(code_raw) = entry.get("code").and_then(Value::as_str) {
                jav::canonicalize_code(code_raw)?;
            }
            parse_suffix(entry.get("suffix").and_then(Value::as_str))?;
        }
    }
    Ok(())
}

fn ensure_safe_jav_ancestors(config: &Config, target_dir: &Path) -> Result<()> {
    let jav_root = config.jav();
    for ancestor in [jav_root.as_path(), target_dir] {
        let mut cur = Some(ancestor);
        while let Some(p) = cur {
            if p == config.media {
                break;
            }
            match fs::symlink_metadata(p) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::conflict("目标目录包含符号链接或非目录组件")
                            .at(p.display().to_string()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::from(e).at(p.display().to_string())),
            }
            cur = p.parent();
        }
    }
    Ok(())
}

fn existing_lower_names(dir: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str() {
                    names.insert(name.to_lowercase());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::from(e).at(dir.display().to_string())),
    }
    Ok(names)
}

fn active_ledger_paths_lower(config: &Config) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    if !config.ledger.exists() {
        return Ok(paths);
    }
    let conn = db::open_readonly(&config.ledger)?;
    let mut stmt = conn.prepare("SELECT path FROM asset WHERE path IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(p) = row.get::<_, Option<String>>(0)? {
            paths.insert(p.to_lowercase());
        }
    }
    Ok(paths)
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
        let stat = review::safe_source(config, &path)?;
        if review::health_hidden(config, vid, &path, &stat)? {
            return Err(Error::conflict("视频体检连续确认异常，请到回收站查看记录"));
        }
        if !selected_paths.insert(path.clone()) {
            return Err(Error::conflict("同一个源文件已在本次选择中"));
        }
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
        for expected in expected_list {
            if expected["path"] != path
                || review::number(&expected["size"]) != Some(stat.len() as i64)
                || expected["mtime_ns"].as_str() != Some(files::mtime_ns(&stat).as_str())
            {
                return Err(Error::conflict("视频文件已变化，请刷新后重新核对"));
            }
        }
        verified.push((vid.clone(), path, stat));
    }

    let target_folder = parse_target_folder(body.get("target_folder").and_then(Value::as_str))?;
    let target_dir = config.jav().join(&target_folder);
    ensure_safe_jav_ancestors(config, &target_dir)?;

    let existing_names = existing_lower_names(&target_dir)?;
    let ledger_paths = active_ledger_paths_lower(config)?;
    let mut planned_names = BTreeSet::new();

    let all_paths: Vec<String> = verified.iter().map(|(_, p, _)| p.clone()).collect();
    let source_index = registration::SourceIndex::load(config, &all_paths)?;

    let mut moves = Vec::with_capacity(verified.len());
    let mut scopes = Vec::with_capacity(verified.len());
    let mut directories = BTreeSet::new();
    let mut codes_by_src: BTreeMap<String, String> = BTreeMap::new();
    let mut lookup_codes = Vec::new();
    let mut total = 0u64;

    for (vid, path, stat) in verified {
        let src_path = Path::new(&path);
        if src_path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
        {
            return Err(Error::conflict("源路径包含非法组件").at(&path));
        }
        if !src_path.starts_with(config.media.join("pikpak")) {
            return Err(Error::conflict("视频不在未整理目录中").at(&path));
        }

        let item_cfg = body.get("items").and_then(|m| m.get(&vid));
        let raw_code = item_cfg
            .and_then(|v| v.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let code = jav::canonicalize_code(raw_code)?;
        let suffix = parse_suffix(item_cfg.and_then(|v| v.get("suffix")).and_then(Value::as_str))?;

        let orig_name = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::conflict("源文件名无效"))?;
        let (base_stem, ext) = if !code.is_empty() {
            let ext = src_path
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            (format!("{code}{suffix}"), ext)
        } else {
            let stem = src_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(orig_name);
            let ext = src_path
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            (stem.to_owned(), ext)
        };

        let mut attempt = 1usize;
        let dst = loop {
            let candidate_name = if attempt == 1 {
                format!("{base_stem}{ext}")
            } else {
                format!("{base_stem} ({attempt}){ext}")
            };
            let cand_lower = candidate_name.to_lowercase();
            let cand_path = target_dir.join(&candidate_name);
            let cand_win_lower = metadata::win(config, &cand_path.to_string_lossy()).to_lowercase();
            if !planned_names.contains(&cand_lower)
                && !existing_names.contains(&cand_lower)
                && !ledger_paths.contains(&cand_win_lower)
                && fs::symlink_metadata(&cand_path).is_err()
            {
                planned_names.insert(cand_lower);
                break cand_path;
            }
            attempt += 1;
            if attempt > 999 {
                return Err(Error::conflict("目标目录同名文件过多"));
            }
        };

        if !code.is_empty() {
            codes_by_src.insert(path.clone(), code.clone());
            lookup_codes.push(code);
        }

        let mut file_vids = source_index.ids_for_path(&path);
        if !file_vids.iter().any(|existing| existing == &vid) {
            file_vids.push(vid);
        }
        file_vids.sort();
        file_vids.dedup();

        let scope = MoveScope {
            source: ScopeRoot::Unorganized,
            destination: ScopeRoot::Jav,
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

    let peach_matches = jav::lookup_peach(config, &lookup_codes)
        .map(|v| v["codes"].clone())
        .unwrap_or_else(|_| json!({}));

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
            "target_folder": target_folder,
            "target_directory": target_dir.to_string_lossy(),
            "codes": codes_by_src,
            "peach_matches": peach_matches,
        }),
        result: json!({
            "ok": true,
            "id": request.id,
            "person": "",
            "staged": false,
            "handoff": "peach",
            "target_folder": target_folder,
            "vids": ids,
        }),
    };
    let mut plan = Plan {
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
    engine::seal_plan(config, &mut plan)?;
    Ok(plan)
}

pub fn revalidate(config: &Config, plan: &Plan) -> Result<()> {
    let fresh = self::plan(config, plan.request.clone())?;
    let exec_fresh = fresh.execution.as_ref().unwrap();
    let exec_old = plan.execution.as_ref().unwrap();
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
        || exec_fresh.data["affected_thumbs"] != exec_old.data["affected_thumbs"]
        || exec_fresh.data["codes"] != exec_old.data["codes"]
    {
        return Err(Error::conflict("文件或核对状态已变化，请重新预览"));
    }
    Ok(())
}

fn selected(plan: &Plan, row: &Value) -> bool {
    row["vid"]
        .as_str()
        .is_some_and(|id| plan.files.iter().any(|f| f.vids.iter().any(|v| v == id)))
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

pub fn snapshot(config: &Config, plan: &Plan, successful: &[usize]) -> Result<DomainSnapshot> {
    if successful.iter().copied().ne(0..plan.files.len()) {
        return Err(Error::conflict("移交 Peach 必须提交完整范围"));
    }
    let mut metadata = crate::person_metadata::snapshot(config, plan)?;
    let thumbs = plan
        .execution
        .as_ref()
        .and_then(|e| e.data["affected_thumbs"].as_array())
        .cloned()
        .unwrap_or_default();

    for doc in &mut metadata.documents {
        let Some(raw) = &doc.after else {
            continue;
        };
        let mut value: Value = serde_json::from_str(raw)?;
        let previous = value.clone();
        match doc.name.as_str() {
            "integration-queue.json" | "claims-detail.json" => {
                value.as_array_mut().unwrap().retain(|r| !selected(plan, r))
            }
            "clusters.json" => {
                for row in value.as_array_mut().unwrap() {
                    if let Some(vids) = row["vids"].as_array_mut() {
                        vids.retain(|r| !selected(plan, r));
                    }
                }
            }
            "report.json" => {
                if let Some(people) = value["identities"].as_array_mut() {
                    for person in people {
                        let thumb = person["rep_thumb"].as_str().unwrap_or("");
                        let invalid_thumb = thumbs.iter().any(|row| {
                            row.as_str().is_some_and(|raw| {
                                thumb == raw || thumb == format!("/thumb?p={}", encode_query(raw))
                            })
                        });
                        if let Some(vids) = person["vids"].as_array_mut() {
                            let old = vids.len();
                            vids.retain(|r| !selected(plan, r));
                            if (vids.is_empty() && old > 0) || invalid_thumb {
                                person["rep_thumb"] = Value::Null;
                                person["tpl_faces"] = json!(0);
                            }
                        }
                    }
                }
            }
            _ => (),
        }
        if value != previous {
            doc.after = Some(serde_json::to_string_pretty(&value)?);
        }
    }

    Ok(DomainSnapshot {
        metadata,
        ledger: crate::person_ledger::snapshot(config, plan).ok(),
    })
}
