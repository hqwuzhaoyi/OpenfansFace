//! Public compatibility presentation; all writes run on the existing Engine worker.
use crate::{
    archive,
    config::Config,
    db,
    engine::Engine,
    model::{self, Error, Request, Result},
    store,
};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

pub fn command_to_action(command: &str) -> Option<&'static str> {
    match command {
        "review-confirm-archive" => Some("review-confirm-archive"),
        "archive-apply" => Some("archive"),
        "auto-watermark-apply" => Some("auto-archive"),
        "archive-unarchive" => Some("archive-unarchive"),
        "archive-resolve" => Some("archive-resolve"),
        "queue-confirm" => Some("queue-confirm"),
        "review-note" => Some("review-note"),
        "review-defer" => Some("review-defer"),
        "review-restore" => Some("review-restore"),
        "queue-undo" => Some("queue-undo"),
        "claim-decide" => Some("claim-decide"),
        _ => None,
    }
}

pub fn normalize_body(action: &str, body: &Value) -> Result<Value> {
    if !body.is_object() {
        return Err(Error::new(400, "invalid_request", "操作请求格式无效"));
    }
    let mut normalized = body.clone();
    let obj = normalized.as_object_mut().unwrap();
    obj.remove("operation_id");
    obj.remove("id");
    obj.remove("at");
    if matches!(action, "auto-archive" | "review-confirm-archive") {
        obj.remove("async");
    }
    if let Some(ids) = normalized.get_mut("vids") {
        if action == "auto-archive" {
            if let Some(arr) = ids.as_array() {
                let mut values: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                values.sort();
                values.dedup();
                *ids = json!(values);
            }
        } else {
            let mut values = crate::review::vids(ids)?;
            if matches!(action, "archive" | "review-confirm-archive") {
                values.sort();
            }
            *ids = json!(values);
        }
    }
    Ok(normalized)
}

pub(crate) fn request(id: String, action: &str, payload: Value) -> Request {
    Request {
        id,
        action: action.into(),
        person: String::new(),
        files: vec![],
        filename: String::new(),
        target_person: None,
        target_folder: None,
        payload: Some(payload),
    }
}
pub fn execute(engine: &mut Engine, command: &str, mut body: Value) -> Result<Value> {
    if !body.is_object() {
        return Err(Error::new(400, "invalid_request", "操作请求格式无效"));
    }
    if ["review-page", "review-status"].contains(&command) {
        return crate::review_sessions::execute(engine, command, body);
    }
    if command == "archive-preview" {
        return archive::preview(&engine.config);
    }
    if command == "archive-records" {
        return records(&engine.config);
    }
    if command == "archive-retry" {
        return retry_failed_archive(engine, &body);
    }
    if command == "archive-cancel" {
        let id = body["id"]
            .as_str()
            .or_else(|| body["operation_id"].as_str())
            .ok_or_else(|| Error::new(400, "invalid_request", "缺少操作编号"))?;
        let res = store::cancel_queued_archive(&engine.config.state_db(), id)?;
        if res["cancelled"] == true
            && let Ok(Some(record)) = engine.store.get(id)
        {
            let (_, vids, people) = crate::locks::entities_from_plan(&record.plan);
            engine.locks.settle(id, "cancelled", vids, people);
        }
        return Ok(res);
    }
    if command == "auto-watermark-preview" {
        return crate::auto_watermark::preview_auto_watermark_matches(&engine.config);
    }
    if command == "archive-reconcile" {
        let id = body["id"]
            .as_str()
            .ok_or_else(|| Error::new(400, "invalid_request", "缺少操作编号"))?
            .to_owned();
        model::validate_id(&id)?;
        let (request, version, action_name) = match engine.store.get(&id)? {
            Some(record) => {
                if !matches!(
                    record.plan.action.as_str(),
                    "review-confirm-archive" | "archive" | "auto-archive" | "archive-unarchive"
                ) {
                    return Err(Error::conflict("编号属于其他操作"));
                }
                let action_name = record.plan.action.clone();
                (record.plan.request, Some(record.plan.version), action_name)
            }
            None => (
                request(id.clone(), "archive", json!({})),
                None,
                "archive".to_owned(),
            ),
        };
        engine.reconcile_request(request, version)?;
        if action_name == "archive-unarchive" {
            return store::status(&engine.config.state_db(), &id);
        }
        return progress(&engine.config, Some(&id));
    }
    let action = command_to_action(command)
        .ok_or_else(|| Error::new(400, "invalid_request", "未知人工确认操作"))?;
    let id = match body.get("operation_id").or(body.get("id")) {
        Some(value) => value
            .as_str()
            .ok_or_else(|| Error::new(400, "invalid_request", "操作编号无效"))?
            .to_owned(),
        None => uuid::Uuid::new_v4().to_string(),
    };
    model::validate_id(&id)?;
    body = normalize_body(action, &body)?;
    let plan = if let Some(record) = engine.store.get(&id)? {
        let mut previous = record.plan.request.payload.clone().unwrap_or(Value::Null);
        if let Some(obj) = previous.as_object_mut() {
            obj.remove("operation_id");
            obj.remove("id");
            obj.remove("at");
            if action == "auto-archive" {
                obj.remove("async");
            }
        }
        if record.plan.action != action || previous != body {
            return Err(Error::conflict("同一操作编号不能更换范围或人工决定"));
        }
        if record.status == "rejected" {
            return Err(record
                .error
                .unwrap_or_else(|| Error::conflict("操作未通过预检")));
        }
        if let Some(result) = record.result {
            if ["queue-confirm", "queue-undo", "review-confirm-archive"].contains(&action) {
                return optional_rule(engine, &record.plan, result);
            }
            return Ok(result);
        }
        Some(record)
    } else {
        None
    };
    let outcome = match plan {
        Some(existing) if existing.status == "not_started" && !existing.plan.version.is_empty() => {
            engine.apply(existing.plan.request, existing.plan.version)
        }
        _ => engine.execute_direct(request(id.clone(), action, body)),
    };
    match outcome {
        Ok(result) => {
            if ["queue-confirm", "queue-undo", "review-confirm-archive"].contains(&action)
                && let Some(record) = engine.store.get(&id)?
            {
                optional_rule(engine, &record.plan, result)
            } else {
                Ok(result)
            }
        }
        Err(error) => publish_terminal_failure_receipt(engine, &id, action, error),
    }
}
fn failure_result(
    plan: &crate::model::Plan,
    status: &str,
    error: &str,
    skipped: &[Value],
    retained: &[Value],
) -> Value {
    // All accepted files are still unfinished after an aggregate failure. Keep the
    // original per-file skip reason instead of replacing it with the ledger error.
    let mut result = if plan.action == "review-confirm-archive" {
        crate::review_confirm_archive::result(plan, &[], skipped)
    } else {
        archive::result(plan, &[], skipped)
    };
    let mut failures = skipped.to_vec();
    for (index, file) in plan.files.iter().enumerate() {
        if !skipped
            .iter()
            .any(|failure| failure["file_index"].as_u64() == Some(index as u64))
        {
            let message = if status == "rolled_back" {
                format!("本轮已执行的变更已回退：{error}")
            } else if status == "recovery_needed" {
                format!("结果待核对，暂不能重试：{error}")
            } else {
                error.to_owned()
            };
            failures.push(json!({"file_index":index,"src":file.src,"dst":file.dst,"error":{"error":message,"code":if status=="rolled_back"{"archive_rolled_back"}else{"archive_incomplete"},"step":status}}));
        }
    }
    result["failures"] = if plan.action == "review-confirm-archive" {
        crate::review_confirm_archive::result(plan, &[], &failures)["failures"].clone()
    } else {
        archive::result(plan, &[], &failures)["failures"].clone()
    };
    let mut seen = std::collections::BTreeSet::new();
    if let Some(rows) = result["failures"].as_array_mut() {
        rows.retain(|row| seen.insert(row["vid"].as_str().unwrap_or("").to_owned()));
        for row in rows {
            row["retryable"] = json!(status != "recovery_needed" && retained.is_empty());
        }
    }
    let errors = result["errors"].as_array_mut().unwrap();
    if !errors.iter().any(|message| message == error) {
        errors.push(json!(error));
    }
    result["ok"] = json!(false);
    result["rolled_back"] = json!(status == "rolled_back");
    result["recovery_needed"] = json!(status == "recovery_needed");
    if !retained.is_empty() {
        result["external_index_conflicts"] = json!(retained.iter().map(|row| json!({
            "asset_id":row["id"]["$integer"], "path":row["path"], "disposition":"retained_unchanged"
        })).collect::<Vec<_>>());
        result["own_changes_rolled_back"] = json!(status == "rolled_back");
    }
    result
}
fn is_retryable_archive_error(code: &str, status: &str, detail_retryable: Option<bool>) -> bool {
    if matches!(status, "recovery_needed" | "rolling_back") || code == "interrupted_before_start" {
        return false;
    }
    if matches!(
        code,
        "writer_busy" | "storage_unavailable" | "database_unavailable" | "unavailable"
    ) {
        return true;
    }
    detail_retryable == Some(true)
        && !matches!(
            code,
            "review_material_changed"
                | "review_session_expired"
                | "review_not_viewed"
                | "source_changed"
                | "not_found"
                | "outside_media_scope"
                | "invalid_request"
                | "ledger_conflict"
        )
}

fn publish_terminal_failure_receipt(
    engine: &mut Engine,
    id: &str,
    action: &str,
    error: Error,
) -> Result<Value> {
    if let Some(record) = engine.store.get(id)?
        && matches!(record.status.as_str(), "queued" | "not_started")
    {
        let _ = engine
            .store
            .reject(id, &model::OperationError::from_error(&error));
    }
    if matches!(action, "review-confirm-archive" | "archive" | "auto-archive")
        && let Some(record) = engine.store.get(id)?
        && ["rolled_back", "recovery_needed", "failed"].contains(&record.status.as_str())
        && !matches!(record.status.as_str(), "not_started" | "rejected")
    {
        let cause = record
            .error
            .as_ref()
            .map(|e| e.error.as_str())
            .unwrap_or(&error.error);
        let failures = engine.store.failures(id)?;
        let retained = retained_indexes(&engine.store.db, id)?;
        let result = if action == "auto-archive" {
            crate::auto_archive::failure_result(
                &record.plan,
                &record.status,
                cause,
                &failures,
                &retained,
            )
        } else {
            failure_result(&record.plan, &record.status, cause, &failures, &retained)
        };
        if ["rolled_back", "failed"].contains(&record.status.as_str()) {
            let changed = engine.store.db.execute(
                "UPDATE operations SET result=?,revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status=? AND result IS NULL",
                rusqlite::params![serde_json::to_string(&result)?, id, record.status],
            )?;
            if changed != 1 {
                return Err(Error::new(503, "outcome_unknown", "归档回执发布结果待核对"));
            }
        }
        return Ok(result);
    }
    Err(error)
}
fn retained_indexes(db: &rusqlite::Connection, id: &str) -> Result<Vec<Value>> {
    let raw: Option<String> = db.query_row("SELECT evidence FROM steps WHERE operation_id=? AND phase='archive_external_indexes_retained' ORDER BY revision DESC LIMIT 1", [id], |r|r.get(0)).optional()?;
    let Some(raw) = raw else {
        return Ok(vec![]);
    };
    let value: Value = serde_json::from_str(&raw)?;
    serde_json::from_value(value["rows"].clone()).map_err(Into::into)
}
fn journal_failures(db: &rusqlite::Connection, id: &str) -> Result<Vec<Value>> {
    db::rows(
        db,
        "SELECT evidence FROM steps WHERE operation_id=? AND phase='file_failed' ORDER BY revision",
        [id],
    )?
    .into_iter()
    .map(|row| {
        Ok(serde_json::from_str(
            row["evidence"]
                .as_str()
                .ok_or_else(|| Error::conflict("文件失败回执格式无效"))?,
        )?)
    })
    .collect()
}
pub fn progress(config: &Config, id: Option<&str>) -> Result<Value> {
    let db = db::open_readonly(&config.state_db())?;
    let id = match id {
        Some(id) => {
            model::validate_id(id)?;
            Some(id.to_owned())
        }
        None => db
            .query_row(
                "SELECT id FROM operations
                 WHERE json_extract(plan,'$.action') IN ('review-confirm-archive','archive','auto-archive')
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?,
    };
    let Some(id) = id else {
        return Ok(json!({"job":null}));
    };
    let status = match store::status(&config.state_db(), &id) {
        Ok(status) => status,
        Err(error) if error.status == 404 => return Ok(json!({"job":null})),
        Err(error) => return Err(error),
    };
    let (plan, created, updated): (Option<String>, Option<f64>, Option<f64>) = db
        .query_row(
            "SELECT o.plan,unixepoch(o.created_at),unixepoch(COALESCE((SELECT s.at FROM steps s WHERE s.operation_id=o.id ORDER BY s.revision DESC LIMIT 1),o.updated_at)) FROM operations o WHERE o.id=?",
            [&id],
            |r| Ok((Some(r.get(0)?), r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or((None, None, None));
    let plan = plan
        .map(|p| serde_json::from_str::<crate::model::Plan>(&p))
        .transpose()?;
    if plan.as_ref().is_some_and(|p| {
        !matches!(
            p.action.as_str(),
            "review-confirm-archive" | "archive" | "auto-archive"
        )
    }) {
        return Err(Error::conflict("编号属于其他操作"));
    }
    let is_auto = plan
        .as_ref()
        .is_some_and(|p| p.action == "auto-archive");
    let is_direct = plan
        .as_ref()
        .is_some_and(|p| p.action == "review-confirm-archive");
    let state = status["status"].as_str().unwrap_or("unknown");
    let phase = status["phase"].as_str().unwrap_or("unknown");
    let saga_state = status["saga_state"].clone();
    let terminal = ["complete", "failed", "rolled_back", "cancelled", "rejected"].contains(&state);
    let moving = phase.starts_with("file_")
        || phase.starts_with("destination_")
        || phase.starts_with("source_");
    let partial = state == "complete" && status["result"]["ok"] == false;
    let partial_has_success = partial
        && (status["result"]["moved"].as_u64().unwrap_or(0) > 0
            || status["result"]["staged"].as_u64().unwrap_or(0) > 0
            || status["result"]["archived"].as_u64().unwrap_or(0) > 0
            || status["result"]["vids"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()));
    let current = if phase == "duplicate_verification_intent" {
        db.query_row("SELECT json_extract(evidence,'$.src') FROM steps WHERE operation_id=? AND phase='duplicate_verification_intent' ORDER BY revision DESC LIMIT 1",[&id],|r|r.get::<_,String>(0)).optional()?.map(Value::String).unwrap_or_else(|| status["current_file"].clone())
    } else {
        status["current_file"].clone()
    };
    let title = if phase.starts_with("duplicate_") {
        "校验重复文件"
    } else if partial {
        if is_auto { "部分自动归档完成" } else { "部分归档完成" }
    } else if state == "complete" {
        if is_auto { "自动归档完成" } else { "归档完成" }
    } else if state == "rejected" {
        "预检未通过"
    } else if state == "queued" {
        if is_auto { "排队自动归档" } else { "排队归档" }
    } else if state == "rolled_back" {
        "本轮已移动的文件已恢复"
    } else if state == "recovery_needed" {
        "需要核对恢复"
    } else if phase.contains("ledger") {
        "同步 Peach 账本"
    } else if phase.contains("json") || phase.contains("faces") || phase.contains("jobs") {
        "保存归档记录"
    } else if moving {
        "移动文件"
    } else if state == "cancelled" {
        "未开始，已停止受理"
    } else if is_auto {
        "核对自动归档"
    } else {
        "核对归档"
    };
    let kind = if is_auto { "auto-archive" } else { "archive" };
    let job_title = if is_auto { "自动水印归档" } else { "归档视频" };
    let job_status = if state == "complete" && (!partial || partial_has_success) {
        "complete"
    } else if state == "rejected" {
        "rejected"
    } else if state == "queued" {
        "queued"
    } else if state == "cancelled" {
        "cancelled"
    } else if terminal || state == "recovery_needed" {
        "error"
    } else {
        "running"
    };
    let mut job = json!({
        "id": id,
        "kind": kind,
        "action": plan.as_ref().map(|p| p.action.as_str()).unwrap_or("archive"),
        "title": job_title,
        "status": job_status,
        "partial": partial_has_success,
        "saga_state": saga_state,
        "stage": title,
        "current": current,
        "done": if moving { status["completed"].clone() } else { Value::Null },
        "total": if moving { status["total"].clone() } else { Value::Null },
        "unit": if moving { "个文件" } else { "" },
        "failed": status["failed"],
        "started_at": created,
        "updated_at": updated,
        "heartbeat_at": updated,
        "href": if is_direct { "/operations?tab=tasks&view=archive" } else { "/integration?legacy=1" },
        "error": status["error"]
    });
    if state == "rejected" && !status["operation_error"].is_null() {
        job["operation_error"] = status["operation_error"].clone();
    }
    let mut out = json!({"job": job, "saga_state": saga_state});
    if state == "rejected" && !status["operation_error"].is_null() {
        out["error"] = status["operation_error"].clone();
    }
    if let Some(result) = status.get("result") {
        out["result"] = result.clone()
    } else if state == "rejected" {
        let err_msg = status["error"].as_str().unwrap_or("操作未通过预检");
        out["result"] = json!({
            "ok": false,
            "rejected": true,
            "id": id,
            "errors": [err_msg],
            "error": status["operation_error"]
        });
    } else if let Some(plan) = &plan
        && ["rolled_back", "failed", "recovery_needed"].contains(&state)
    {
        let err_msg = status["error"].as_str().unwrap_or("归档未完成");
        let j_failures = journal_failures(&db, &id)?;
        let retained = retained_indexes(&db, &id)?;
        out["result"] = if is_auto {
            crate::auto_archive::failure_result(plan, state, err_msg, &j_failures, &retained)
        } else {
            failure_result(plan, state, err_msg, &j_failures, &retained)
        };
    }
    if state == "cancelled" {
        out["result"] = if is_auto {
            json!({"ok":false,"id":id,"archived":0,"moved":0,"fallback_queued":0,"skipped":0,"results":[],"errors":["请求未开始，已停止受理"]})
        } else if is_direct {
            json!({"ok":false,"id":id,"action":"review-confirm-archive","cancelled":true,"saga_state":"cancelled","moved":0,"archived":0,"errors":["请求未开始，已停止受理"]})
        } else {
            json!({"ok":false,"moved":0,"remaining":crate::review::read(config,"integration-queue.json",json!([]))?.1.as_array().unwrap().len(),"errors":["请求未开始，已停止受理"]})
        };
    }
    Ok(out)
}

pub fn records(config: &Config) -> Result<Value> {
    let db = db::open_readonly(&config.state_db())?;
    let (_, history_val) = crate::review::read(config, "archive-history.json", json!([]))?;
    let (_, queue_val) = crate::review::read(config, "integration-queue.json", json!([]))?;
    let legacy_queue_count = queue_val.as_array().map_or(0, |arr| arr.len());
    let history_all = history_val.as_array().cloned().unwrap_or_default();
    let mut active_archived_vids = std::collections::BTreeSet::<String>::new();
    for item in &history_all {
        if item["undone"] != true
            && let Some(vid) = item["vid"].as_str()
        {
            active_archived_vids.insert(vid.to_owned());
        }
    }
    let has_outbox: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='archive_outbox')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let mut saga_by_op = std::collections::BTreeMap::<String, String>::new();
    if has_outbox {
        let mut stmt = db.prepare("SELECT op_id, saga_state FROM archive_outbox ORDER BY updated_at DESC LIMIT 400")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            if let Ok((k, v)) = row {
                saga_by_op.insert(k, v);
            }
        }
    }

    type RawOpRow = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<f64>,
    );
    let collect_ops = |sql: &str| -> Result<Vec<RawOpRow>> {
        let mut stmt = db.prepare(sql)?;
        let mut out = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            out.push((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ));
        }
        Ok(out)
    };

    // Never truncate in-flight or recovery_needed operations with LIMIT 200.
    let active_and_recovery_ops = collect_ops(
        "SELECT id, plan, status, phase, result, error, error_detail, unixepoch(created_at), unixepoch(updated_at)
         FROM operations INDEXED BY idx_operations_status
         WHERE status IN ('queued','accepted','running','recovery_needed','rolling_back')
           AND json_extract(plan,'$.action') IN ('review-confirm-archive','archive','auto-archive','archive-unarchive')
         ORDER BY created_at DESC, rowid DESC",
    )?;
    let recent_terminal_ops = collect_ops(
        "SELECT id, plan, status, phase, result, error, error_detail, unixepoch(created_at), unixepoch(updated_at)
         FROM operations
         WHERE json_extract(plan,'$.action') IN ('review-confirm-archive','archive','auto-archive','archive-unarchive')
           AND status IN ('complete','failed','rolled_back','rejected')
         ORDER BY created_at DESC, rowid DESC LIMIT 200",
    )?;

    let mut resolved_vids = active_archived_vids;
    for (_, plan_raw, status, _, result_raw, _, _, _, _) in &recent_terminal_ops {
        if status == "complete"
            && let Ok(plan_val) = serde_json::from_str::<Value>(plan_raw)
            && plan_val["action"] == "review-confirm-archive"
            && let Some(res_val) = result_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            && let Some(vids) = res_val.get("vids").and_then(Value::as_array)
        {
            for v in vids {
                if let Some(vid) = v.as_str() {
                    resolved_vids.insert(vid.to_owned());
                }
            }
        }
    }

    let mut seen_ids = std::collections::BTreeSet::<String>::new();
    let mut dead_letters = Vec::new();
    let mut in_flight = Vec::new();
    for (id, plan_raw, status, phase, result_raw, error_raw, error_detail_raw, created_at, updated_at) in
        active_and_recovery_ops
            .into_iter()
            .chain(recent_terminal_ops.into_iter())
    {
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        let plan_val: Value = serde_json::from_str(&plan_raw).unwrap_or(Value::Null);
        let action = plan_val["action"].as_str().unwrap_or("archive").to_owned();
        let payload = &plan_val["request"]["payload"];
        let vids: Vec<String> = payload["vids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| {
                payload["vid"]
                    .as_str()
                    .map(|s| vec![s.to_owned()])
                    .unwrap_or_default()
            });
        let creator = payload["creator"]
            .as_str()
            .or_else(|| plan_val["execution"]["data"]["creator"].as_str())
            .unwrap_or("")
            .to_owned();
        let target_kind = crate::model::target_kind_str(&payload["target_kind"]).to_owned();
        let saga_state = saga_by_op
            .get(&id)
            .cloned()
            .unwrap_or_else(|| status.clone());
        if matches!(status.as_str(), "queued" | "accepted" | "running") {
            in_flight.push(json!({
                "id": id,
                "action": action,
                "status": status,
                "phase": phase,
                "saga_state": saga_state,
                "creator": creator,
                "target_kind": target_kind,
                "vids": vids,
                "file_count": vids.len(),
                "created_at": created_at,
                "updated_at": updated_at,
            }));
            continue;
        }
        let result_val: Option<Value> = result_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let is_partial_failure = status == "complete"
            && result_val
                .as_ref()
                .is_some_and(|r| r["ok"] == false && r["failures"].as_array().is_some_and(|f| !f.is_empty()));
        if is_partial_failure {
            let failures = result_val
                .as_ref()
                .and_then(|r| r["failures"].as_array())
                .cloned()
                .unwrap_or_default();
            let mut unresolved_failed_vids = Vec::new();
            let mut retryable_failed_vids = Vec::new();
            let mut first_retryable_err: Option<(String, String)> = None;
            let mut first_err_pair: Option<(String, String)> = None;
            for f in &failures {
                let Some(vid) = f["vid"].as_str().filter(|v| !v.is_empty()) else {
                    continue;
                };
                if resolved_vids.contains(vid) {
                    continue;
                }
                unresolved_failed_vids.push(vid.to_owned());
                let code = f["error"]["code"]
                    .as_str()
                    .unwrap_or("archive_incomplete")
                    .to_owned();
                let msg = f["error"]["error"]
                    .as_str()
                    .unwrap_or("部分视频归档失败")
                    .to_owned();
                if first_err_pair.is_none() {
                    first_err_pair = Some((code.clone(), msg.clone()));
                }
                if is_retryable_archive_error(&code, "failed", None) {
                    retryable_failed_vids.push(vid.to_owned());
                    if first_retryable_err.is_none() {
                        first_retryable_err = Some((code, msg));
                    }
                }
            }
            if unresolved_failed_vids.is_empty() {
                continue;
            }
            let (err_code, err_msg) = first_retryable_err
                .or(first_err_pair)
                .unwrap_or_else(|| ("archive_incomplete".to_owned(), "部分视频归档失败".to_owned()));
            let retryable = action == "review-confirm-archive" && !retryable_failed_vids.is_empty();
            dead_letters.push(json!({
                "id": id,
                "action": action,
                "status": "partial_failed",
                "phase": phase,
                "saga_state": saga_state,
                "creator": creator,
                "target_kind": target_kind,
                "vids": unresolved_failed_vids,
                "file_count": unresolved_failed_vids.len(),
                "error": err_msg,
                "code": err_code,
                "retryable": retryable,
                "needs_reconcile": false,
                "created_at": created_at,
                "updated_at": updated_at,
            }));
            continue;
        }
        if matches!(
            status.as_str(),
            "failed" | "rolled_back" | "recovery_needed" | "rolling_back" | "rejected"
        ) {
            let is_recovery = matches!(status.as_str(), "recovery_needed" | "rolling_back");
            if !is_recovery && !vids.is_empty() && vids.iter().all(|v| resolved_vids.contains(v)) {
                continue;
            }
            let error_val: Option<Value> = error_raw
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let detail_val: Option<Value> = error_detail_raw
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let err_msg = detail_val
                .as_ref()
                .and_then(|d| d["message"].as_str())
                .or_else(|| error_val.as_ref().and_then(|e| e["error"].as_str()))
                .unwrap_or("归档失败")
                .to_owned();
            let err_code = detail_val
                .as_ref()
                .and_then(|d| d["code"].as_str())
                .or_else(|| error_val.as_ref().and_then(|e| e["code"].as_str()))
                .unwrap_or("archive_failed")
                .to_owned();
            let detail_retryable = detail_val
                .as_ref()
                .and_then(|d| d["retryable"].as_bool());
            let retryable = action == "review-confirm-archive"
                && is_retryable_archive_error(&err_code, &status, detail_retryable);
            dead_letters.push(json!({
                "id": id,
                "action": action,
                "status": status,
                "phase": phase,
                "saga_state": saga_state,
                "creator": creator,
                "target_kind": target_kind,
                "vids": vids,
                "file_count": vids.len(),
                "error": err_msg,
                "code": err_code,
                "retryable": retryable,
                "needs_reconcile": is_recovery,
                "created_at": created_at,
                "updated_at": updated_at,
            }));
        }
    }
    let history: Vec<Value> = history_all.into_iter().rev().take(200).collect();
    Ok(json!({
        "ok": true,
        "dead_letters": dead_letters,
        "in_flight": in_flight,
        "history": history,
        "legacy_queue_count": legacy_queue_count,
        "counts": {
            "dead_letters": dead_letters.len(),
            "in_flight": in_flight.len(),
            "history": history.len(),
        },
    }))
}

pub fn retry_failed_archive(engine: &mut Engine, body: &Value) -> Result<Value> {
    let op_id = body["op_id"]
        .as_str()
        .or_else(|| body["id"].as_str())
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少要重试的操作编号"))?;
    model::validate_id(op_id)?;
    let record = engine
        .store
        .get(op_id)?
        .ok_or_else(|| Error::new(404, "not_found", "找不到原归档操作记录"))?;
    if record.plan.action != "review-confirm-archive" {
        return Err(Error::conflict("仅支持对直连确认归档失败记录发起重试"));
    }
    if matches!(
        record.status.as_str(),
        "recovery_needed" | "rolling_back"
    ) {
        return Err(Error::conflict("该操作处于待恢复状态，请先核对恢复"));
    }
    if !matches!(
        record.status.as_str(),
        "failed" | "rolled_back" | "rejected" | "complete"
    ) {
        return Err(Error::conflict("当前操作状态不支持重试"));
    }
    let candidate_vids: Vec<String> = if record.status == "complete" {
        let failures = record
            .result
            .as_ref()
            .and_then(|r| r["failures"].as_array())
            .ok_or_else(|| Error::conflict("该操作已全部完成，无需重试"))?;
        if record.result.as_ref().is_none_or(|r| r["ok"] != false) || failures.is_empty() {
            return Err(Error::conflict("该操作已全部完成，无需重试"));
        }
        let filtered: Vec<String> = failures
            .iter()
            .filter_map(|f| {
                let vid = f["vid"].as_str()?.trim();
                let code = f["error"]["code"].as_str().unwrap_or("");
                (!vid.is_empty() && is_retryable_archive_error(code, "failed", None))
                    .then(|| vid.to_owned())
            })
            .collect();
        if filtered.is_empty() {
            return Err(Error::conflict(
                "人工决定已过期、材料已变化或参数无效，请回人工确认重新核对",
            ));
        }
        filtered
    } else {
        let err_code = record
            .error_detail
            .as_ref()
            .map(|d| d.code.as_str())
            .or_else(|| record.error.as_ref().map(|e| e.code.as_str()))
            .unwrap_or("");
        let detail_retryable = record.error_detail.as_ref().map(|d| d.retryable);
        if !is_retryable_archive_error(err_code, &record.status, detail_retryable) {
            return Err(Error::conflict(
                "人工决定已过期、材料已变化或参数无效，请回人工确认重新核对",
            ));
        }
        let orig_payload = record
            .plan
            .request
            .payload
            .as_ref()
            .and_then(|v| v.as_object())
            .ok_or_else(|| Error::conflict("原操作缺少归档参数"))?;
        let orig_vids = crate::review::vids(orig_payload.get("vids").unwrap_or(&Value::Null))?;
        let already_succeeded: std::collections::BTreeSet<&str> = record
            .result
            .as_ref()
            .and_then(|r| r.get("vids"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        orig_vids
            .into_iter()
            .filter(|v| !already_succeeded.contains(v.as_str()))
            .collect()
    };
    if candidate_vids.is_empty() {
        return Err(Error::conflict("该操作下所有视频已完成归档，无需重试"));
    }
    let orig_payload = record
        .plan
        .request
        .payload
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or_else(|| Error::conflict("原操作缺少归档参数"))?;

    let digest = model::hash(&json!([op_id, "retry", candidate_vids]));
    let mut bytes = [0_u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let retry_id = uuid::Uuid::from_bytes(bytes).to_string();

    if let Some(existing) = engine.store.get(&retry_id)? {
        if let Some(res) = existing.result {
            return optional_rule(engine, &existing.plan, res);
        }
        if let Some(err) = existing.error {
            return Err(err);
        }
        return Ok(json!({
            "id": retry_id,
            "status": existing.status,
            "accepted": true,
        }));
    }

    let (_, history) = crate::review::read(&engine.config, "archive-history.json", json!([]))?;
    let active_archived: std::collections::BTreeSet<&str> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["undone"] != true)
        .filter_map(|r| r["vid"].as_str())
        .collect();
    let remaining_vids: Vec<String> = candidate_vids
        .into_iter()
        .filter(|v| !active_archived.contains(v.as_str()))
        .collect();
    if remaining_vids.is_empty() {
        return Err(Error::conflict("该操作下所有视频已完成归档，无需重试"));
    }

    // Verify all remaining source files still exist before admitting a retry.
    let vid_set: std::collections::BTreeSet<String> = remaining_vids.iter().cloned().collect();
    let sources = crate::review::sources_for_vids(&engine.config, &vid_set)?;
    let scan_dirs = crate::review::read_scan_dirs(&engine.config);
    for vid in &remaining_vids {
        let Some(src) = crate::review::source_with_scan_dirs(&engine.config, vid, &sources, &scan_dirs) else {
            return Err(Error::conflict("部分源文件已缺失，无法重试归档"));
        };
        let stat = crate::review::safe_source(&engine.config, &src)?;
        if stat.len() == 0 {
            return Err(Error::conflict("源文件为 0 字节，无法重试归档").at(&src));
        }
    }

    let mut next_payload = orig_payload.clone();
    next_payload.insert("vids".into(), json!(remaining_vids));
    next_payload.remove("operation_id");
    next_payload.remove("id");
    next_payload.remove("at");

    let retry_req = request(
        retry_id.clone(),
        "review-confirm-archive",
        Value::Object(next_payload),
    );
    match engine.execute_retry_confirm_archive(retry_req) {
        Ok(res) => {
            if let Some(rec) = engine.store.get(&retry_id)? {
                optional_rule(engine, &rec.plan, res)
            } else {
                Ok(res)
            }
        }
        Err(err) => publish_terminal_failure_receipt(engine, &retry_id, "review-confirm-archive", err),
    }
}

fn optional_rule(
    engine: &mut Engine,
    parent: &crate::model::Plan,
    mut result: Value,
) -> Result<Value> {
    let (field, warning, action, prefix) = if parent.action == "queue-undo" {
        (
            "optional_restore",
            "warning",
            "queue-restore",
            "归名已撤销，分析状态未确认恢复",
        )
    } else {
        (
            "optional_rule",
            "rule_warning",
            "queue-rule",
            "归名已保存，账号规则未确认保存",
        )
    };
    let Some(payload) = parent
        .execution
        .as_ref()
        .and_then(|e| e.data.get(field))
        .filter(|v| !v.is_null())
    else {
        return Ok(result);
    };
    if result.get(warning).is_none() {
        return Ok(result);
    }
    crate::fault::checkpoint(&engine.config, "optional_parent_committed")?;
    let digest = model::hash(&json!([parent.id, action]));
    let mut bytes = [0_u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap()
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let id = uuid::Uuid::from_bytes(bytes).to_string();
    let requested = request(id.clone(), action, payload.clone());
    if engine.store.fenced(&id)?
        && result[warning]
            .as_str()
            .is_some_and(|v| v.starts_with(&format!("{prefix}：")))
    {
        return Ok(result);
    }
    let attempt = (|| -> Result<Value> {
        if let Some(record) = engine.store.get(&id)?
            && record.status == "not_started"
            && !record.plan.version.is_empty()
        {
            return engine.apply(record.plan.request, record.plan.version);
        }
        engine.execute_direct(requested.clone())
    })();
    match attempt {
        Ok(_) => {
            crate::fault::checkpoint(&engine.config, "optional_rule_committed")?;
            result.as_object_mut().unwrap().remove(warning);
        }
        Err(error) => {
            match engine.store.get(&id)? {
                Some(record)
                    if matches!(
                        record.status.as_str(),
                        "not_started" | "queued" | "rejected"
                    ) =>
                {
                    let version = (!record.plan.version.is_empty())
                        .then_some(record.plan.version.as_str());
                    engine.store.fence(&record.plan.request, version)?;
                }
                None => {
                    engine.store.fence(&requested, None)?;
                }
                _ => {}
            }
            result[warning] = json!(format!("{prefix}：{}", error.error));
        }
    }
    engine.store.complete(parent, &result)?;
    Ok(result)
}
