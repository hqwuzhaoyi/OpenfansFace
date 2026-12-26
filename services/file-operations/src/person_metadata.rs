//! Selected-file metadata deltas. Identifiers and raw OCR/audit strings are never rewritten.
use crate::{
    config::Config,
    db, files,
    metadata::{self, Snapshot},
    model::{Plan, Result, is_channel_row},
    person_merge_metadata::{combine_report_identity, merge_names},
    record_store::{
        DocId, JsonRecordStore, PersonKey, RecordDelta, RecordKey, collect_vids_array_deltas,
        extract_account_key, extract_archive_op_id, person_rejection_map_key,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs,
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StagingMode {
    None,
    StageDelete,
    StageRestore,
}

#[derive(Default)]
struct DeltaMap(BTreeMap<(DocId, RecordKey), (Option<Value>, Option<Value>)>);

impl DeltaMap {
    fn set(&mut self, doc: DocId, key: RecordKey, before: Option<Value>, after: Option<Value>) {
        match self.0.entry((doc, key)) {
            Entry::Vacant(slot) => {
                slot.insert((before, after));
            }
            Entry::Occupied(mut slot) => {
                slot.get_mut().1 = after;
            }
        }
    }

    fn into_vec(self) -> Vec<RecordDelta> {
        self.0
            .into_iter()
            .filter(|(_, (before, after))| before != after)
            .map(|((doc, key), (before, after))| RecordDelta {
                doc,
                key,
                before,
                after,
            })
            .collect()
    }
}

struct MatchCtx {
    selected_vids: BTreeSet<String>,
    src_paths: BTreeSet<String>,
    dir_prefixes: Vec<(String, String)>,
    identity_names: BTreeSet<String>,
    source_names: Vec<String>,
    target_names: Vec<String>,
    thumbs: Vec<String>,
    timestamp: String,
    is_person_op: bool,
    staging_mode: StagingMode,
}

impl MatchCtx {
    fn from_plan(config: &Config, plan: &Plan, staging_mode: StagingMode) -> Self {
        let selected_vids: BTreeSet<String> = plan
            .files
            .iter()
            .flat_map(|f| f.vids.iter().cloned())
            .collect();
        let src_paths: BTreeSet<String> = plan
            .files
            .iter()
            .flat_map(|f| [f.src.clone(), metadata::win(config, &f.src)])
            .collect();
        let mut dir_prefixes = Vec::new();
        if plan.action == "merge-person" {
            if let Ok(Some(inv)) = crate::person_directory::intent(plan) {
                for d in inv.directories {
                    dir_prefixes.push((d.src.clone(), metadata::win(config, &d.src)));
                }
            } else {
                let src = crate::person_directory::roots(config, plan).0;
                let s = src.display().to_string();
                dir_prefixes.push((s.clone(), metadata::win(config, &s)));
            }
        } else if matches!(plan.action.as_str(), "rename-person" | "delete-person") {
            let src = crate::person_directory::roots(config, plan).0;
            let s = src.display().to_string();
            dir_prefixes.push((s.clone(), metadata::win(config, &s)));
        }

        let (source_names, target_names, identity_names) = if plan.action == "merge-person" {
            let src = merge_names(plan, "source_names");
            let tgt = merge_names(plan, "target_names");
            let mut set = BTreeSet::new();
            set.extend(src.iter().cloned());
            set.extend(tgt.iter().cloned());
            (src, tgt, set)
        } else if matches!(plan.action.as_str(), "rename-person" | "delete-person") {
            let names = crate::person_rename::names(plan);
            let set: BTreeSet<String> = names.iter().cloned().collect();
            (names, Vec::new(), set)
        } else {
            (Vec::new(), Vec::new(), BTreeSet::new())
        };

        let thumbs = plan
            .execution
            .as_ref()
            .and_then(|e| e.data["affected_thumbs"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let timestamp = plan
            .execution
            .as_ref()
            .and_then(|e| e.data["timestamp"].as_str())
            .unwrap_or("1970-01-01T00:00:00Z")
            .to_owned();
        let is_person_op = matches!(
            plan.action.as_str(),
            "rename-person" | "merge-person" | "delete-person"
        );
        Self {
            selected_vids,
            src_paths,
            dir_prefixes,
            identity_names,
            source_names,
            target_names,
            thumbs,
            timestamp,
            is_person_op,
            staging_mode,
        }
    }

    fn related_name(&self, val: &Value) -> bool {
        val.as_str()
            .is_some_and(|s| self.identity_names.contains(s))
    }

    fn is_target_name(&self, val: &Value) -> bool {
        val.as_str()
            .is_some_and(|s| self.target_names.iter().any(|t| t == s))
    }

    fn value_matches(&self, val: &Value) -> bool {
        match val {
            Value::String(s) => {
                self.selected_vids.contains(s)
                    || self.src_paths.contains(s)
                    || (self.is_person_op
                        && (self.identity_names.contains(s)
                            || self
                                .identity_names
                                .iter()
                                .any(|n| s == &format!("/persons/{}", encode_query(n)))))
                    || self.dir_prefixes.iter().any(|(p, w)| {
                        s == p
                            || s.starts_with(&format!("{p}/"))
                            || s == w
                            || s.starts_with(&format!("{w}\\"))
                    })
            }
            Value::Array(items) => items.iter().any(|item| self.value_matches(item)),
            Value::Object(map) => map.values().any(|v| self.value_matches(v)),
            _ => false,
        }
    }

    fn invalid_thumb(&self, ident: &Value) -> bool {
        let thumb = ident.get("rep_thumb").and_then(Value::as_str).unwrap_or("");
        !thumb.is_empty()
            && self
                .thumbs
                .iter()
                .any(|raw| thumb == raw || thumb == format!("/thumb?p={}", encode_query(raw)))
    }
}

fn selected(plan: &Plan, id: &str) -> bool {
    plan.files.iter().any(|f| f.vids.iter().any(|v| v == id))
}
fn owner_transform(value: &Value, plan: &Plan) -> Value {
    match value {
        Value::Array(rows) => Value::Array(rows.iter().map(|v| owner_transform(v, plan)).collect()),
        Value::Object(fields) => {
            let is_selected = value["vid"].as_str().is_some_and(|id| selected(plan, id));
            Value::Object(
                fields
                    .iter()
                    .map(|(key, v)| {
                        let next = if is_selected
                            && ["name", "creator"].contains(&key.as_str())
                            && v == &plan.person
                            && plan.action == "move-files"
                        {
                            json!(plan.target_person)
                        } else {
                            owner_transform(v, plan)
                        };
                        (key.clone(), next)
                    })
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}
fn action_transform(config: &Config, value: &Value, plan: &Plan) -> Value {
    let base = metadata::transform(config, value, plan);
    match plan.action.as_str() {
        "merge-person" => crate::person_merge_metadata::transform(&base, plan),
        "rename-person" => crate::person_rename::transform(&base, plan),
        "delete-person" => crate::person_delete::transform(&base, plan),
        _ => owner_transform(&base, plan),
    }
}
fn encode_query(s: &str) -> String {
    s.bytes()
        .map(|c| {
            if c.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&c) {
                (c as char).to_string()
            } else {
                format!("%{c:02X}")
            }
        })
        .collect()
}
fn selected_rows(
    config: &Config,
    connection: &rusqlite::Connection,
    table: &str,
    plan: &Plan,
) -> Result<Vec<Value>> {
    if ["rename-person", "merge-person", "delete-person"].contains(&plan.action.as_str()) {
        let rows = crate::delta::local_identity(
            connection,
            if table == "videos" {
                db::Table::Videos
            } else {
                db::Table::Tasks
            },
            &plan
                .files
                .iter()
                .flat_map(|f| f.vids.clone())
                .collect::<Vec<_>>(),
            &plan
                .files
                .iter()
                .flat_map(|f| {
                    [
                        f.src.clone(),
                        f.dst.clone(),
                        metadata::win(config, &f.src),
                        metadata::win(config, &f.dst),
                    ]
                })
                .collect::<Vec<_>>(),
            &identity_prefixes(config, plan),
            &crate::person_rename::names(plan),
        )?;
        let (_, target) = crate::person_directory::roots(config, plan);
        let target = target.display().to_string();
        let prefixes = [
            format!("{target}/"),
            format!("{}\\", metadata::win(config, &target)),
        ];
        if plan.action == "rename-person"
            && rows.iter().any(|r| {
                r["path"]
                    .as_str()
                    .is_some_and(|p| prefixes.iter().any(|prefix| p.starts_with(prefix)))
            })
        {
            return Err(crate::model::Error::conflict(
                "目标人物目录已有视频或处理任务索引，请先核对",
            ));
        }
        return Ok(rows);
    }
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for file in &plan.files {
        ids.extend(file.vids.iter().cloned());
        paths.insert(file.src.clone());
        paths.insert(metadata::win(config, &file.src));
        targets.insert(file.dst.clone());
        targets.insert(metadata::win(config, &file.dst));
    }
    paths.extend(targets.iter().cloned());
    let placeholders = |n| std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT * FROM {table} WHERE vid IN ({}) OR path IN ({}) ORDER BY vid",
        placeholders(ids.len()),
        placeholders(paths.len())
    );
    let rows = db::rows(
        connection,
        &sql,
        rusqlite::params_from_iter(ids.iter().chain(&paths)),
    )?;
    if rows.iter().any(|r| {
        r["path"].as_str().is_some_and(|p| targets.contains(p))
            && !r["vid"].as_str().is_some_and(|id| ids.contains(id))
    }) {
        return Err(crate::model::Error::conflict(
            "目标路径已有其他视频或处理任务索引，请先核对",
        ));
    }
    Ok(rows)
}
fn delta(
    config: &Config,
    plan: &Plan,
    table: db::Table,
    before: Vec<Value>,
    after: Vec<Value>,
) -> db::Delta {
    let scope = before
        .iter()
        .chain(&after)
        .map(|r| r["vid"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| json!({"vid":id}))
        .collect();
    let vids = plan
        .files
        .iter()
        .flat_map(|f| f.vids.iter().cloned())
        .chain(
            before
                .iter()
                .chain(&after)
                .filter_map(|r| r["vid"].as_str().map(str::to_owned)),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let paths = plan
        .files
        .iter()
        .flat_map(|f| {
            [
                f.src.clone(),
                f.dst.clone(),
                metadata::win(config, &f.src),
                metadata::win(config, &f.dst),
            ]
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let guard =
        if ["rename-person", "merge-person", "delete-person"].contains(&plan.action.as_str()) {
            db::Guard::LocalIdentity {
                table,
                vids,
                paths,
                prefixes: identity_prefixes(config, plan),
                names: crate::person_rename::names(plan),
                before: before.clone(),
                after: after.clone(),
            }
        } else {
            db::Guard::LocalFiles {
                table,
                vids,
                paths,
                before: before.clone(),
                after: after.clone(),
            }
        };
    db::Delta {
        tables: vec![db::TableDelta {
            table,
            key_columns: vec!["vid".into()],
            scope,
            before,
            after,
        }],
        guards: vec![guard],
    }
}
pub fn snapshot(config: &Config, plan: &Plan) -> Result<Snapshot> {
    snapshot_with_staging(config, plan, StagingMode::None)
}

pub(crate) fn snapshot_with_staging(
    config: &Config,
    plan: &Plan,
    staging_mode: StagingMode,
) -> Result<Snapshot> {
    let store = JsonRecordStore::new(config.clone());
    let ctx = MatchCtx::from_plan(config, plan, staging_mode);
    let mut deltas = DeltaMap::default();

    collect_people_deleted(&store, plan, &ctx, &mut deltas)?;
    collect_person_renames(&store, plan, &ctx, &mut deltas)?;
    collect_template_overrides(config, &store, plan, &ctx, &mut deltas)?;
    collect_people_manual(config, &store, plan, &ctx, &mut deltas)?;
    collect_watermark_mappings(config, &store, plan, &ctx, &mut deltas)?;
    collect_video_path_overrides(config, &store, plan, &mut deltas)?;
    collect_archive_history(config, &store, plan, &ctx, &mut deltas)?;
    collect_integration_queue(config, &store, plan, &ctx, &mut deltas)?;
    collect_claims_detail(config, &store, plan, &ctx, &mut deltas)?;
    collect_person_rejections(config, &store, plan, &ctx, &mut deltas)?;
    collect_clusters(config, &store, plan, &ctx, &mut deltas)?;
    collect_report(config, &store, plan, &ctx, &mut deltas)?;
    collect_external_links(&store, DocId::ManualLinks, plan, &ctx, &mut deltas)?;
    collect_external_links(&store, DocId::ReviewedLinks, plan, &ctx, &mut deltas)?;

    let record_deltas = deltas.into_vec();
    if serde_json::to_vec(&record_deltas)?.len() > 64 * 1024 * 1024 {
        return Err(crate::model::Error::new(
            413,
            "snapshot_limit",
            "操作元数据快照超过 64 MiB 安全限制",
        ));
    }
    let (faces_delta, jobs_delta) = db_deltas(config, plan)?;
    Ok(Snapshot {
        record_deltas,
        artifact_documents: vec![],
        faces_delta,
        jobs_delta,
    })
}

fn collect_people_deleted(
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let doc = store.load_doc_opt(DocId::PeopleDeleted)?;
    let obj = doc.as_ref().and_then(Value::as_object);
    if plan.action == "delete-person" {
        for name in &ctx.identity_names {
            let before = obj.and_then(|m| m.get(name)).cloned();
            deltas.set(
                DocId::PeopleDeleted,
                RecordKey::Person(PersonKey::creator(name)),
                before,
                Some(json!({"operation": plan.id})),
            );
        }
    } else if ctx.staging_mode == StagingMode::StageRestore && !plan.target_person.is_empty()
        && let Some(before) = obj.and_then(|m| m.get(&plan.target_person)).cloned()
    {
        deltas.set(
            DocId::PeopleDeleted,
            RecordKey::Person(PersonKey::creator(&plan.target_person)),
            Some(before),
            None,
        );
    }
    Ok(())
}

fn collect_person_renames(
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    if !matches!(plan.action.as_str(), "rename-person" | "merge-person") {
        return Ok(());
    }
    let doc = store.load_doc_opt(DocId::PersonRenames)?;
    let obj = doc.as_ref().and_then(Value::as_object);
    if plan.action == "rename-person" {
        if let Some(map) = obj {
            for (alias, dst) in map {
                if alias == &plan.target_person {
                    deltas.set(
                        DocId::PersonRenames,
                        RecordKey::Person(PersonKey::creator(alias)),
                        Some(dst.clone()),
                        None,
                    );
                } else if dst.as_str() == Some(plan.person.as_str()) {
                    deltas.set(
                        DocId::PersonRenames,
                        RecordKey::Person(PersonKey::creator(alias)),
                        Some(dst.clone()),
                        Some(json!(plan.target_person)),
                    );
                }
            }
        }
        if plan.person != plan.target_person {
            deltas.set(
                DocId::PersonRenames,
                RecordKey::Person(PersonKey::creator(&plan.person)),
                obj.and_then(|m| m.get(&plan.person)).cloned(),
                Some(json!(plan.target_person)),
            );
        }
        return Ok(());
    }
    for name in &ctx.identity_names {
        let before = obj.and_then(|m| m.get(name)).cloned();
        let after = if name == &plan.target_person {
            None
        } else {
            Some(json!(plan.target_person))
        };
        deltas.set(
            DocId::PersonRenames,
            RecordKey::Person(PersonKey::creator(name)),
            before,
            after,
        );
    }
    Ok(())
}

fn collect_template_overrides(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::TemplateOverrides)? else {
        return Ok(());
    };
    let Some(obj) = doc.as_object() else {
        return Ok(());
    };
    if plan.action == "rename-person" {
        let mut sources = crate::person_rename::names(plan);
        sources.sort_by_key(|n| n == &plan.person);
        let mut chosen: Option<Value> = None;
        for source in &sources {
            if let Some(val) = obj.get(source) {
                chosen = Some(action_transform(config, val, plan));
                deltas.set(
                    DocId::TemplateOverrides,
                    RecordKey::Person(PersonKey::creator(source)),
                    Some(val.clone()),
                    None,
                );
            }
        }
        if let Some(val) = chosen {
            deltas.set(
                DocId::TemplateOverrides,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                obj.get(&plan.target_person).cloned(),
                Some(val),
            );
        }
        for (k, val) in obj {
            if ctx.identity_names.contains(k) || k == &plan.target_person {
                continue;
            }
            if ctx.value_matches(val) {
                let next = action_transform(config, val, plan);
                deltas.set(
                    DocId::TemplateOverrides,
                    RecordKey::Person(PersonKey::creator(k)),
                    Some(val.clone()),
                    Some(next),
                );
            }
        }
        return Ok(());
    }
    if plan.action == "merge-person" {
        let chosen = obj
            .get(&plan.target_person)
            .cloned()
            .or_else(|| {
                ctx.target_names
                    .iter()
                    .find_map(|n| obj.get(n).map(|v| action_transform(config, v, plan)))
            })
            .or_else(|| {
                obj.get(&plan.person)
                    .map(|v| action_transform(config, v, plan))
            })
            .or_else(|| {
                ctx.source_names
                    .iter()
                    .find_map(|n| obj.get(n).map(|v| action_transform(config, v, plan)))
            });
        for name in &ctx.identity_names {
            if let Some(before) = obj.get(name) {
                let after = if name == &plan.target_person {
                    chosen.clone()
                } else {
                    None
                };
                deltas.set(
                    DocId::TemplateOverrides,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(before.clone()),
                    after,
                );
            }
        }
        if !obj.contains_key(&plan.target_person)
            && let Some(val) = chosen
        {
            deltas.set(
                DocId::TemplateOverrides,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                None,
                Some(val),
            );
        }
        for (k, val) in obj {
            if ctx.identity_names.contains(k) || k == &plan.target_person {
                continue;
            }
            if ctx.value_matches(val) {
                let next = action_transform(config, val, plan);
                deltas.set(
                    DocId::TemplateOverrides,
                    RecordKey::Person(PersonKey::creator(k)),
                    Some(val.clone()),
                    Some(next),
                );
            }
        }
        return Ok(());
    }
    for (k, val) in obj {
        if plan.action == "delete-person" && ctx.identity_names.contains(k) {
            deltas.set(
                DocId::TemplateOverrides,
                RecordKey::Person(PersonKey::creator(k)),
                Some(val.clone()),
                None,
            );
        } else if ctx.value_matches(val) {
            let next = action_transform(config, val, plan);
            deltas.set(
                DocId::TemplateOverrides,
                RecordKey::Person(PersonKey::creator(k)),
                Some(val.clone()),
                Some(next),
            );
        }
    }
    Ok(())
}

fn collect_people_manual(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let doc = store.load_doc_opt(DocId::PeopleManual)?;
    let arr = doc.as_ref().and_then(Value::as_array);
    if plan.action == "move-files" {
        for row in arr.into_iter().flatten() {
            if let Some(name) = row.get("name").and_then(Value::as_str)
                && ctx.value_matches(row)
            {
                let next = action_transform(config, row, plan);
                if next != *row {
                    deltas.set(
                        DocId::PeopleManual,
                        RecordKey::Person(PersonKey::creator(name)),
                        Some(row.clone()),
                        Some(next),
                    );
                }
            }
        }
        let has_target = arr.is_some_and(|rows| {
            rows.iter()
                .any(|r| r.get("name").and_then(Value::as_str) == Some(plan.target_person.as_str()))
        });
        if !has_target {
            deltas.set(
                DocId::PeopleManual,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                None,
                Some(json!({
                    "name": plan.target_person,
                    "created_at": ctx.timestamp,
                    "last_used_at": ctx.timestamp,
                    "rep_thumb": null
                })),
            );
        }
        return Ok(());
    }
    if plan.action == "delete-person" {
        for row in arr.into_iter().flatten() {
            if ctx.related_name(&row["name"])
                && let Some(name) = row.get("name").and_then(Value::as_str)
            {
                deltas.set(
                    DocId::PeopleManual,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(row.clone()),
                    None,
                );
            }
        }
        return Ok(());
    }
    if plan.action == "rename-person" {
        let mut chosen: Option<Value> = None;
        let mut target_before: Option<Value> = None;
        for row in arr.into_iter().flatten() {
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name == plan.target_person {
                target_before = Some(row.clone());
            }
            if ctx.identity_names.contains(name) {
                deltas.set(
                    DocId::PeopleManual,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(row.clone()),
                    None,
                );
                if name == plan.person || chosen.is_none() {
                    chosen = Some(action_transform(config, row, plan));
                }
            } else if ctx.value_matches(row) {
                let next = action_transform(config, row, plan);
                deltas.set(
                    DocId::PeopleManual,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(row.clone()),
                    Some(next),
                );
            }
        }
        if let Some(next) = chosen {
            deltas.set(
                DocId::PeopleManual,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                target_before,
                Some(next),
            );
        }
        return Ok(());
    }
    if plan.action == "merge-person" {
        let rows = arr.map(|a| a.as_slice()).unwrap_or(&[]);
        let mut target_before: Option<Value> = None;
        let mut preferred: Option<Value> = None;
        let mut target_alias: Option<Value> = None;
        let mut source_row: Option<Value> = None;
        for row in rows {
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            if ctx.identity_names.contains(name) {
                let transformed = action_transform(config, row, plan);
                if name == plan.target_person {
                    target_before = Some(row.clone());
                    preferred = Some(transformed);
                } else {
                    deltas.set(
                        DocId::PeopleManual,
                        RecordKey::Person(PersonKey::creator(name)),
                        Some(row.clone()),
                        None,
                    );
                    if ctx.is_target_name(&row["name"]) && target_alias.is_none() {
                        target_alias = Some(transformed);
                    } else if source_row.is_none() {
                        source_row = Some(transformed);
                    }
                }
            } else if ctx.value_matches(row) {
                let next = action_transform(config, row, plan);
                deltas.set(
                    DocId::PeopleManual,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(row.clone()),
                    Some(next),
                );
            }
        }
        let mut chosen = preferred
            .or(target_alias)
            .or(source_row)
            .unwrap_or_else(|| json!({"created_at": ctx.timestamp, "rep_thumb": null}));
        chosen["name"] = json!(plan.target_person);
        chosen["last_used_at"] = json!(ctx.timestamp);
        deltas.set(
            DocId::PeopleManual,
            RecordKey::Person(PersonKey::creator(&plan.target_person)),
            target_before,
            Some(chosen),
        );
        return Ok(());
    }
    for row in arr.into_iter().flatten() {
        if let Some(name) = row.get("name").and_then(Value::as_str)
            && ctx.value_matches(row)
        {
            let next = action_transform(config, row, plan);
            if next != *row {
                deltas.set(
                    DocId::PeopleManual,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(row.clone()),
                    Some(next),
                );
            }
        }
    }
    Ok(())
}

fn collect_watermark_mappings(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::WatermarkMappings)? else {
        return Ok(());
    };
    let Some(obj) = doc.as_object() else {
        return Ok(());
    };
    for (handle, entry) in obj {
        let is_channel = entry.get("kind").and_then(Value::as_str) == Some("channel");
        let name_hit =
            ctx.is_person_op && !is_channel && (ctx.related_name(&entry["name"]) || ctx.related_name(&entry["creator"]));
        if plan.action == "delete-person" && name_hit {
            deltas.set(
                DocId::WatermarkMappings,
                RecordKey::WatermarkHandle(handle.clone()),
                Some(entry.clone()),
                None,
            );
            continue;
        }
        if name_hit || ctx.value_matches(entry) {
            let next = action_transform(config, entry, plan);
            deltas.set(
                DocId::WatermarkMappings,
                RecordKey::WatermarkHandle(handle.clone()),
                Some(entry.clone()),
                Some(next),
            );
        }
    }
    Ok(())
}

fn collect_video_path_overrides(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let doc = store.load_doc_opt(DocId::VideoPathOverrides)?;
    let obj = doc.as_ref().and_then(Value::as_object);
    if let Some(map) = obj {
        for (vid, val) in map {
            if let Some(s) = val.as_str() {
                let mapped_path = metadata::mapped(config, s, plan);
                if mapped_path != s {
                    deltas.set(
                        DocId::VideoPathOverrides,
                        RecordKey::Vid(vid.clone()),
                        Some(val.clone()),
                        Some(json!(mapped_path)),
                    );
                }
            }
        }
    }
    for file in &plan.files {
        for vid in &file.vids {
            let before = obj.and_then(|m| m.get(vid)).cloned();
            deltas.set(
                DocId::VideoPathOverrides,
                RecordKey::Vid(vid.clone()),
                before,
                Some(json!(file.dst)),
            );
        }
    }
    Ok(())
}

fn collect_archive_history(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::ArchiveHistory)? else {
        return Ok(());
    };
    let Some(arr) = doc.as_array() else {
        return Ok(());
    };
    for row in arr {
        let Some(vid) = row.get("vid").and_then(Value::as_str) else {
            continue;
        };
        if !ctx.selected_vids.contains(vid) && !ctx.value_matches(row) {
            continue;
        }
        let mut next = if plan.action == "delete-person" {
            metadata::transform(config, row, plan)
        } else {
            action_transform(config, row, plan)
        };
        if next["undone"] != true && ctx.selected_vids.contains(vid) {
            next["last_file_operation"] = json!(plan.id);
            match ctx.staging_mode {
                StagingMode::StageDelete => {
                    next["file_state"] = json!("staged");
                }
                StagingMode::StageRestore => {
                    next["file_state"] = json!("restored");
                }
                StagingMode::None => {}
            }
        }
        if next != *row {
            deltas.set(
                DocId::ArchiveHistory,
                RecordKey::ArchiveEntry {
                    vid: vid.to_owned(),
                    op_id: extract_archive_op_id(row),
                },
                Some(row.clone()),
                Some(next),
            );
        }
    }
    Ok(())
}

fn collect_integration_queue(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::IntegrationQueue)? else {
        return Ok(());
    };
    let Some(arr) = doc.as_array() else {
        return Ok(());
    };
    // A legacy queue may contain both sides of the same merge. Fence the
    // complete VID group so recovery can restore both original decisions.
    let mut grouped = BTreeMap::<&str, Vec<&Value>>::new();
    for row in arr {
        if let Some(vid) = row["vid"].as_str() {
            grouped.entry(vid).or_default().push(row);
        }
    }
    for (vid, rows) in grouped {
        if rows.len() > 1 {
            let mut next = Vec::new();
            let mut source = None;
            let mut target = None;
            for row in &rows {
                let creator = &row["creator"];
                if is_channel_row(row) || !ctx.related_name(creator) {
                    next.push((*row).clone());
                } else if plan.action == "merge-person" {
                    if ctx.is_target_name(creator) {
                        if target.replace(*row).is_some() {
                            return Err(crate::model::Error::conflict(format!("待归档视频 {vid} 有多个目标决定")));
                        }
                    } else if source.replace(*row).is_some() {
                        return Err(crate::model::Error::conflict(format!("待归档视频 {vid} 有多个来源决定")));
                    }
                } else if plan.action != "delete-person" {
                    return Err(crate::model::Error::conflict(format!("待归档视频 {vid} 有多个归名决定")));
                }
            }
            if plan.action == "merge-person" {
                if source.is_none() {
                    continue;
                }
                let winner = target.filter(|_| next.is_empty()).ok_or_else(|| {
                    crate::model::Error::conflict(format!("待归档视频 {vid} 的归名决定不属于本次合并"))
                })?;
                next.push(action_transform(config, winner, plan));
            }
            deltas.set(DocId::IntegrationQueue, RecordKey::QueueRows(vid.to_owned()),
                Some(json!(rows)), Some(json!(next)));
            continue;
        }
        let row = rows[0];
        let is_selected = ctx.selected_vids.contains(vid);
        let creator_hit = ctx.is_person_op && !is_channel_row(row) && ctx.related_name(&row["creator"]);
        if (plan.action == "delete-person" && creator_hit)
            || (ctx.staging_mode == StagingMode::StageDelete && is_selected)
        {
            deltas.set(
                DocId::IntegrationQueue,
                RecordKey::Vid(vid.to_owned()),
                Some(row.clone()),
                None,
            );
            continue;
        }
        if is_selected || creator_hit || ctx.value_matches(row) {
            let next = action_transform(config, row, plan);
            deltas.set(
                DocId::IntegrationQueue,
                RecordKey::Vid(vid.to_owned()),
                Some(row.clone()),
                Some(next),
            );
        }
    }
    Ok(())
}

fn claims_record_key(row: &Value, vid: &str) -> RecordKey {
    match row.get("name").and_then(Value::as_str) {
        Some(person) => RecordKey::PersonVid {
            person: person.to_owned(),
            vid: vid.to_owned(),
        },
        None => RecordKey::Vid(vid.to_owned()),
    }
}

fn collect_claims_detail(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::ClaimsDetail)? else {
        return Ok(());
    };
    let Some(arr) = doc.as_array() else {
        return Ok(());
    };
    if plan.action == "merge-person" {
        let mut order: Vec<usize> = (0..arr.len()).collect();
        order.sort_by_key(|&i| ctx.is_target_name(&arr[i]["name"]));
        let mut target_before_by_vid = BTreeMap::<String, Value>::new();
        let mut winner_by_vid = BTreeMap::<String, Value>::new();
        for idx in order {
            let row = &arr[idx];
            let Some(vid) = row.get("vid").and_then(Value::as_str) else {
                continue;
            };
            if ctx.related_name(&row["name"]) {
                let next = action_transform(config, row, plan);
                let old_name = row["name"].as_str().unwrap_or("");
                if old_name == plan.target_person {
                    target_before_by_vid.insert(vid.to_owned(), row.clone());
                } else {
                    deltas.set(
                        DocId::ClaimsDetail,
                        claims_record_key(row, vid),
                        Some(row.clone()),
                        None,
                    );
                }
                let keep_existing = winner_by_vid.get(vid).is_some_and(|existing| {
                    existing["s"].as_f64().unwrap_or(0.) > next["s"].as_f64().unwrap_or(0.)
                });
                if !keep_existing {
                    winner_by_vid.insert(vid.to_owned(), next);
                }
            } else if ctx.value_matches(row) {
                let next = action_transform(config, row, plan);
                if next != *row {
                    let old_key = claims_record_key(row, vid);
                    let new_key = claims_record_key(&next, vid);
                    if old_key == new_key {
                        deltas.set(DocId::ClaimsDetail, old_key, Some(row.clone()), Some(next));
                    } else {
                        deltas.set(DocId::ClaimsDetail, old_key, Some(row.clone()), None);
                        deltas.set(DocId::ClaimsDetail, new_key, None, Some(next));
                    }
                }
            }
        }
        for (vid, winner) in winner_by_vid {
            let before = target_before_by_vid.remove(&vid);
            deltas.set(
                DocId::ClaimsDetail,
                RecordKey::PersonVid {
                    person: plan.target_person.clone(),
                    vid,
                },
                before,
                Some(winner),
            );
        }
        return Ok(());
    }

    let mut existing_by_key = BTreeMap::<RecordKey, Value>::new();
    for row in arr {
        if let Some(vid) = row.get("vid").and_then(Value::as_str) {
            existing_by_key.insert(claims_record_key(row, vid), row.clone());
        }
    }
    for row in arr {
        let Some(vid) = row.get("vid").and_then(Value::as_str) else {
            continue;
        };
        let is_selected = ctx.selected_vids.contains(vid);
        let name_hit = ctx.is_person_op && ctx.related_name(&row["name"]);
        if (plan.action == "delete-person" && name_hit)
            || (ctx.staging_mode == StagingMode::StageDelete && is_selected)
        {
            deltas.set(
                DocId::ClaimsDetail,
                claims_record_key(row, vid),
                Some(row.clone()),
                None,
            );
            continue;
        }
        if is_selected || name_hit || ctx.value_matches(row) {
            let next = action_transform(config, row, plan);
            if next == *row {
                continue;
            }
            let old_key = claims_record_key(row, vid);
            let new_key = claims_record_key(&next, vid);
            if old_key == new_key {
                deltas.set(DocId::ClaimsDetail, old_key, Some(row.clone()), Some(next));
            } else {
                let target_before = existing_by_key.get(&new_key).cloned();
                deltas.set(DocId::ClaimsDetail, old_key, Some(row.clone()), None);
                deltas.set(DocId::ClaimsDetail, new_key, target_before, Some(next));
            }
        }
    }
    Ok(())
}

fn rejection_identity(raw: &str, row: &Value) -> Option<[String; 2]> {
    serde_json::from_str(raw).ok().or_else(|| Some([
        row["name"].as_str().or_else(|| row["creator"].as_str())?.to_owned(),
        row["vid"].as_str()?.to_owned(),
    ]))
}

fn rejection_key(raw: &str, person: &str, vid: &str) -> RecordKey {
    if raw == person_rejection_map_key(person, vid) {
        RecordKey::PersonVid { person: person.to_owned(), vid: vid.to_owned() }
    } else {
        RecordKey::LegacyRejection(raw.to_owned())
    }
}

fn collect_person_rejections(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::PersonRejections)? else {
        return Ok(());
    };
    let Some(obj) = doc.as_object() else {
        return Ok(());
    };
    if plan.action == "merge-person" {
        let mut entries: Vec<(&String, &Value, String, String)> = Vec::new();
        for (raw_key, val) in obj {
            if let Some([person, vid]) = rejection_identity(raw_key, val) {
                entries.push((raw_key, val, person, vid));
            }
        }
        entries.sort_by_key(|(_, val, key_person, _)| {
            ctx.is_target_name(&val["name"]) || ctx.is_target_name(&json!(key_person))
        });
        let mut target_before_by_vid = BTreeMap::<String, Value>::new();
        let mut winner_by_vid = BTreeMap::<String, Value>::new();
        for (raw_key, val, key_person, vid) in entries {
            let related = ctx.identity_names.contains(&key_person) || ctx.related_name(&val["name"]);
            if related {
                let next = action_transform(config, val, plan);
                if raw_key == &person_rejection_map_key(&plan.target_person, &vid) {
                    target_before_by_vid.insert(vid.clone(), val.clone());
                } else {
                    deltas.set(
                        DocId::PersonRejections,
                        rejection_key(raw_key, &key_person, &vid),
                        Some(val.clone()),
                        None,
                    );
                }
                winner_by_vid.insert(vid, next);
            } else if ctx.value_matches(val) {
                let next = action_transform(config, val, plan);
                if next != *val {
                    let new_person = next["name"]
                        .as_str()
                        .unwrap_or(key_person.as_str())
                        .to_owned();
                    let old_key = rejection_key(raw_key, &key_person, &vid);
                    let new_key = RecordKey::PersonVid {
                        person: new_person.clone(),
                        vid: vid.clone(),
                    };
                    if old_key == new_key {
                        deltas.set(DocId::PersonRejections, old_key, Some(val.clone()), Some(next));
                    } else {
                        let target_before = obj.get(&person_rejection_map_key(&new_person, &vid)).cloned();
                        deltas.set(DocId::PersonRejections, old_key, Some(val.clone()), None);
                        deltas.set(DocId::PersonRejections, new_key, target_before, Some(next));
                    }
                }
            }
        }
        for (vid, winner) in winner_by_vid {
            let before = target_before_by_vid
                .remove(&vid)
                .or_else(|| obj.get(&person_rejection_map_key(&plan.target_person, &vid)).cloned());
            deltas.set(
                DocId::PersonRejections,
                RecordKey::PersonVid {
                    person: plan.target_person.clone(),
                    vid,
                },
                before,
                Some(winner),
            );
        }
        return Ok(());
    }

    for (raw_key, val) in obj {
        let Some(pair) = rejection_identity(raw_key, val) else {
            continue;
        };
        let (key_person, vid) = (&pair[0], &pair[1]);
        let name_hit = ctx.is_person_op
            && (ctx.identity_names.contains(key_person)
                || ctx.related_name(&val["name"])
                || ctx.related_name(&val["creator"]));
        if plan.action == "delete-person" && name_hit {
            deltas.set(
                DocId::PersonRejections,
                rejection_key(raw_key, key_person, vid),
                Some(val.clone()),
                None,
            );
            continue;
        }
        if name_hit || ctx.value_matches(val) {
            let next = action_transform(config, val, plan);
            let new_person = next["name"]
                .as_str()
                .unwrap_or(key_person.as_str())
                .to_owned();
            if new_person == *key_person {
                if next != *val {
                    deltas.set(
                        DocId::PersonRejections,
                        rejection_key(raw_key, key_person, vid),
                        Some(val.clone()),
                        Some(next),
                    );
                }
            } else {
                let target_before = obj.get(&person_rejection_map_key(&new_person, vid)).cloned();
                deltas.set(
                    DocId::PersonRejections,
                    rejection_key(raw_key, key_person, vid),
                    Some(val.clone()),
                    None,
                );
                deltas.set(
                    DocId::PersonRejections,
                    RecordKey::PersonVid {
                        person: new_person,
                        vid: vid.clone(),
                    },
                    target_before,
                    Some(next),
                );
            }
        }
    }
    Ok(())
}

fn collect_clusters(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::Clusters)? else {
        return Ok(());
    };
    let Some(arr) = doc.as_array() else {
        return Ok(());
    };
    for (index, cluster) in arr.iter().enumerate() {
        if !ctx.value_matches(cluster) {
            continue;
        }
        let mut next = action_transform(config, cluster, plan);
        if ctx.staging_mode == StagingMode::StageDelete
            && let Some(vids) = next.get_mut("vids").and_then(Value::as_array_mut)
        {
            vids.retain(|r| {
                !r.get("vid")
                    .and_then(Value::as_str)
                    .is_some_and(|v| ctx.selected_vids.contains(v))
            });
        }
        if next == *cluster {
            continue;
        }
        let Some(cid) = cluster.get("cid").and_then(Value::as_str) else {
            // Legacy clusters have no ID. Compare the entire slot before replacing it.
            deltas.set(DocId::Clusters, RecordKey::LegacyCluster(index), Some(cluster.clone()), Some(next));
            continue;
        };
        if let Some(vid_deltas) = collect_vids_array_deltas(
            cluster,
            &next,
            DocId::Clusters,
            |vid| RecordKey::ClusterVid {
                cid: cid.to_owned(),
                vid: vid.to_owned(),
            },
        ) {
            for d in vid_deltas {
                deltas.set(d.doc, d.key, d.before, d.after);
            }
        } else {
            deltas.set(
                DocId::Clusters,
                RecordKey::ClusterId(cid.to_owned()),
                Some(cluster.clone()),
                Some(next),
            );
        }
    }
    Ok(())
}

fn collect_report(
    config: &Config,
    store: &JsonRecordStore,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    let Some(doc) = store.load_doc_opt(DocId::Report)? else {
        return Ok(());
    };
    let Some(identities) = doc.get("identities").and_then(Value::as_array) else {
        return Ok(());
    };

    if plan.action == "move-files" {
        let mut moved = Vec::<Value>::new();
        let mut target_before: Option<Value> = None;
        let mut target_after: Option<Value> = None;
        for ident in identities {
            let Some(name) = ident.get("name").and_then(Value::as_str) else {
                continue;
            };
            let is_target = name == plan.target_person;
            let invalid = ctx.invalid_thumb(ident);
            let matches = ctx.value_matches(ident);
            if !is_target && !invalid && !matches {
                continue;
            }
            let mut next = if invalid || matches {
                action_transform(config, ident, plan)
            } else {
                ident.clone()
            };
            if is_target {
                target_before = Some(ident.clone());
                if invalid {
                    next["rep_thumb"] = Value::Null;
                    next["tpl_faces"] = json!(0);
                }
                target_after = Some(next);
            } else {
                let vids = next["vids"].as_array().cloned().unwrap_or_default();
                let (removed, retained): (Vec<_>, Vec<_>) = vids.into_iter().partition(|v| {
                    v.get("vid")
                        .and_then(Value::as_str)
                        .is_some_and(|id| ctx.selected_vids.contains(id))
                });
                let removed_any = !removed.is_empty();
                moved.extend(removed);
                if (retained.is_empty() && removed_any) || invalid {
                    next["rep_thumb"] = Value::Null;
                    next["tpl_faces"] = json!(0);
                }
                next["vids"] = json!(retained);
                if next != *ident {
                    if let Some(vd) = collect_vids_array_deltas(ident, &next, DocId::Report, |vid| {
                        RecordKey::PersonVid {
                            person: name.to_owned(),
                            vid: vid.to_owned(),
                        }
                    }) {
                        for d in vd {
                            deltas.set(d.doc, d.key, d.before, d.after);
                        }
                    } else {
                        deltas.set(
                            DocId::Report,
                            RecordKey::Person(PersonKey::creator(name)),
                            Some(ident.clone()),
                            Some(next),
                        );
                    }
                }
            }
        }
        if !moved.is_empty() {
            let mut target_ident = target_after.unwrap_or_else(|| {
                json!({"name": plan.target_person, "vids": [], "tpl_faces": 0})
            });
            let mut vids = target_ident["vids"].as_array().cloned().unwrap_or_default();
            for row in moved {
                if let Some(idx) = vids.iter().position(|v| v["vid"] == row["vid"]) {
                    vids[idx] = row;
                } else {
                    vids.push(row);
                }
            }
            target_ident["vids"] = json!(vids);
            target_after = Some(target_ident);
        }
        if let Some(after) = target_after {
            if let Some(ref orig) = target_before {
                if let Some(vd) = collect_vids_array_deltas(orig, &after, DocId::Report, |vid| {
                    RecordKey::PersonVid {
                        person: plan.target_person.clone(),
                        vid: vid.to_owned(),
                    }
                }) {
                    for d in vd {
                        deltas.set(d.doc, d.key, d.before, d.after);
                    }
                } else if after != *orig {
                    deltas.set(
                        DocId::Report,
                        RecordKey::Person(PersonKey::creator(&plan.target_person)),
                        target_before,
                        Some(after),
                    );
                }
            } else {
                deltas.set(
                    DocId::Report,
                    RecordKey::Person(PersonKey::creator(&plan.target_person)),
                    None,
                    Some(after),
                );
            }
        }
        return Ok(());
    }

    if plan.action == "merge-person" {
        let mut related_orig = Vec::new();
        for ident in identities {
            if ctx.related_name(&ident["name"]) {
                related_orig.push(ident.clone());
            } else if ctx.value_matches(ident) {
                let Some(name) = ident.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let next = action_transform(config, ident, plan);
                if next != *ident {
                    if let Some(vd) = collect_vids_array_deltas(ident, &next, DocId::Report, |vid| {
                        RecordKey::PersonVid {
                            person: name.to_owned(),
                            vid: vid.to_owned(),
                        }
                    }) {
                        for d in vd {
                            deltas.set(d.doc, d.key, d.before, d.after);
                        }
                    } else {
                        deltas.set(
                            DocId::Report,
                            RecordKey::Person(PersonKey::creator(name)),
                            Some(ident.clone()),
                            Some(next),
                        );
                    }
                }
            }
        }
        if !related_orig.is_empty() {
            let related_transformed: Vec<Value> = related_orig
                .iter()
                .map(|r| action_transform(config, r, plan))
                .collect();
            let preferred_idx = related_orig
                .iter()
                .position(|r| r["name"] == plan.target_person)
                .or_else(|| {
                    related_orig
                        .iter()
                        .position(|r| ctx.is_target_name(&r["name"]))
                })
                .unwrap_or(0);
            let combined = combine_report_identity(
                &related_transformed,
                &related_transformed[preferred_idx],
                &ctx.source_names,
                &ctx.target_names,
                &plan.target_person,
            );
            let mut target_before = None;
            for orig in related_orig {
                let old_name = orig["name"].as_str().unwrap_or("");
                if old_name == plan.target_person {
                    target_before = Some(orig);
                } else {
                    deltas.set(
                        DocId::Report,
                        RecordKey::Person(PersonKey::creator(old_name)),
                        Some(orig),
                        None,
                    );
                }
            }
            deltas.set(
                DocId::Report,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                target_before,
                Some(combined),
            );
        }
        return Ok(());
    }

    if plan.action == "rename-person" {
        let mut renamed_target: Option<Value> = None;
        let mut target_before: Option<Value> = None;
        for ident in identities {
            let Some(name) = ident.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name == plan.target_person {
                target_before = Some(ident.clone());
            }
            if ctx.identity_names.contains(name) {
                deltas.set(
                    DocId::Report,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(ident.clone()),
                    None,
                );
                if name == plan.person || renamed_target.is_none() {
                    renamed_target = Some(action_transform(config, ident, plan));
                }
            } else if ctx.value_matches(ident) {
                let next = action_transform(config, ident, plan);
                if next != *ident {
                    if let Some(vd) = collect_vids_array_deltas(ident, &next, DocId::Report, |vid| {
                        RecordKey::PersonVid {
                            person: name.to_owned(),
                            vid: vid.to_owned(),
                        }
                    }) {
                        for d in vd {
                            deltas.set(d.doc, d.key, d.before, d.after);
                        }
                    } else {
                        deltas.set(
                            DocId::Report,
                            RecordKey::Person(PersonKey::creator(name)),
                            Some(ident.clone()),
                            Some(next),
                        );
                    }
                }
            }
        }
        if let Some(next) = renamed_target {
            deltas.set(
                DocId::Report,
                RecordKey::Person(PersonKey::creator(&plan.target_person)),
                target_before,
                Some(next),
            );
        }
        return Ok(());
    }

    // delete-person, delete-files, rename-file, unorganized restore-files
    for ident in identities {
        let Some(name) = ident.get("name").and_then(Value::as_str) else {
            continue;
        };
        if plan.action == "delete-person" && ctx.related_name(&ident["name"]) {
            deltas.set(
                DocId::Report,
                RecordKey::Person(PersonKey::creator(name)),
                Some(ident.clone()),
                None,
            );
            continue;
        }
        let invalid = ctx.invalid_thumb(ident);
        if !invalid && !ctx.value_matches(ident) {
            continue;
        }
        let mut next = action_transform(config, ident, plan);
        if ctx.staging_mode == StagingMode::StageDelete {
            if let Some(vids) = next.get_mut("vids").and_then(Value::as_array_mut) {
                let old = vids.len();
                vids.retain(|r| {
                    !r.get("vid")
                        .and_then(Value::as_str)
                        .is_some_and(|v| ctx.selected_vids.contains(v))
                });
                if (vids.is_empty() && old > 0) || invalid {
                    next["rep_thumb"] = Value::Null;
                    next["tpl_faces"] = json!(0);
                }
            } else if invalid {
                next["rep_thumb"] = Value::Null;
                next["tpl_faces"] = json!(0);
            }
        }
        if next != *ident {
            if let Some(vd) = collect_vids_array_deltas(ident, &next, DocId::Report, |vid| {
                RecordKey::PersonVid {
                    person: name.to_owned(),
                    vid: vid.to_owned(),
                }
            }) {
                for d in vd {
                    deltas.set(d.doc, d.key, d.before, d.after);
                }
            } else {
                deltas.set(
                    DocId::Report,
                    RecordKey::Person(PersonKey::creator(name)),
                    Some(ident.clone()),
                    Some(next),
                );
            }
        }
    }
    Ok(())
}

fn collect_external_links(
    store: &JsonRecordStore,
    doc_id: DocId,
    plan: &Plan,
    ctx: &MatchCtx,
    deltas: &mut DeltaMap,
) -> Result<()> {
    if !matches!(
        plan.action.as_str(),
        "rename-person" | "merge-person" | "delete-person"
    ) {
        return Ok(());
    }
    let Some(doc) = store.load_doc_opt(doc_id)? else {
        return Ok(());
    };
    let Some(links) = doc.get("links").and_then(Value::as_array) else {
        return Ok(());
    };
    let (field, is_nested) = match doc_id {
        DocId::ManualLinks => ("creator", true),
        DocId::ReviewedLinks => ("person", false),
        _ => return Ok(()),
    };
    if plan.action == "delete-person" {
        for link in links {
            if ctx.related_name(&link[field]) && let Some(person) = link[field].as_str() {
                deltas.set(
                    doc_id,
                    RecordKey::PersonAccount {
                        person: person.to_owned(),
                        account_key: crate::record_store::account_record_key(link, is_nested),
                    },
                    Some(link.clone()),
                    None,
                );
            }
        }
        return Ok(());
    }
    if plan.action == "rename-person" {
        let existing_target: BTreeMap<String, Value> = links
            .iter()
            .filter_map(|r| {
                if r[field].as_str() == Some(plan.target_person.as_str()) {
                    extract_account_key(r, is_nested).map(|k| (k.to_owned(), r.clone()))
                } else {
                    None
                }
            })
            .collect();
        for link in links {
            let Some(old_person) = link[field].as_str() else {
                continue;
            };
            if !ctx.identity_names.contains(old_person) {
                continue;
            }
            let Some(account_key) = extract_account_key(link, is_nested) else {
                continue;
            };
            let mut next = link.clone();
            next[field] = json!(plan.target_person);
            deltas.set(
                doc_id,
                RecordKey::PersonAccount {
                    person: old_person.to_owned(),
                    account_key: account_key.to_owned(),
                },
                Some(link.clone()),
                None,
            );
            deltas.set(
                doc_id,
                RecordKey::PersonAccount {
                    person: plan.target_person.clone(),
                    account_key: account_key.to_owned(),
                },
                existing_target.get(account_key).cloned(),
                Some(next),
            );
        }
        return Ok(());
    }
    // merge-person
    let mut order: Vec<usize> = (0..links.len()).collect();
    order.sort_by_key(|&i| ctx.is_target_name(&links[i][field]));
    let mut target_before = BTreeMap::<String, Value>::new();
    let mut winner_by_account = BTreeMap::<String, Value>::new();
    for idx in order {
        let link = &links[idx];
        let Some(old_person) = link[field].as_str() else {
            continue;
        };
        if !ctx.identity_names.contains(old_person) {
            continue;
        }
        let Some(account_key) = extract_account_key(link, is_nested) else {
            continue;
        };
        if old_person == plan.target_person {
            target_before.insert(account_key.to_owned(), link.clone());
        } else {
            deltas.set(
                doc_id,
                RecordKey::PersonAccount {
                    person: old_person.to_owned(),
                    account_key: account_key.to_owned(),
                },
                Some(link.clone()),
                None,
            );
        }
        let mut next = link.clone();
        next[field] = json!(plan.target_person);
        let keep_candidate = field == "person"
            && winner_by_account
                .get(account_key)
                .is_some_and(|prev| prev["confidence"] == "candidate")
            && next["confidence"] == "reference";
        if !keep_candidate {
            winner_by_account.insert(account_key.to_owned(), next);
        }
    }
    for (account_key, winner) in winner_by_account {
        let before = target_before.remove(&account_key);
        deltas.set(
            doc_id,
            RecordKey::PersonAccount {
                person: plan.target_person.clone(),
                account_key,
            },
            before,
            Some(winner),
        );
    }
    Ok(())
}

pub(crate) fn db_deltas(
    config: &Config,
    plan: &Plan,
) -> Result<(Option<db::Delta>, Option<db::Delta>)> {
    let connection = db::open(&config.base.join("faces.db"))?;
    let before = selected_rows(config, &connection, "videos", plan)?;
    let after = before
        .iter()
        .map(|row| {
            let mut next = row.clone();
            if let Some(file) = plan.files.iter().find(|f| {
                f.vids.iter().any(|v| row["vid"] == *v)
                    || row["path"] == f.src
                    || row["path"] == metadata::win(config, &f.src)
            }) {
                next["path"] = json!(file.dst);
                if row.get("name").is_some() {
                    next["name"] =
                        json!(Path::new(&file.dst).file_name().unwrap().to_string_lossy());
                }
                if row.get("collection").is_some() {
                    next["collection"] =
                        json!(Path::new(&file.dst).parent().unwrap().to_string_lossy());
                }
            }
            if ["rename-person", "merge-person", "delete-person"].contains(&plan.action.as_str())
                && next == *row
            {
                next = metadata::transform(config, row, plan);
                if next["path"] != row["path"] {
                    let path = Path::new(next["path"].as_str().unwrap()).to_owned();
                    if row.get("name").is_some() {
                        next["name"] = json!(path.file_name().unwrap().to_string_lossy());
                    }
                    if row.get("collection").is_some() {
                        next["collection"] = json!(path.parent().unwrap().to_string_lossy());
                    }
                }
            }
            next
        })
        .collect();
    let faces_delta = Some(delta(config, plan, db::Table::Videos, before, after));
    let jobs_path = config.base.join("processing/processing.db");
    let jobs_delta = if jobs_path.exists() {
        let before = selected_rows(config, &db::open(&jobs_path)?, "tasks", plan)?;
        let mut after = vec![];
        let timestamp = plan.execution.as_ref().unwrap().data["timestamp"]
            .as_str()
            .unwrap();
        let updated_at: f64 =
            connection.query_row("SELECT unixepoch(?,'subsec')", [timestamp], |r| r.get(0))?;
        for row in &before {
            let mut next = row.clone();
            if let Some(file) = plan.files.iter().find(|f| {
                f.vids.iter().any(|v| row["vid"] == *v)
                    || row["path"] == f.src
                    || row["path"] == metadata::win(config, &f.src)
            }) {
                let stat = fs::metadata(&file.src)?;
                let data: Value = serde_json::from_str(
                    row["data"]
                        .as_str()
                        .ok_or_else(|| crate::model::Error::conflict("任务数据无效"))?,
                )?;
                next["path"] = json!(file.dst);
                next["name"] = json!(Path::new(&file.dst).file_name().unwrap().to_string_lossy());
                next["size"] = json!({"$integer":file.size.to_string()});
                next["mtime_ns"] = json!(files::mtime_ns(&stat));
                next["stage"] = if plan.action == "restore-files" && plan.target_person.is_empty() {
                    json!(if crate::review::number(&row["manual"]).unwrap_or(0) != 0 {
                        "error"
                    } else if data["ready"] == true {
                        "review"
                    } else {
                        "queued"
                    })
                } else {
                    json!("excluded")
                };
                next["updated_at"] = json!(updated_at);
                next["data"] = json!(serde_json::to_string(&owner_transform(
                    &metadata::transform(config, &data, plan),
                    plan
                ))?);
            }
            if ["rename-person", "merge-person", "delete-person"].contains(&plan.action.as_str()) {
                let data: Value = serde_json::from_str(
                    row["data"]
                        .as_str()
                        .ok_or_else(|| crate::model::Error::conflict("任务数据无效"))?,
                )?;
                let transformed = metadata::transform(config, &data, plan);
                let changed = if plan.action == "merge-person" {
                    crate::person_merge_metadata::transform(&transformed, plan)
                } else if plan.action == "delete-person" {
                    crate::person_delete::transform(&transformed, plan)
                } else {
                    crate::person_rename::transform(&transformed, plan)
                };
                next["data"] = json!(serde_json::to_string(&changed)?);
                if next["path"] == row["path"] {
                    next["path"] = json!(metadata::mapped(
                        config,
                        row["path"].as_str().unwrap(),
                        plan
                    ));
                    let path = Path::new(next["path"].as_str().unwrap()).to_owned();
                    next["name"] = json!(path.file_name().unwrap().to_string_lossy());
                    if next["path"] != row["path"] && plan.action == "delete-person" {
                        next["stage"] = json!("excluded");
                    } else if ["face", "text"].contains(&row["stage"].as_str().unwrap_or("")) {
                        next["stage"] = json!("queued");
                    }
                }
                next["updated_at"] = json!(updated_at);
            }
            after.push(next);
        }
        Some(delta(config, plan, db::Table::Tasks, before, after))
    } else {
        None
    };
    Ok((faces_delta, jobs_delta))
}

fn identity_prefixes(config: &Config, plan: &Plan) -> Vec<String> {
    {
        let (source, target) = crate::person_directory::roots(config, plan);
        [source, target]
    }
    .iter()
    .flat_map(|p| {
        [
            format!("{}/", p.display()),
            format!("{}\\", metadata::win(config, &p.display().to_string())),
        ]
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Request, SelectedFile};
    use crate::record_store::MetadataStore as _;
    use rusqlite::{Connection, params};

    #[test]
    fn compact_deltas_under_64kb_preserve_unrelated_records_on_move_and_merge() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-admin-person-meta-test-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(base.join("external-profiles")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Alice")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Bob")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Target")).unwrap();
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

        let alice_file = config.creators().join("Alice/a1.mp4");
        fs::write(&alice_file, b"alice-video-bytes").unwrap();
        let alice_stat = fs::metadata(&alice_file).unwrap();
        let alice_src = alice_file.display().to_string();
        let alice_fp = files::fingerprint(&alice_src, &alice_stat);

        let bob_file = config.creators().join("Bob/b1.mp4");
        fs::write(&bob_file, b"bob-video-bytes").unwrap();

        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                params!["vid-a1", &alice_src, "a1.mp4", "Alice"],
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                params!["vid-b1", bob_file.display().to_string(), "b1.mp4", "Bob"],
            )
            .unwrap();

        // Populate bulky unrelated JSON documents (>100 KB total).
        let mut identities = vec![
            json!({"name": "Alice", "vids": [{"vid": "vid-a1", "path": &alice_src}], "aliases": [], "tpl_faces": 1}),
            json!({"name": "Bob", "vids": [{"vid": "vid-b1", "path": bob_file.display().to_string()}], "aliases": [], "tpl_faces": 1}),
        ];
        let big_vids: Vec<Value> = (0..400)
            .map(|i| json!({"vid": format!("vid-unrel-{i}"), "path": format!("/media/pikpak/creators/Unrelated/v{i}.mp4")}))
            .collect();
        identities.push(json!({"name": "Unrelated-Main", "vids": big_vids, "aliases": ["u-alias"], "tpl_faces": 4}));
        for i in 0..150 {
            identities.push(json!({"name": format!("Extra-{i}"), "vids": [{"vid": format!("vid-ex-{i}")}], "tpl_faces": 0}));
        }
        fs::write(
            base.join("report.json"),
            serde_json::to_string_pretty(&json!({"stats": {}, "identities": identities})).unwrap(),
        )
        .unwrap();

        let mut queue: Vec<Value> = (0..300)
            .map(|i| json!({"vid": format!("vid-q-{i}"), "creator": format!("Creator-{i}"), "at": "2026-12-01T00:00:00Z"}))
            .collect();
        queue.push(json!({"vid": "vid-a1", "creator": "Alice", "path": &alice_src}));
        fs::write(
            base.join("integration-queue.json"),
            serde_json::to_string_pretty(&queue).unwrap(),
        )
        .unwrap();

        let mut overrides = serde_json::Map::new();
        for i in 0..300 {
            overrides.insert(
                format!("vid-ov-{i}"),
                json!(format!("/media/pikpak/creators/Other/v{i}.mp4")),
            );
        }
        fs::write(
            base.join("video-path-overrides.json"),
            serde_json::to_string_pretty(&Value::Object(overrides)).unwrap(),
        )
        .unwrap();

        let move_req = Request {
            id: uuid::Uuid::new_v4().to_string(),
            action: "move-files".into(),
            person: "Alice".into(),
            files: vec![SelectedFile {
                vid: "vid-a1".into(),
                path: alice_src.clone(),
                version: alice_fp,
            }],
            filename: String::new(),
            target_person: Some("Target".into()),
            target_folder: None,
            payload: None,
        };
        let move_plan = crate::person_move::plan(&config, move_req).unwrap();
        let snap_move = snapshot(&config, &move_plan).unwrap();
        let move_bytes = serde_json::to_vec(&snap_move.record_deltas).unwrap().len();
        assert!(
            move_bytes < 16 * 1024,
            "move-files record_deltas unexpectedly large: {move_bytes}"
        );
        let rs = JsonRecordStore::new(config.clone());
        rs.apply_deltas(&move_plan.id, &snap_move.record_deltas)
            .unwrap();

        let queue_after_move: Value = serde_json::from_str(
            &fs::read_to_string(base.join("integration-queue.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(queue_after_move.as_array().unwrap().len(), 301);
        let ov_after: Value = serde_json::from_str(
            &fs::read_to_string(base.join("video-path-overrides.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            ov_after["vid-ov-199"],
            "/media/pikpak/creators/Other/v199.mp4"
        );
        assert_eq!(
            ov_after["vid-a1"],
            config.creators().join("Target/a1.mp4").display().to_string()
        );

        let merge_req = Request {
            id: uuid::Uuid::new_v4().to_string(),
            action: "merge-person".into(),
            person: "Bob".into(),
            files: vec![],
            filename: String::new(),
            target_person: Some("Target".into()),
            target_folder: None,
            payload: None,
        };
        let merge_plan = crate::person_merge::plan(&config, merge_req).unwrap();
        let snap_merge = snapshot(&config, &merge_plan).unwrap();
        let merge_bytes = serde_json::to_vec(&snap_merge.record_deltas).unwrap().len();
        assert!(
            merge_bytes < 16 * 1024,
            "merge-person record_deltas unexpectedly large: {merge_bytes}"
        );
        rs.apply_deltas(&merge_plan.id, &snap_merge.record_deltas)
            .unwrap();

        let report_after: Value =
            serde_json::from_str(&fs::read_to_string(base.join("report.json")).unwrap()).unwrap();
        let report_idents = report_after["identities"].as_array().unwrap();
        assert!(report_idents.iter().any(|i| i["name"] == "Unrelated-Main"));
        assert!(!report_idents.iter().any(|i| i["name"] == "Bob"));
        assert!(report_idents.iter().any(|i| i["name"] == "Target"));
        let _ = fs::remove_dir_all(root);
    }
}
