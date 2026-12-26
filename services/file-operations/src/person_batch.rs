//! A batch is durable orchestration over independent person transactions.
//! Parent intent, child intents, progress and receipts share the sole operation store.
use crate::{
    config::Config,
    engine::Engine,
    files::{self, WriteGate},
    model::{AffectedStores, Error, ExecutionIntent, FailurePolicy, Plan, Request, Result, hash},
    native, person_directory, person_registration,
    record_store::{EntityPreconditionSet, JsonRecordStore, MetadataStore as _, RecordPrecondition},
    store::{self, Store},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const ACTION: &str = "person-batch";
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    action: String,
    people: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
}
fn children(parent: &Plan) -> Result<Vec<Plan>> {
    if parent.action != ACTION {
        return Err(Error::conflict("操作编号不属于人物批次"));
    }
    Ok(serde_json::from_value(
        parent
            .execution
            .as_ref()
            .ok_or_else(|| Error::conflict("批次意图缺失"))?
            .data["plans"]
            .clone(),
    )?)
}
fn selection(parent: &Plan) -> Result<Selection> {
    Ok(serde_json::from_value(
        parent
            .request
            .payload
            .clone()
            .ok_or_else(|| Error::conflict("批次范围缺失"))?,
    )?)
}
pub(crate) const REJECT_CHILD_SQL: &str = "SELECT o.id FROM operations o INDEXED BY idx_operations_person_batch, json_each(json_extract(o.plan,'$.execution.data.plans')) c WHERE json_extract(o.plan,'$.action')='person-batch' AND json_extract(c.value,'$.id')=? LIMIT 1";
pub(crate) const RECOVER_SQL: &str = "SELECT id FROM operations INDEXED BY idx_operations_person_batch WHERE json_extract(plan,'$.action')='person-batch' AND (status='batch_running' OR json_extract(result,'$.recovery_needed')=1)";

/// Child IDs cannot be used through standalone preview/apply/reconcile routes.
/// The immutable parent records the exact original request, not only a display label.
pub fn reject_child(store: &Store, id: &str) -> Result<()> {
    let parent: Option<String> = store.db.query_row(REJECT_CHILD_SQL, [id], |r| r.get(0)).optional()?;
    if parent.is_some() {
        return Err(Error::conflict("此子操作由原批次管理，请查询或提交原批次"));
    }
    let preview_parent: Option<String> = store.db.query_row(
        "SELECT p.id FROM previews p, json_each(json_extract(p.plan,'$.execution.data.plans')) c WHERE p.action='person-batch' AND p.expires_at > unixepoch() AND json_extract(c.value,'$.id')=? LIMIT 1",
        [id], |r| r.get(0)).optional()?;
    if preview_parent.is_some() {
        return Err(Error::conflict("此子操作由原批次管理，请查询或提交原批次"));
    }
    Ok(())
}
fn canonical(config: &Config, input: Selection) -> Result<Selection> {
    if !["merge", "delete"].contains(&input.action.as_str())
        || input.people.is_empty()
        || input.people.len() > 50
    {
        return Err(Error::new(400, "invalid_request", "请选择 1–50 个人物"));
    }
    let people = input
        .people
        .iter()
        .map(|name| {
            files::validate_name(name)?;
            person_registration::selected(config, name)
        })
        .collect::<Result<Vec<_>>>()?;
    let unique = people.iter().collect::<std::collections::BTreeSet<_>>();
    if unique.len() != people.len() || (input.action == "merge" && people.len() < 2) {
        return Err(Error::new(
            400,
            "invalid_request",
            "合并至少选择两位不同人物，删除至少选择一位",
        ));
    }
    let target = if input.action == "merge" {
        let name = input
            .target
            .ok_or_else(|| Error::new(400, "invalid_request", "请选择保留人物"))?;
        files::validate_name(&name)?;
        let name = person_registration::canonical(config, &name)?;
        if !people.contains(&name) {
            return Err(Error::new(
                400,
                "invalid_request",
                "保留人物必须从已选人物中选择",
            ));
        }
        Some(name)
    } else {
        if input.target.is_some() {
            return Err(Error::new(400, "invalid_request", "删除不接受保留人物"));
        }
        None
    };
    Ok(Selection {
        action: input.action,
        people,
        target,
    })
}
fn presentation(config: &Config, plan: &Plan) -> Result<Value> {
    let plans = children(plan)?
        .iter()
        .map(|child| {
            let mut value = json!(child);
            value["target_directory"] = json!(person_directory::roots(config, child).1);
            value
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"id":plan.id,"version":plan.version,"request":selection(plan)?,"plans":plans,"backend":"rust"}),
    )
}
fn preview(engine: &mut Engine, body: Value) -> Result<Value> {
    let id = body["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    crate::model::validate_id(&id)?;
    let input: Selection = serde_json::from_value(body["request"].clone())?;
    // A saved request remains retrievable after identities change as a result of its execution.
    if let Some(existing) = engine.store.get(&id)? {
        children(&existing.plan)?;
        if serde_json::to_value(&input)? != existing.plan.request.payload.clone().unwrap() {
            return Err(Error::conflict("同一批次编号不能更换请求"));
        }
        return presentation(&engine.config, &existing.plan);
    }
    if let Some(existing_preview) = engine.store.get_preview(&id)? {
        children(&existing_preview.plan)?;
        if serde_json::to_value(&input)? != existing_preview.plan.request.payload.clone().unwrap() {
            return Err(Error::conflict("同一批次编号不能更换请求"));
        }
        return presentation(&engine.config, &existing_preview.plan);
    }
    let input = canonical(&engine.config, input)?;
    let mut plans = vec![];
    let mut child_preconditions = BTreeMap::<String, EntityPreconditionSet>::new();
    for person in input
        .people
        .iter()
        .filter(|p| Some(*p) != input.target.as_ref())
    {
        let request = Request {
            id: uuid::Uuid::new_v4().to_string(),
            action: if input.action == "merge" {
                "merge-person"
            } else {
                "delete-person"
            }
            .into(),
            person: person.clone(),
            files: vec![],
            filename: String::new(),
            target_person: input.target.clone(),
            target_folder: None,
            payload: None,
        };
        let child = native::plan(&engine.config, request)?;
        let pre = native::preconditions(&engine.config, &child)?;
        child_preconditions.insert(child.id.clone(), pre);
        plans.push(child);
    }
    let request = Request {
        id: id.clone(),
        action: ACTION.into(),
        person: String::new(),
        files: vec![],
        filename: String::new(),
        target_person: input.target.clone(),
        target_folder: None,
        payload: Some(json!(input)),
    };
    let mut parent = Plan {
        id: id.clone(),
        request,
        version: String::new(),
        action: ACTION.into(),
        person: String::new(),
        target_person: input.target.unwrap_or_default(),
        files: vec![],
        total_bytes: plans.iter().map(|p| p.total_bytes).sum(),
        directories: vec![],
        ledger_version: String::new(),
        metadata_version: String::new(),
        execution: Some(ExecutionIntent {
            scopes: vec![],
            failure_policy: FailurePolicy::Rollback,
            stores: AffectedStores {
                faces: false,
                jobs: false,
                ledger: false,
            },
            data: json!({"plans":plans}),
            result: json!({}),
        }),
    };
    if serde_json::to_vec(&parent)?.len() > 64 * 1024 * 1024 {
        return Err(Error::new(413, "scope_too_large", "批次预览超过 64 MiB"));
    }
    parent.version = hash(&parent);
    files::claim_owner_for(&engine.config, &id, ACTION)?;
    for child in &plans {
        files::claim_owner_for(&engine.config, &child.id, &child.action)?;
    }
    engine.store.save_preview(
        &parent,
        Some(&serde_json::to_value(&child_preconditions)?),
        store::DEFAULT_PREVIEW_TTL_SECS,
    )?;
    presentation(&engine.config, &parent)
}
fn verify_original(engine: &Engine, plan: &Plan) -> Result<()> {
    native::revalidate(&engine.config, plan)?;
    for file in &plan.files {
        let stat = std::fs::symlink_metadata(&file.src)?;
        if files::fingerprint(&file.src, &stat) != file.version {
            return Err(Error::conflict("人物文件已变化，请重新预览"));
        }
    }
    Ok(())
}
/// Preserve the source scope and its identities while allowing earlier successful
/// people to change target collisions, aliases, and shared metadata.
fn source_proof(plan: &Plan) -> Result<Value> {
    let inventory =
        person_directory::intent(plan)?.ok_or_else(|| Error::conflict("来源目录证据缺失"))?;
    Ok(
        json!({"person":plan.person,"files":plan.files.iter().map(|f|json!([f.src,f.version,f.vids])).collect::<Vec<_>>(),"directories":inventory.directories.iter().map(|d|json!([d.src,d.identity,d.parent])).collect::<Vec<_>>() }),
    )
}
fn result(
    db: &rusqlite::Connection,
    parent: &Plan,
    error: Option<&str>,
    allow_unadmitted_children: bool,
) -> Result<Value> {
    let mut completed = vec![];
    let mut remaining = vec![];
    let mut recovery = false;
    let mut child_error = None;
    for original in children(parent)? {
        let Some(child) = store::record(db, &original.id)? else {
            if allow_unadmitted_children {
                remaining.push(original.person);
                continue;
            }
            return Err(Error::conflict("批次子操作记录缺失"));
        };
        if child.request_hash != hash(&original.request) {
            return Err(Error::conflict("批次子操作请求不匹配"));
        }
        if child.status == "complete" {
            let receipt = child
                .result
                .ok_or_else(|| Error::conflict("已完成子操作缺少回执"))?;
            completed.push(json!({"person":original.person,"result":receipt}));
        } else {
            remaining.push(original.person);
            recovery |= ["accepted", "running", "recovery_needed", "rolling_back"]
                .contains(&child.status.as_str());
            if child_error.is_none() {
                child_error = child.error.map(|e| e.error);
            }
        }
    }
    let mut value = json!({"ok":remaining.is_empty(),"completed":completed,"remaining":remaining,"target":selection(parent)?.target});
    if !value["ok"].as_bool().unwrap() {
        if let Some(message) = child_error.as_deref().or(error) {
            value["error"] = json!(message);
        }
        if recovery {
            value["recovery_needed"] = json!(true);
        }
    }
    Ok(value)
}
fn finish(engine: &mut Engine, parent: &Plan, error: Option<&str>) -> Result<Value> {
    let mut value = result(&engine.store.db, parent, error, false)?;
    // A failure before child admission may still leave its gate durable. Never
    // present this as an ordinary compensated failure or silently clear that gate.
    match crate::control::read(
        &engine.config.base.join(".review-write.lock"),
        crate::control::MARKER_LIMIT,
    ) {
        Ok(Some(raw)) => match serde_json::from_str::<Value>(&raw) {
            Ok(marker) => {
                if children(parent)?
                    .iter()
                    .any(|p| marker["operation"] == p.id)
                {
                    value["recovery_needed"] = json!(true);
                }
            }
            Err(_) => {
                value["recovery_needed"] = json!(true);
            }
        },
        Err(_) => {
            value["recovery_needed"] = json!(true);
        }
        Ok(None) => (),
    }
    engine.store.complete(parent, &value)?;
    let (batch_action, batch_vids, batch_people) = crate::locks::entities_from_plan(parent);
    if value["recovery_needed"] == true {
        let mut marked_child = false;
        if let Ok(child_plans) = children(parent) {
            for child in child_plans {
                if let Ok(Some(rec)) = engine.store.get(&child.id)
                    && matches!(
                        rec.status.as_str(),
                        "accepted" | "running" | "recovery_needed" | "rolling_back"
                    )
                {
                    let (child_action, child_vids, child_people) =
                        crate::locks::entities_from_plan(&rec.plan);
                    engine.locks.mark_recovery_needed(
                        &child.id,
                        &child_action,
                        child_vids,
                        child_people,
                    );
                    marked_child = true;
                }
            }
        }
        if marked_child {
            engine.locks.release_op(&parent.id);
        } else {
            engine.locks.mark_recovery_needed(
                &parent.id,
                &batch_action,
                batch_vids,
                batch_people,
            );
        }
    } else {
        let outcome = if value["ok"] == true {
            "complete"
        } else {
            "failed"
        };
        engine
            .locks
            .settle(&parent.id, outcome, batch_vids, batch_people);
    }
    Ok(value)
}
fn apply(engine: &mut Engine, body: Value) -> Result<Value> {
    let id = body["id"]
        .as_str()
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少批次编号"))?;
    crate::model::validate_id(id)?;
    let existing_op = engine.store.get(id)?;
    let preview_rec = if existing_op.is_some() {
        engine.store.get_preview_any(id)?
    } else {
        engine.store.get_preview(id)?
    };
    let (parent, status, was_in_ops, child_preconditions): (
        Plan,
        String,
        bool,
        Option<BTreeMap<String, EntityPreconditionSet>>,
    ) = if let Some(record) = existing_op {
        if body["version"] != record.plan.version {
            return Err(Error::conflict("预览已失效，请重新预览"));
        }
        if let Some(saved) = record.result {
            return Ok(saved);
        }
        if record.status == "rejected" {
            return Err(record
                .error
                .unwrap_or_else(|| Error::conflict("批次未通过预检")));
        }
        if !matches!(record.status.as_str(), "not_started" | "queued") {
            return Err(Error::new(
                503,
                "recovery_required",
                "此批次已受理，请查询原回执",
            ));
        }
        let pre = preview_rec
            .and_then(|p| p.preconditions)
            .map(serde_json::from_value)
            .transpose()?;
        (record.plan, record.status, true, pre)
    } else if let Some(preview) = preview_rec {
        if body["version"] != preview.plan.version {
            return Err(Error::conflict("预览已失效，请重新预览"));
        }
        let pre = preview
            .preconditions
            .map(serde_json::from_value)
            .transpose()?;
        (preview.plan, "not_started".into(), false, pre)
    } else {
        return Err(Error::new(404, "not_found", "找不到此批次"));
    };
    let plans = children(&parent)?;
    if engine.store.blocked()? {
        let err = Error::new(
            503,
            "recovery_required",
            "存在未核对操作，已暂停新写入",
        );
        if status == "queued" {
            let _ = engine
                .store
                .reject(id, &crate::model::OperationError::from_error(&err));
        }
        return Err(err);
    }
    // Acquire the FIRST CHILD's gate. Pass it directly into the native executor;
    // never hold a parent gate while asking a child to acquire another one.
    let gate = match WriteGate::acquire(&engine.config, &plans[0].id) {
        Ok(g) => g,
        Err(err) => {
            if status == "queued" {
                let _ = engine
                    .store
                    .reject(id, &crate::model::OperationError::from_error(&err));
            }
            return Err(err);
        }
    };
    engine
        .store
        .remember_gate(&plans[0].id, &gate.evidence()?)?;
    let (batch_action, batch_vids, batch_people) = crate::locks::entities_from_plan(&parent);
    engine.locks.mark_running(
        &parent.id,
        &batch_action,
        batch_vids.clone(),
        batch_people.clone(),
    );
    let record_store = JsonRecordStore::new(engine.config.clone());
    let checked = (|| -> Result<()> {
        if let Some(ref pre_map) = child_preconditions {
            for p in &plans {
                if let Some(pre) = pre_map.get(&p.id) {
                    record_store
                        .check_preconditions(pre)
                        .map_err(|d| d.into_error())?;
                }
            }
        }
        plans.iter().try_for_each(|p| verify_original(engine, p))
    })();
    if let Err(error) = checked {
        let _ = engine
            .store
            .reject(id, &crate::model::OperationError::from_error(&error));
        gate.release()?;
        engine
            .locks
            .settle(&parent.id, "rejected", batch_vids, batch_people);
        return Err(error);
    }
    {
        let tx = engine
            .store
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let parent_req_hash = hash(&parent.request);
        let parent_raw = serde_json::to_string(&parent)?;
        if was_in_ops {
            let changed = tx.execute(
                "UPDATE operations SET request_hash=?1,plan=?2,status='batch_running',phase='batch_validated',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=?3 AND status IN ('not_started','queued')",
                params![parent_req_hash, parent_raw, id],
            )?;
            if changed != 1 {
                return Err(Error::conflict("批次状态已变化，拒绝重复受理"));
            }
        } else {
            tx.execute(
                "INSERT INTO operations(id,request_hash,plan,status,phase,revision) VALUES(?1,?2,?3,'batch_running','batch_validated',1)",
                params![id, parent_req_hash, parent_raw],
            )?;
        }
        let step_evidence =
            json!({"children":plans.iter().map(|p|&p.id).collect::<Vec<_>>()});
        tx.execute(
            "INSERT INTO steps(operation_id,revision,phase,evidence) VALUES(?1,COALESCE((SELECT MAX(revision) FROM steps WHERE operation_id=?1),(SELECT revision FROM operations WHERE id=?1))+1,'batch_validated',?2)",
            params![id, serde_json::to_string(&step_evidence)?],
        )?;
        for child in &plans {
            tx.execute(
                "INSERT OR IGNORE INTO operations(id,request_hash,plan,status,phase) VALUES(?1,?2,?3,'not_started','batch_pending')",
                params![child.id, hash(&child.request), serde_json::to_string(child)?],
            )?;
        }
        tx.execute("DELETE FROM previews WHERE id=?1", [id])?;
        tx.commit()?;
    }
    crate::fault::checkpoint(&engine.config, "batch_validated")?;
    let mut first_gate = Some(gate);
    for (index, original) in plans.iter().enumerate() {
        engine.store.step(
            id,
            "batch_running",
            "batch_child",
            json!({"child":original.id,"active_person":original.person,"index":index}),
        )?;
        let gate = if let Some(gate) = first_gate.take() {
            gate
        } else {
            match WriteGate::acquire(&engine.config, &original.id) {
                Ok(gate) => gate,
                Err(e) => return finish(engine, &parent, Some(&e.error)),
            }
        };
        engine
            .store
            .remember_gate(&original.id, &gate.evidence()?)?;
        let prepared = (|| -> Result<Plan> {
            crate::fault::checkpoint(&engine.config, &format!("batch_before_child:{index}"))?;
            if let Some(pre) = child_preconditions.as_ref().and_then(|m| m.get(&original.id)) {
                let queued_checks = EntityPreconditionSet {
                    scope: pre.scope.clone(),
                    files: vec![],
                    records: pre
                        .records
                        .iter()
                        .filter(|r| matches!(r, RecordPrecondition::PersonQueuedVids { .. }))
                        .cloned()
                        .collect(),
                };
                record_store
                    .check_preconditions(&queued_checks)
                    .map_err(|d| d.into_error())?;
            }
            let current = native::plan(&engine.config, original.request.clone())?;
            if source_proof(original)? != source_proof(&current)? {
                return Err(Error::conflict(
                    "来源文件在批量操作期间变化，已停止剩余操作",
                ));
            }
            let changed=engine.store.db.execute("UPDATE operations SET plan=?,revision=revision+1 WHERE id=? AND status='not_started' AND request_hash=?",params![serde_json::to_string(&current)?,original.id,hash(&original.request)])?;
            if changed != 1 {
                return Err(Error::conflict("批次子操作已受理，不能重复执行"));
            }
            Ok(current)
        })();
        let child = match prepared {
            Ok(plan) => plan,
            Err(e) => {
                gate.release()?;
                return finish(engine, &parent, Some(&e.error));
            }
        };
        crate::fault::checkpoint(&engine.config, &format!("batch_child_prepared:{index}"))?;
        let outcome = engine.apply_child_under_gate(child.clone(), child.version, None, gate);
        // A child commit may be durable even if the parent did not receive it.
        crate::fault::checkpoint(&engine.config, &format!("batch_child_returned:{index}"))?;
        if let Err(e) = outcome {
            return finish(engine, &parent, Some(&e.error));
        }
        engine.store.step(
            id,
            "batch_running",
            "batch_child_complete",
            json!({"child":original.id,"person":original.person,"index":index}),
        )?;
        crate::fault::checkpoint(&engine.config, &format!("batch_child_recorded:{index}"))?;
    }
    finish(engine, &parent, None)
}
fn reconcile(engine: &mut Engine, body: Value) -> Result<Value> {
    let id = body["id"]
        .as_str()
        .ok_or_else(|| Error::new(400, "invalid_request", "缺少批次编号"))?;
    crate::model::validate_id(id)?;
    let Some(record) = engine.store.get(id)? else {
        if let Some(preview) = engine.store.get_preview(id)? {
            children(&preview.plan)?;
            if body["version"] != preview.plan.version {
                return Err(Error::conflict("核对范围与原批次不一致"));
            }
            return Err(Error::conflict("批次尚未执行，请使用原预览确认"));
        }
        return Err(Error::new(404, "not_found", "找不到此批次"));
    };
    let plans = children(&record.plan)?;
    if body["version"] != record.plan.version {
        return Err(Error::conflict("核对范围与原批次不一致"));
    }
    if record.status == "not_started" {
        return Err(Error::conflict("批次尚未执行，请使用原预览确认"));
    }
    for original in plans {
        if let Some(child) = engine.store.get(&original.id)? {
            if child.request_hash != hash(&original.request) {
                return Err(Error::conflict("批次子操作请求不匹配"));
            }
            if ["recovery_needed", "rolling_back"].contains(&child.status.as_str()) {
                engine.recover_one(&original.id);
            }
        }
    }
    finish(engine, &record.plan, Some("未完成范围请重新预览"))
}
pub fn execute(engine: &mut Engine, body: Value) -> Result<Value> {
    match body["mode"].as_str() {
        Some("preview") => preview(engine, body),
        Some("apply") => apply(engine, body),
        Some("reconcile") => reconcile(engine, body),
        _ => Err(Error::new(400, "invalid_request", "请选择预览或执行操作")),
    }
}
pub fn progress(config: &Config, id: &str) -> Result<Value> {
    crate::model::validate_id(id)?;
    let db = crate::db::open_readonly(&config.state_db())?;
    let record = match store::record(&db, id)? {
        Some(rec) => rec,
        None => {
            let Some(preview) = store::get_preview_conn(&db, id)? else {
                return Err(Error::new(404, "not_found", "找不到此批次"));
            };
            store::Record {
                plan: preview.plan,
                request_hash: preview.request_hash,
                status: "not_started".into(),
                phase: "preview".into(),
                revision: 0,
                result: None,
                error: None,
                error_detail: None,
            }
        }
    };
    let parent = record.plan;
    children(&parent)?;
    let allow_unadmitted = matches!(record.status.as_str(), "not_started" | "queued" | "rejected");
    let value = if let Some(saved) = record.result {
        saved
    } else {
        result(&db, &parent, None, allow_unadmitted)?
    };
    let active:Option<String>=db.query_row("SELECT json_extract(evidence,'$.active_person') FROM steps WHERE operation_id=? AND phase='batch_child' ORDER BY revision DESC LIMIT 1",[id],|r|r.get(0)).optional()?;
    let status = if record.status == "not_started" {
        "preview"
    } else if record.status == "queued" {
        "queued"
    } else if record.status == "rejected" {
        "rejected"
    } else if record.status == "complete" {
        "complete"
    } else {
        "running"
    };
    let detail = record
        .error_detail
        .clone()
        .or_else(|| record.error.as_ref().map(crate::model::OperationError::from_error));
    let mut response = json!({"id":id,"status":status,"completed":value["completed"].as_array().unwrap().iter().map(|v|v["person"].clone()).collect::<Vec<_>>(),"remaining":value["remaining"],"error":value["error"].as_str().or(record.error.as_ref().map(|e|e.error.as_str())),"recovery_needed":value["recovery_needed"]==true});
    if let Some(op_err) = detail {
        response["operation_error"] = json!(op_err);
    }
    if status == "running" {
        response["active_person"] = json!(active);
    }
    if status == "complete" {
        response["result"] = value;
    }
    Ok(response)
}
/// Child startup recovery has already run under the lifetime executor lock.
/// Fold committed receipts, never redo successful people or auto-start remaining ones.
pub fn recover(engine: &mut Engine) -> Result<()> {
    let ids = {
        let mut statement = engine.store.db.prepare(RECOVER_SQL)?;
        statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for id in ids {
        let parent = engine.store.get(&id)?.unwrap().plan;
        finish(
            engine,
            &parent,
            Some("执行器重启，已保留完成回执；未完成范围请重新预览"),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_store::{DocId, RecordDelta, RecordKey};
    use rusqlite::{Connection, params};
    use std::fs;

    #[test]
    fn batch_preview_uses_previews_and_guards_against_same_person_queue_confirm() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-admin-person-batch-test-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(base.join("external-profiles")).unwrap();
        for name in ["Alice", "Carol", "Bob", "Dave", "Eve"] {
            fs::create_dir_all(media.join("pikpak/creators").join(name)).unwrap();
        }
        fs::write(root.join(".fileops-fixture"), "person file operations").unwrap();

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            parity_root: None,
            fixture: Some(root.clone()),
        };

        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();
        for (vid, person, file) in [
            ("vid-a", "Alice", "a.mp4"),
            ("vid-c", "Carol", "c.mp4"),
            ("vid-b", "Bob", "b.mp4"),
            ("vid-d", "Dave", "d.mp4"),
            ("vid-e", "Eve", "e.mp4"),
        ] {
            let p = config.creators().join(person).join(file);
            fs::write(&p, format!("bytes-{vid}")).unwrap();
            faces
                .execute(
                    "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                    params![vid, p.display().to_string(), file, person],
                )
                .unwrap();
        }
        fs::write(base.join("integration-queue.json"), "[]").unwrap();

        Connection::open(&config.ledger).unwrap()
            .execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql")).unwrap();
        let mut engine = Engine::new(config.clone()).unwrap();
        let batch1 = uuid::Uuid::new_v4().to_string();
        let prev1 = execute(
            &mut engine,
            json!({
                "mode": "preview",
                "id": batch1,
                "request": {
                    "action": "merge",
                    "people": ["Alice", "Carol", "Bob"],
                    "target": "Bob"
                }
            }),
        )
        .unwrap();
        let ver1 = prev1["version"].as_str().unwrap().to_owned();
        assert!(engine.store.get(&batch1).unwrap().is_none());
        assert!(engine.store.get_preview(&batch1).unwrap().is_some());
        for child in prev1["plans"].as_array().unwrap() {
            let cid = child["id"].as_str().unwrap();
            assert!(engine.store.get(cid).unwrap().is_none());
            assert!(reject_child(&engine.store, cid).is_err());
        }
        let prog1 = progress(&config, &batch1).unwrap();
        assert_eq!(prog1["status"], "preview");

        // Unrelated concurrent queue-confirm for "Other" must NOT invalidate batch1.
        let rs = JsonRecordStore::new(config.clone());
        rs.apply_deltas(
            "unrelated-queue-op",
            &[RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("vid-other".into()),
                before: None,
                after: Some(json!({"vid": "vid-other", "creator": "Other"})),
            }],
        )
        .unwrap();

        let applied1 = execute(
            &mut engine,
            json!({"mode": "apply", "id": batch1, "version": ver1}),
        )
        .unwrap();
        assert_eq!(applied1["ok"], true);
        assert!(engine.store.get_preview(&batch1).unwrap().is_none());

        // Same-person conflict: batch2 previews merge(Dave -> Eve), then Dave gets queued in integration-queue.json.
        let batch2 = uuid::Uuid::new_v4().to_string();
        let prev2 = execute(
            &mut engine,
            json!({
                "mode": "preview",
                "id": batch2,
                "request": {
                    "action": "merge",
                    "people": ["Dave", "Eve"],
                    "target": "Eve"
                }
            }),
        )
        .unwrap();
        let ver2 = prev2["version"].as_str().unwrap().to_owned();

        rs.apply_deltas(
            "conflicting-queue-op",
            &[RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("vid-q-dave".into()),
                before: None,
                after: Some(json!({"vid": "vid-q-dave", "creator": "Dave"})),
            }],
        )
        .unwrap();

        let err2 = execute(
            &mut engine,
            json!({"mode": "apply", "id": batch2, "version": ver2}),
        )
        .unwrap_err();
        assert_eq!(err2.status, 409);
        assert_eq!(err2.code, "person_references_changed");
        let _ = fs::remove_dir_all(root);
    }
}
