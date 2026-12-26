//! Shared business metadata: closed commands, native admission and durable document CAS.
use crate::{
    config::Config,
    db,
    engine::Engine,
    files,
    metadata::{self, ArtifactDocument, Snapshot},
    model::{self, AffectedStores, Error, ExecutionIntent, FailurePolicy, Plan, Request, Result},
    native::DomainSnapshot,
    person_registration,
    record_store::{DocId, JsonRecordStore, MetadataStore as _, PersonKey, RecordDelta, RecordKey},
    review,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const BUSINESS: &[(&str, bool)] = &[
    ("person-renames.json", false),
    ("template-overrides.json", false),
    ("watermarks/mappings.json", false),
    ("people-manual.json", true),
    ("people-deleted.json", false),
    ("person-rejections.json", false),
    ("external-profiles/manual-links.json", false),
    ("external-profiles/reviewed-links.json", false),
    ("integration-queue.json", true),
    ("review-decisions.json", false),
    ("archive-history.json", true),
    ("video-path-overrides.json", false),
];
fn bad(message: &str) -> Error {
    Error::new(400, "invalid_request", message)
}
fn changed() -> Error {
    Error::new(
        409,
        "material_changed",
        "相关文件、规则或人工资料已变化，请重新核对",
    )
}
fn outside_scope() -> Error {
    Error::new(409, "outside_media_scope", "视频不在已配置的扫描目录内")
}
fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or_else(|| bad("缺少有效参数"))
}
fn read(config: &Config, name: &str, array: bool) -> Result<Value> {
    Ok(review::read(config, name, if array { json!([]) } else { json!({}) })?.1)
}
fn names(value: &Value) -> Result<Vec<String>> {
    if value.is_null() {
        return Ok(vec![]);
    }
    let rows = value.as_array().ok_or_else(|| bad("范围必须是列表"))?;
    if rows.len() > 5000 {
        return Err(bad("范围过大"));
    }
    rows.iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty() && !s.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(|| bad("范围编号无效"))
        })
        .collect()
}
fn evidence_names(value: &Value) -> Result<Vec<String>> {
    if value.is_null() {
        return Ok(vec![]);
    }
    let rows = value.as_array().ok_or_else(|| bad("范围必须是列表"))?;
    if rows.len() > 5000 {
        return Err(bad("范围过大"));
    }
    rows.iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| bad("范围编号无效"))
        })
        .collect()
}
fn canonical(config: &Config, name: &str) -> Result<String> {
    review::creator(config, &json!(name))
}
fn relevant_using(
    row: &Value,
    people: &BTreeSet<String>,
    vids: &BTreeSet<String>,
    canonical: impl Fn(&str) -> Result<String>,
) -> Result<bool> {
    for key in ["creator", "person", "name"] {
        if let Some(name) = row[key].as_str() {
            match canonical(name) {
                Ok(c) if people.contains(&c) => return Ok(true),
                Ok(_) => {}
                Err(e) if e.status == 400 => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(row["vid"].as_str().is_some_and(|v| vids.contains(v)))
}
fn file_guard(config: &Config, vid: &str) -> Result<Value> {
    let sources = review::sources(config)?;
    file_guard_from(config, vid, &sources)
}
fn file_guard_from(
    config: &Config,
    vid: &str,
    sources: &std::collections::BTreeMap<String, String>,
) -> Result<Value> {
    let scan_dirs = review::read_scan_dirs(config);
    let allowed_roots = review::allowed_scan_roots_for_dirs(config, &scan_dirs);
    let mut dir_cache = BTreeMap::new();
    file_guard_cached(
        config,
        vid,
        sources,
        &scan_dirs,
        &allowed_roots,
        &mut dir_cache,
    )
}
fn finish_regular_file_guard(
    vid: &str,
    path: String,
    stat: fs::Metadata,
    dir_cache: &mut BTreeMap<PathBuf, bool>,
) -> Result<Value> {
    let parent_ok = Path::new(&path).parent().is_some_and(|parent| {
        *dir_cache
            .entry(parent.to_path_buf())
            .or_insert_with(|| fs::canonicalize(parent).ok().as_deref() == Some(parent))
    });
    if !parent_ok {
        return Err(changed());
    }
    Ok(json!({"vid":vid,"path":path,"fingerprint":files::fingerprint(&path,&stat)}))
}
fn file_guard_cached(
    config: &Config,
    vid: &str,
    sources: &std::collections::BTreeMap<String, String>,
    scan_dirs: &[String],
    allowed_roots: &[PathBuf],
    dir_cache: &mut BTreeMap<std::path::PathBuf, bool>,
) -> Result<Value> {
    let Some(path) = review::source_with_scan_dirs(config, vid, sources, scan_dirs) else {
        return Ok(json!({"vid":vid,"missing":true}));
    };
    let p = Path::new(&path);
    if !allowed_roots.iter().any(|r| p.starts_with(r))
        && !p.starts_with(config.creators())
        && !p.starts_with(config.channels())
    {
        return Err(outside_scope());
    }
    match fs::symlink_metadata(p) {
        Ok(stat) if stat.is_file() && !stat.file_type().is_symlink() => {
            finish_regular_file_guard(vid, path, stat, dir_cache)
        }
        Ok(_) => Err(changed()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(json!({"vid":vid,"path":path,"missing":true}))
        }
        Err(e) => Err(e.into()),
    }
}
#[derive(Default)]
struct ReferenceGuards {
    assigned: std::sync::Arc<BTreeSet<String>>,
    embedded: BTreeSet<String>,
    anchored: BTreeSet<String>,
}
fn reference_file_guard_from(
    config: &Config,
    vid: &str,
    sources: &BTreeMap<String, String>,
    scope: &ReferenceGuards,
    scan_dirs: &[String],
    allowed_roots: &[PathBuf],
    dir_cache: &mut BTreeMap<std::path::PathBuf, bool>,
) -> Result<Value> {
    let Some(path) = review::source_with_scan_dirs(config, vid, sources, scan_dirs) else {
        return Ok(json!({"vid":vid,"missing":true}));
    };
    let p = Path::new(&path);
    if !allowed_roots.iter().any(|r| p.starts_with(r))
        && !p.starts_with(config.creators())
        && !p.starts_with(config.channels())
    {
        if !scope.assigned.contains(vid) && !scope.anchored.contains(vid) {
            return Ok(json!({"vid":vid,"path":path,"outside_scope":true}));
        }
        return Err(outside_scope());
    }
    match fs::symlink_metadata(p) {
        Ok(stat) if stat.file_type().is_symlink() => Err(changed()),
        Ok(stat) if !stat.is_file() => {
            if scope.embedded.contains(vid)
                && (scope.assigned.contains(vid)
                    || scope.anchored.contains(vid)
                    || p.starts_with(config.creators()))
            {
                return Err(changed());
            }
            if fs::canonicalize(p)? != p {
                return Err(changed());
            }
            Ok(json!({"vid":vid,"path":path,"non_regular":true}))
        }
        Ok(stat) => finish_regular_file_guard(vid, path, stat, dir_cache),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(json!({"vid":vid,"path":path,"missing":true}))
        }
        Err(e) => Err(e.into()),
    }
}
/// #18 calls this under its admission gate. Analysis ranks, stages and retries excluded.
/// Request-local reader: snapshot batches reuse source indexes and business inputs,
/// while each admission constructs a fresh reader. No process-wide material cache.
type VideoRows = BTreeMap<String, Vec<(usize, Value)>>;

#[derive(Default)]
struct IndexedLinks {
    links: Vec<Value>,
    by_person: BTreeMap<String, Vec<usize>>,
    by_vid: BTreeMap<String, Vec<usize>>,
    always_check: Vec<usize>,
}

#[derive(Default)]
struct IndexedMap {
    entries: Vec<(String, Value)>,
    by_key: BTreeMap<String, usize>,
    by_person: BTreeMap<String, Vec<usize>>,
    by_vid: BTreeMap<String, Vec<usize>>,
    always_check: Vec<usize>,
}

#[derive(Default)]
struct IndexedDecisions {
    approved: Vec<Value>,
    approved_idx: BTreeMap<String, Vec<usize>>,
    rejected: Vec<Value>,
    rejected_idx: BTreeMap<String, Vec<usize>>,
}

fn index_row_people_and_vids(
    idx: usize,
    row: &Value,
    aliases: &Value,
    by_person: &mut BTreeMap<String, Vec<usize>>,
    by_vid: &mut BTreeMap<String, Vec<usize>>,
    always_check: &mut Vec<usize>,
) {
    let mut needs_check = false;
    for key in ["creator", "person", "name"] {
        if let Some(name) = row[key].as_str() {
            match review::creator_with_aliases(&json!(name), aliases) {
                Ok(c) => by_person.entry(c).or_default().push(idx),
                Err(e) if e.status == 400 => {}
                Err(_) => needs_check = true,
            }
        }
    }
    if let Some(vid) = row["vid"].as_str() {
        by_vid.entry(vid.to_owned()).or_default().push(idx);
    }
    if needs_check {
        always_check.push(idx);
    }
}

pub struct MaterialReader {
    sources: BTreeMap<String, String>,
    scan_dirs: Vec<String>,
    allowed_scan_roots: Vec<PathBuf>,
    aliases: Value,
    external_profile_invalid: bool,
    arrays: BTreeMap<&'static str, VideoRows>,
    links: BTreeMap<&'static str, IndexedLinks>,
    maps: BTreeMap<&'static str, IndexedMap>,
    decisions: IndexedDecisions,
    manual: Option<BTreeMap<String, Value>>,
    canonical_cache: std::cell::RefCell<BTreeMap<String, Result<String>>>,
    file_guards: std::cell::RefCell<BTreeMap<String, Result<Value>>>,
    canonical_dirs: std::cell::RefCell<BTreeMap<std::path::PathBuf, bool>>,
}
impl MaterialReader {
    pub fn new(config: &Config) -> Result<Self> {
        Self::new_for_vids(config, None)
    }
    pub fn new_for_vids(config: &Config, only_vids: Option<&BTreeSet<String>>) -> Result<Self> {
        let aliases = read(config, "person-renames.json", false)?;
        let mut external_profile_invalid = false;
        let mut arrays = BTreeMap::new();
        let mut links = BTreeMap::new();
        let mut maps = BTreeMap::new();
        let mut decisions = IndexedDecisions::default();
        for (name, array) in BUSINESS {
            if [
                "person-renames.json",
                "video-path-overrides.json",
                "people-manual.json",
            ]
            .contains(name)
            {
                continue;
            }
            let mut value = read(config, name, *array)?;
            if *array {
                let mut index: BTreeMap<String, Vec<(usize, Value)>> = BTreeMap::new();
                if let Value::Array(rows) = value {
                    for (position, row) in rows.into_iter().enumerate() {
                        if let Some(vid) = row["vid"].as_str() {
                            index
                                .entry(vid.into())
                                .or_default()
                                .push((position, row));
                        }
                    }
                }
                arrays.insert(*name, index);
            } else if name.starts_with("external-profiles/") {
                if !value.as_object().unwrap().is_empty() && !value["links"].is_array() {
                    external_profile_invalid = true;
                }
                let mut indexed = IndexedLinks::default();
                if let Value::Array(rows) = value["links"].take() {
                    for (idx, row) in rows.into_iter().enumerate() {
                        index_row_people_and_vids(
                            idx,
                            &row,
                            &aliases,
                            &mut indexed.by_person,
                            &mut indexed.by_vid,
                            &mut indexed.always_check,
                        );
                        indexed.links.push(row);
                    }
                }
                links.insert(*name, indexed);
            } else if *name == "review-decisions.json" {
                if let Value::Object(mut obj) = value {
                    if let Some(Value::Array(approved)) = obj.remove("approved") {
                        for (idx, v) in approved.into_iter().enumerate() {
                            if let Some(id) = v.as_str() {
                                decisions.approved_idx.entry(id.to_owned()).or_default().push(idx);
                            }
                            decisions.approved.push(v);
                        }
                    }
                    if let Some(Value::Array(rejected)) = obj.remove("rejected") {
                        for (idx, v) in rejected.into_iter().enumerate() {
                            if let Some(id) = v.as_str() {
                                decisions.rejected_idx.entry(id.to_owned()).or_default().push(idx);
                            }
                            decisions.rejected.push(v);
                        }
                    }
                }
            } else if let Value::Object(obj) = std::mem::replace(&mut value, Value::Null) {
                let mut indexed = IndexedMap::default();
                for (idx, (k, v)) in obj.into_iter().enumerate() {
                    if *name == "watermarks/mappings.json" || *name == "person-rejections.json" {
                        index_row_people_and_vids(
                            idx,
                            &v,
                            &aliases,
                            &mut indexed.by_person,
                            &mut indexed.by_vid,
                            &mut indexed.always_check,
                        );
                    } else {
                        match review::creator_with_aliases(&json!(k), &aliases) {
                            Ok(c) => indexed.by_person.entry(c).or_default().push(idx),
                            Err(e) if e.status == 400 => {}
                            Err(_) => indexed.always_check.push(idx),
                        }
                    }
                    indexed.by_key.insert(k.clone(), idx);
                    indexed.entries.push((k, v));
                }
                maps.insert(*name, indexed);
            }
        }
        let path = config.base.join("processing/processing.db");
        let manual = if path.exists() {
            match only_vids {
                Some(filter) if filter.is_empty() => Some(BTreeMap::new()),
                Some(filter) if filter.len() <= 500 => {
                    let conn = db::open_readonly(&path)?;
                    let columns = db::columns(&conn, "tasks")?;
                    let selected: Vec<_> = ["vid", "manual", "deferred", "note"]
                        .into_iter()
                        .filter(|key| columns.iter().any(|c| c == key))
                        .collect();
                    let vid_list: Vec<&str> = filter.iter().map(String::as_str).collect();
                    let mut map = BTreeMap::new();
                    for chunk in vid_list.chunks(250) {
                        let placeholders = std::iter::repeat_n("?", chunk.len())
                            .collect::<Vec<_>>()
                            .join(",");
                        let sql = format!(
                            "SELECT {} FROM tasks WHERE vid IN ({placeholders}) ORDER BY vid",
                            selected.join(",")
                        );
                        for row in db::rows(
                            &conn,
                            &sql,
                            rusqlite::params_from_iter(chunk.iter().copied()),
                        )? {
                            if let Some(vid) = row["vid"].as_str().map(str::to_owned) {
                                map.insert(vid, row);
                            }
                        }
                    }
                    Some(map)
                }
                _ => {
                    let conn = db::open_readonly(&path)?;
                    let columns = db::columns(&conn, "tasks")?;
                    let selected: Vec<_> = ["vid", "manual", "deferred", "note"]
                        .into_iter()
                        .filter(|key| columns.iter().any(|c| c == key))
                        .collect();
                    Some(
                        db::rows(
                            &conn,
                            &format!("SELECT {} FROM tasks ORDER BY vid", selected.join(",")),
                            [],
                        )?
                        .into_iter()
                        .filter_map(|row| {
                            let vid = row["vid"].as_str().map(str::to_owned)?;
                            Some((vid, row))
                        })
                        .collect(),
                    )
                }
            }
        } else {
            None
        };
        let sources = match only_vids {
            Some(filter) if filter.len() <= 500 => review::sources_for_vids(config, filter)?,
            _ => review::sources(config)?,
        };
        let scan_dirs = review::read_scan_dirs(config);
        let allowed_scan_roots = review::allowed_scan_roots_for_dirs(config, &scan_dirs);
        Ok(Self {
            sources,
            scan_dirs,
            allowed_scan_roots,
            aliases,
            external_profile_invalid,
            arrays,
            links,
            maps,
            decisions,
            manual,
            canonical_cache: std::cell::RefCell::new(BTreeMap::new()),
            file_guards: std::cell::RefCell::new(BTreeMap::new()),
            canonical_dirs: std::cell::RefCell::new(BTreeMap::new()),
        })
    }
    pub(crate) fn handled(&self, vid: &str) -> bool {
        self.arrays["integration-queue.json"].contains_key(vid)
            || self.arrays["archive-history.json"]
                .get(vid)
                .is_some_and(|rows| rows.iter().any(|(_, row)| row["undone"] != true))
    }

    pub(crate) fn source_changed(&self, config: &Config, vid: &str, path: &str) -> bool {
        self.sources.contains_key(vid)
            && review::source_with_scan_dirs(config, vid, &self.sources, &self.scan_dirs).as_deref()
                != Some(path)
    }

    pub(crate) fn canonical(&self, name: &str) -> Result<String> {
        if let Some(cached) = self.canonical_cache.borrow().get(name) {
            return cached.clone();
        }
        let result = review::creator_with_aliases(&json!(name), &self.aliases);
        self.canonical_cache
            .borrow_mut()
            .insert(name.to_owned(), result.clone());
        result
    }
    pub(crate) fn aliases(&self) -> &Value {
        &self.aliases
    }
    fn evidence_alias_chain(&self, name: &str) -> Result<Value> {
        let mut current = name.to_owned();
        let mut seen = BTreeSet::new();
        let mut chain = vec![];
        loop {
            if !seen.insert(current.clone()) {
                return Err(Error::conflict("人物别名包含循环"));
            }
            let next = self.aliases[&current].as_str();
            chain.push(json!([current, next]));
            match next {
                Some(value) => current = value.to_owned(),
                None => break,
            }
        }
        Ok(json!(chain))
    }
    fn file_guard(&self, config: &Config, vid: &str) -> Result<Value> {
        if let Some(cached) = self.file_guards.borrow().get(vid) {
            return cached.clone();
        }
        let result = file_guard_cached(
            config,
            vid,
            &self.sources,
            &self.scan_dirs,
            &self.allowed_scan_roots,
            &mut self.canonical_dirs.borrow_mut(),
        );
        self.file_guards
            .borrow_mut()
            .insert(vid.to_owned(), result.clone());
        result
    }
    pub fn state(&self, config: &Config, scope: &Value) -> Result<Value> {
        let material = self.material_only(config, scope)?;
        Ok(json!({"version":model::hash(&material),"scope":scope,"material":material}))
    }
    pub fn material_only(&self, config: &Config, scope: &Value) -> Result<Value> {
        if !scope.is_object() {
            return Err(bad("缺少核对范围"));
        }
        let raw_people = names(&scope["people"])?;
        let aliases: BTreeSet<_> = evidence_names(&scope["alias_inputs"])?
            .into_iter()
            .collect();
        let vids: BTreeSet<_> = names(&scope["vids"])?.into_iter().collect();
        let keys: BTreeSet<_> = names(&scope["watermark_keys"])?.into_iter().collect();
        let people: BTreeSet<_> = raw_people
            .iter()
            .map(|s| self.canonical(s))
            .collect::<Result<_>>()?;
        let mut material = json!({"names":raw_people.iter().map(|s|Ok(json!([s,self.canonical(s)?]))).collect::<Result<Vec<_>>>()?,"files":vids.iter().map(|id|self.file_guard(config,id)).collect::<Result<Vec<_>>>()?});
        if !aliases.is_empty() {
            material["candidate_alias_chains"] = json!(
                aliases
                    .iter()
                    .map(|name| self.evidence_alias_chain(name))
                    .collect::<Result<Vec<_>>>()?
            );
        }
        if self.external_profile_invalid {
            return Err(Error::new(
                503,
                "metadata_contract",
                "账号核对资料无法读取，请恢复后重新核对",
            ));
        }
        for (name, array) in BUSINESS {
            if [
                "person-renames.json",
                "video-path-overrides.json",
                "people-manual.json",
            ]
            .contains(name)
            {
                continue;
            }
            let selected = if *array {
                let mut selected = vids
                    .iter()
                    .flat_map(|vid| self.arrays[name].get(vid).into_iter().flatten())
                    .collect::<Vec<_>>();
                selected.sort_by_key(|(index, _)| *index);
                json!(selected.into_iter().map(|(_, row)| row).collect::<Vec<_>>())
            } else if name.starts_with("external-profiles/") {
                let indexed = &self.links[name];
                let mut matched = BTreeSet::new();
                for person in &people {
                    if let Some(idxs) = indexed.by_person.get(person) {
                        matched.extend(idxs.iter().copied());
                    }
                }
                for vid in &vids {
                    if let Some(idxs) = indexed.by_vid.get(vid) {
                        matched.extend(idxs.iter().copied());
                    }
                }
                for &idx in &indexed.always_check {
                    if relevant_using(&indexed.links[idx], &people, &vids, |n| self.canonical(n))? {
                        matched.insert(idx);
                    }
                }
                json!(matched.into_iter().map(|idx| indexed.links[idx].clone()).collect::<Vec<_>>())
            } else if *name == "review-decisions.json" {
                let mut app_idx = BTreeSet::new();
                let mut rej_idx = BTreeSet::new();
                for vid in &vids {
                    if let Some(idxs) = self.decisions.approved_idx.get(vid) {
                        app_idx.extend(idxs.iter().copied());
                    }
                    if let Some(idxs) = self.decisions.rejected_idx.get(vid) {
                        rej_idx.extend(idxs.iter().copied());
                    }
                }
                json!({
                    "approved": app_idx.into_iter().map(|i| &self.decisions.approved[i]).collect::<Vec<_>>(),
                    "rejected": rej_idx.into_iter().map(|i| &self.decisions.rejected[i]).collect::<Vec<_>>(),
                })
            } else {
                let indexed = &self.maps[name];
                let mut out = serde_json::Map::new();
                if *name == "watermarks/mappings.json" && scope["all_watermark_rules"] == true {
                    for (k, v) in &indexed.entries {
                        out.insert(k.clone(), v.clone());
                    }
                } else {
                    let mut matched = BTreeSet::new();
                    if *name == "watermarks/mappings.json" {
                        for k in &keys {
                            if let Some(&idx) = indexed.by_key.get(k) {
                                matched.insert(idx);
                            }
                        }
                        for person in &people {
                            if let Some(idxs) = indexed.by_person.get(person) {
                                matched.extend(idxs.iter().copied());
                            }
                        }
                        for vid in &vids {
                            if let Some(idxs) = indexed.by_vid.get(vid) {
                                matched.extend(idxs.iter().copied());
                            }
                        }
                        for &idx in &indexed.always_check {
                            if relevant_using(&indexed.entries[idx].1, &people, &vids, |n| {
                                self.canonical(n)
                            })? {
                                matched.insert(idx);
                            }
                        }
                    } else if *name == "person-rejections.json" {
                        for vid in &vids {
                            if let Some(idxs) = indexed.by_vid.get(vid) {
                                for &idx in idxs {
                                    if relevant_using(&indexed.entries[idx].1, &people, &vids, |n| {
                                        self.canonical(n)
                                    })? {
                                        matched.insert(idx);
                                    }
                                }
                            }
                        }
                    } else {
                        for person in &people {
                            if let Some(idxs) = indexed.by_person.get(person) {
                                matched.extend(idxs.iter().copied());
                            }
                        }
                        for &idx in &indexed.always_check {
                            if self.canonical(&indexed.entries[idx].0).is_ok_and(|c| people.contains(&c)) {
                                matched.insert(idx);
                            }
                        }
                    }
                    for idx in matched {
                        let (k, v) = &indexed.entries[idx];
                        out.insert(k.clone(), v.clone());
                    }
                }
                Value::Object(out)
            };
            material[*name] = selected;
        }
        if let Some(tasks) = &self.manual {
            material["manual_tasks"] = json!(
                vids.iter()
                    .filter_map(|vid| tasks.get(vid))
                    .collect::<Vec<_>>()
            );
        }
        Ok(material)
    }
}
pub fn material_state(config: &Config, scope: &Value) -> Result<Value> {
    let vids_filter = if scope.is_object() {
        names(&scope["vids"]).ok().map(|v| v.into_iter().collect())
    } else {
        None
    };
    MaterialReader::new_for_vids(config, vids_filter.as_ref())?.state(config, scope)
}
pub fn check_state(config: &Config, scope: &Value, version: &str) -> Result<Value> {
    verify_material_version(material_state(config, scope)?, version)
}

pub(crate) fn verify_material_version(state: Value, version: &str) -> Result<Value> {
    if state["version"] != version {
        return Err(changed());
    }
    Ok(state)
}
pub fn analysis_state(config: &Config) -> Result<Value> {
    let mut input = serde_json::Map::new();
    for (name, array) in BUSINESS {
        input.insert((*name).into(), read(config, name, *array)?);
    }
    for name in ["report.json", "claims-detail.json", "promoted.json"] {
        let raw = files::read_optional(&config.base.join(name))?;
        input.insert(name.into(), json!(raw));
    }
    let assigned = std::sync::Arc::new(crate::processing_result::assigned_vids(
        &input["integration-queue.json"],
        &input["archive-history.json"],
    ));
    let report = input["report.json"]
        .as_str()
        .map(serde_json::from_str::<Value>)
        .transpose()?
        .unwrap_or_else(|| json!({}));
    let thumbnails: BTreeSet<_> = report["identities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["rep_thumb"].as_str().map(str::to_owned))
        .collect();
    // Receipt checks are independent of the faces digest and NAS file guards.
    // Keep file order and error priority stable. Each publication gate reads fresh inputs.
    let (files, caches) = std::thread::scope(|scope| -> Result<_> {
        let read_caches = || crate::processing_result::reference_inputs_for(config, &assigned);
        let worker = std::thread::Builder::new().spawn_scoped(scope, read_caches);
        let mut reference = ReferenceGuards {
            assigned: assigned.clone(),
            ..Default::default()
        };
        let path = config.base.join("faces.db");
        if path.exists() {
            let conn = db::open_readonly(&path)?;
            let tx = conn.unchecked_transaction()?;
            input.insert(
                "videos".into(),
                json!(table_digest(&tx, "SELECT * FROM videos ORDER BY vid")?),
            );
            input.insert(
                "faces".into(),
                json!(faces_digest_and_references(&tx, &thumbnails, &mut reference)?),
            );
            tx.commit()?;
        }
        let sources = review::indexed_sources(config)?;
        let scan_dirs = review::read_scan_dirs(config);
        let allowed_roots = review::allowed_scan_roots_for_dirs(config, &scan_dirs);
        let mut dir_cache = BTreeMap::new();
        let files = sources
            .keys()
            .map(|vid| {
                reference_file_guard_from(
                    config,
                    vid,
                    &sources,
                    &reference,
                    &scan_dirs,
                    &allowed_roots,
                    &mut dir_cache,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let caches = match worker {
            Ok(handle) => handle
                .join()
                .unwrap_or_else(|err| std::panic::resume_unwind(err))?,
            Err(_) => read_caches()?,
        };
        Ok((files, caches))
    })?;
    input.insert("files".into(), Value::Array(files));
    input.insert("assigned_feature_caches".into(), caches);
    let out = json!({"version":model::hash(&input)});
    model::trim_allocator();
    Ok(out)
}
fn feed_value_ref(digest: &mut sha2::Sha256, value: rusqlite::types::ValueRef<'_>) {
    use rusqlite::types::ValueRef;
    use sha2::Digest;
    match value {
        ValueRef::Null => digest.update([0u8]),
        ValueRef::Integer(i) => {
            digest.update([1u8]);
            digest.update(i.to_le_bytes());
        }
        ValueRef::Real(f) => {
            digest.update([2u8]);
            digest.update(f.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) => {
            digest.update([3u8]);
            digest.update(bytes.len().to_be_bytes());
            digest.update(bytes);
        }
        ValueRef::Blob(bytes) => {
            digest.update([4u8]);
            digest.update(bytes.len().to_be_bytes());
            digest.update(bytes);
        }
    }
}
fn table_digest(conn: &rusqlite::Connection, sql: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut statement = conn.prepare(sql)?;
    let count = statement.column_count();
    let mut rows = statement.query([])?;
    let mut digest = Sha256::new();
    while let Some(row) = rows.next()? {
        for index in 0..count {
            feed_value_ref(&mut digest, row.get_ref(index)?);
        }
        digest.update(b"row");
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn faces_digest_and_references(
    conn: &rusqlite::Connection,
    thumbnails: &BTreeSet<String>,
    reference: &mut ReferenceGuards,
) -> Result<String> {
    use rusqlite::types::ValueRef;
    use sha2::{Digest, Sha256};
    let mut statement = conn.prepare("SELECT * FROM faces ORDER BY rowid")?;
    let count = statement.column_count();
    let mut vid_col = None;
    let mut emb_col = None;
    let mut thumb_col = None;
    for (idx, name) in statement.column_names().into_iter().enumerate() {
        match name {
            "vid" => vid_col = Some(idx),
            "emb" => emb_col = Some(idx),
            "thumb" => thumb_col = Some(idx),
            _ => {}
        }
    }
    let mut rows = statement.query([])?;
    let mut digest = Sha256::new();
    while let Some(row) = rows.next()? {
        for index in 0..count {
            feed_value_ref(&mut digest, row.get_ref(index)?);
        }
        digest.update(b"row");
        if let (Some(vid_i), Some(emb_i)) = (vid_col, emb_col) {
            let is_2048 = match row.get_ref(emb_i)? {
                ValueRef::Blob(b) => b.len() == 2048,
                ValueRef::Text(s) => std::str::from_utf8(s).is_ok_and(|t| t.chars().count() == 2048),
                _ => false,
            };
            if is_2048
                && let ValueRef::Text(v_bytes) = row.get_ref(vid_i)?
                && let Ok(vid) = std::str::from_utf8(v_bytes)
            {
                if !reference.embedded.contains(vid) {
                    reference.embedded.insert(vid.to_owned());
                }
                if let Some(thumb_i) = thumb_col
                    && let ValueRef::Text(t_bytes) = row.get_ref(thumb_i)?
                    && let Ok(thumb) = std::str::from_utf8(t_bytes)
                    && thumbnails.contains(thumb)
                    && !reference.anchored.contains(vid)
                {
                    reference.anchored.insert(vid.to_owned());
                }
            }
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn recommendation_exists(config: &Config, name: &str, vid: &str) -> Result<bool> {
    for file in ["integration-queue.json", "archive-history.json"] {
        if read(config, file, true)?
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["vid"] == vid && (file != "archive-history.json" || r["undone"] != true))
        {
            return Ok(false);
        }
    }
    let report = read(config, "report.json", false)?;
    for person in report["identities"].as_array().into_iter().flatten() {
        if person["name"]
            .as_str()
            .is_some_and(|n| canonical(config, n).ok().as_deref() == Some(name))
            && person["vids"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["vid"] == vid))
        {
            return Ok(true);
        }
    }
    let claims = files::read_optional(&config.base.join("claims-detail.json"))?
        .map(|raw| serde_json::from_str::<Value>(&raw))
        .transpose()?
        .unwrap_or(json!([]));
    if claims.as_array().is_some_and(|rows| {
        rows.iter().any(|r| {
            r["vid"] == vid
                && r["name"]
                    .as_str()
                    .is_some_and(|n| canonical(config, n).ok().as_deref() == Some(name))
        })
    }) {
        return Ok(true);
    }
    let records = read(config, "watermarks/results.json", false)?;
    let mappings = read(config, "watermarks/mappings.json", false)?;
    let record = &records[vid];
    Ok(record["status"] == "done"
        && record["candidates"].as_array().is_some_and(|rows| {
            rows.iter().any(|r| {
                r["frames"].as_u64().is_some_and(|n| n >= 2)
                    && r["key"].as_str().is_some_and(|key| {
                        mappings[key]["kind"] == "person"
                            && mappings[key]["creator"]
                                .as_str()
                                .is_some_and(|n| canonical(config, n).ok().as_deref() == Some(name))
                    })
            })
        }))
}
#[derive(Clone, Serialize, Deserialize)]
struct Prepared {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    record_deltas: Vec<RecordDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artifact_documents: Vec<ArtifactDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jobs_delta: Option<db::Delta>,
    guards: Value,
    result: Value,
}

pub fn compact_request_body(command: &str, body: &Value) -> Value {
    let mut out = body.clone();
    let Some(obj) = out.as_object_mut() else {
        return out;
    };
    if command == "analysis-publish"
        && let Some(outputs) = obj.get("outputs").and_then(Value::as_object)
    {
        let mut summary = serde_json::Map::new();
        for (name, val) in outputs {
            let bytes = serde_json::to_vec(val).map(|v| v.len()).unwrap_or(0);
            summary.insert(
                name.clone(),
                json!({
                    "digest": model::hash(val),
                    "bytes": bytes,
                }),
            );
        }
        obj.insert("outputs".into(), Value::Object(summary));
    } else if command == "health-finish"
        && let Some(result_obj) = obj.get_mut("result").and_then(Value::as_object_mut)
        && let Some(records) = result_obj.get("records").and_then(Value::as_object)
    {
        let digest = model::hash(&Value::Object(records.clone()));
        let count = records.len();
        result_obj.insert(
            "records".into(),
            json!({
                "count": count,
                "digest": digest,
            }),
        );
    }
    out
}

pub fn compact_request(request: &Request) -> Request {
    let mut out = request.clone();
    if out.action == "metadata-write"
        && let Some(payload) = &out.payload
        && let Some(command) = payload.get("command").and_then(Value::as_str)
    {
        out.payload = Some(compact_request_body(command, payload));
    }
    out
}

fn prepare(config: &Config, body: &Value, id: &str, default_at: Option<&str>) -> Result<Prepared> {
    let command = string(body, "command")?;
    let at_owned = match body.get("at").and_then(Value::as_str) {
        Some(s) => s.to_owned(),
        None => match default_at {
            Some(s) => s.to_owned(),
            None if command.starts_with("health-") => crate::video_health::timestamp(config)?,
            None => review::now_utc()?,
        },
    };
    let at = at_owned.as_str();
    review::timestamp(at).map_err(|_| bad("保存时间无效"))?;
    if let Some(expected) = body.get("expected_version") {
        let version = expected
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad("资料版本无效"))?;
        check_state(config, &body["scope"], version)?;
    }
    if command.starts_with("health-") {
        let prep = crate::video_health::prepare(config, command, body, at)?;
        let mut artifact_documents = Vec::new();
        if let Some(whole) = prep.whole_health {
            artifact_documents.push(metadata::stage_artifact(
                config,
                id,
                "video-health_json",
                "video-health.json",
                &whole,
            )?);
        }
        return Ok(Prepared {
            record_deltas: prep.record_deltas,
            artifact_documents,
            at: Some(at_owned),
            jobs_delta: None,
            guards: prep.guards,
            result: prep.result,
        });
    }
    let mut out = Prepared {
        record_deltas: vec![],
        artifact_documents: vec![],
        at: Some(at_owned.clone()),
        jobs_delta: None,
        guards: json!({}),
        result: json!({"ok":true}),
    };
    if command == "analysis-publish" {
        let state = analysis_state(config)?;
        if state["version"] != string(body, "version")? {
            return Err(changed());
        }
        out.guards = state;
        let outputs = body["outputs"]
            .as_object()
            .ok_or_else(|| bad("缺少分析输出"))?;
        if !outputs.contains_key("report.json")
            || outputs.keys().any(|k| {
                !["report.json", "claims-detail.json", "promoted.json"].contains(&k.as_str())
            })
        {
            return Err(bad("分析输出范围无效"));
        }
        for (name, value) in outputs {
            if (name == "report.json" && (!value.is_object() || !value["identities"].is_array()))
                || (name != "report.json" && !value.is_array())
            {
                return Err(bad("分析输出格式无效"));
            }
            out.artifact_documents.push(metadata::stage_artifact(
                config,
                id,
                &name.replace('.', "_"),
                name,
                value,
            )?);
        }
        out.result["published"] = json!(outputs.keys().collect::<Vec<_>>());
        return Ok(out);
    }
    let name = if command == "watermark-set" && body["kind"] == "channel" {
        return Err(bad("频道仅支持手动归类，不支持保存水印规则"));
    } else if command == "watermark-set" && body["kind"] != "person" {
        String::new()
    } else {
        canonical(config, string(body, "name")?)?
    };
    out.guards = json!({"name":name});
    match command {
        "account-link" | "account-unlink" => {
            if !person_registration::known_person(config, &name)? {
                return Err(Error::new(
                    404,
                    "missing_person",
                    "人物不存在，请刷新人物列表",
                ));
            }
            let (_, mut value) = review::read(
                config,
                "external-profiles/manual-links.json",
                json!({"version":1,"source":"nv-pu-sa","links":[]}),
            )?;
            // A retired writer once left `{"links": []}` without the wrapper header. It
            // carries no rows, so treat it as the empty store; the record delta below
            // rewrites the canonical header. Anything else still fails the contract.
            if value.get("version").is_none()
                && value.get("source").is_none()
                && value.as_object().is_some_and(|obj| obj.len() == 1)
                && value["links"].as_array().is_some_and(|rows| rows.is_empty())
            {
                value = json!({"version":1,"source":"nv-pu-sa","links":[]});
            }
            if value["version"] != 1 || value["source"] != "nv-pu-sa" || !value["links"].is_array()
            {
                return Err(Error::new(503, "metadata_contract", "手动关联记录格式无效"));
            }
            let orig_links = value["links"].as_array().unwrap().clone();
            let links = value["links"].as_array_mut().unwrap();
            let mut pairs = BTreeSet::new();
            let mut ids = BTreeSet::new();
            for link in links.iter_mut() {
                let creator = canonical(config, string(link, "creator")?)?;
                let profile = string(&link["profile"], "id")?;
                let handle = string(&link["profile"], "handle")?;
                if !profile.bytes().all(|b| b.is_ascii_digit())
                    || handle.len() > 15
                    || !handle
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || !link["profile"]["name"].is_string()
                    || !link["profile"]["description"].is_string()
                    || ["linked_at", "source_fetched_at"].iter().any(|key| {
                        link[*key]
                            .as_str()
                            .is_none_or(|date| review::timestamp(date).is_err())
                    })
                {
                    return Err(Error::new(
                        503,
                        "metadata_contract",
                        "手动关联记录损坏，请核对后重试",
                    ));
                }
                if !pairs.insert((creator.clone(), profile.to_owned()))
                    || !ids.insert(string(link, "id")?.to_owned())
                {
                    return Err(Error::new(503, "metadata_contract", "手动关联记录重复"));
                }
                link["creator"] = json!(creator);
            }
            if command == "account-unlink" {
                let link_id = string(body, "link_id")?;
                let old = links.len();
                links.retain(|l| !(l["creator"] == name && l["id"] == link_id));
                if links.len() == old {
                    return Err(changed());
                }
            } else {
                let profile_id = string(body, "profile_id")?;
                let handle = string(body, "handle")?;
                let cache = read(config, "external-profiles/nv-pu-sa.json", false)?;
                let rows = cache["data"]
                    .as_array()
                    .ok_or_else(|| Error::new(503, "profile_unavailable", "请重新搜索账号资料"))?;
                let matched: Vec<_> = rows
                    .iter()
                    .filter(|r| {
                        r["id"] == profile_id
                            || r["screen_name"]
                                .as_str()
                                .is_some_and(|h| h.eq_ignore_ascii_case(handle))
                    })
                    .collect();
                if matched.len() != 1
                    || matched[0]["id"] != profile_id
                    || !matched[0]["screen_name"]
                        .as_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(handle))
                    || !profile_id.bytes().all(|b| b.is_ascii_digit())
                    || handle.len() > 15
                    || !handle
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(changed());
                }
                let r = matched[0];
                review::timestamp(string(&cache, "fetched_at")?).map_err(|_| {
                    Error::new(503, "profile_unavailable", "账号资料时间无效，请重新搜索")
                })?;
                let followers = r["followers_count"]
                    .as_u64()
                    .filter(|n| *n <= 9_007_199_254_740_991);
                let synced = r["last_synced_at"]
                    .as_str()
                    .filter(|s| review::timestamp(s).is_ok());
                let profile = json!({"id":profile_id,"handle":r["screen_name"],"name":r["name"].as_str().unwrap_or(handle).chars().take(200).collect::<String>(),"description":r["description"].as_str().unwrap_or("").chars().take(2000).collect::<String>(),"followers":followers,"synced_at":synced});
                let link=links.iter().find(|l|l["creator"]==name&&l["profile"]["id"]==profile_id).cloned().unwrap_or_else(||json!({"id":id,"creator":name,"profile":profile,"linked_at":at,"source_fetched_at":cache["fetched_at"]}));
                if !links.contains(&link) {
                    links.push(link.clone())
                }
                out.result["link"] = link;
            }
            let before_map: BTreeMap<(String, String), Value> = orig_links
                .into_iter()
                .filter_map(|row| {
                    let person = row.get("creator").and_then(Value::as_str)?.to_owned();
                    let account_key = row
                        .get("profile")
                        .and_then(|p| p.get("id"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    Some(((person, account_key), row))
                })
                .collect();
            let after_map: BTreeMap<(String, String), Value> = links
                .iter()
                .filter_map(|row| {
                    let person = row.get("creator").and_then(Value::as_str)?.to_owned();
                    let account_key = row
                        .get("profile")
                        .and_then(|p| p.get("id"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    Some(((person, account_key), row.clone()))
                })
                .collect();
            for ((person, account_key), before_val) in &before_map {
                if !after_map.contains_key(&(person.clone(), account_key.clone())) {
                    out.record_deltas.push(RecordDelta {
                        doc: DocId::ManualLinks,
                        key: RecordKey::PersonAccount {
                            person: person.clone(),
                            account_key: account_key.clone(),
                        },
                        before: Some(before_val.clone()),
                        after: None,
                    });
                }
            }
            for ((person, account_key), after_val) in after_map {
                let before_val = before_map.get(&(person.clone(), account_key.clone())).cloned();
                if before_val.as_ref() != Some(&after_val) {
                    out.record_deltas.push(RecordDelta {
                        doc: DocId::ManualLinks,
                        key: RecordKey::PersonAccount {
                            person,
                            account_key,
                        },
                        before: before_val,
                        after: Some(after_val),
                    });
                }
            }
        }
        "template-set" => {
            if !person_registration::known_person(config, &name)? {
                return Err(Error::new(404, "missing_person", "人物不存在"));
            }
            let groups = body["groups"]
                .as_array()
                .ok_or_else(|| bad("模板分组格式无效"))?;
            if groups.len() > 1000 || groups.iter().any(|v| v.as_u64().is_none()) {
                return Err(bad("模板分组格式无效"));
            }
            let store = JsonRecordStore::new(config.clone());
            let key = RecordKey::Person(PersonKey::creator(&name));
            let before_val = store.read_record(DocId::TemplateOverrides, &key)?;
            let after_val = json!({"groups":groups,"at":at});
            if before_val.as_ref() != Some(&after_val) {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::TemplateOverrides,
                    key,
                    before: before_val,
                    after: Some(after_val),
                });
            }
        }
        "person-remember" => {
            let name = person_registration::existing_spelling(config, &name)?;
            out.guards = json!({"name":name});
            let store = JsonRecordStore::new(config.clone());
            let key = RecordKey::Person(PersonKey::creator(&name));
            let before_val = store.read_record(DocId::PeopleManual, &key)?;
            let mut row = before_val
                .clone()
                .unwrap_or_else(|| json!({"name":name,"created_at":at,"rep_thumb":null}));
            row["last_used_at"] = json!(at);
            if row["rep_thumb"].as_str().is_none_or(str::is_empty)
                && let Some(thumb) = body["thumb"].as_str()
            {
                row["rep_thumb"] = json!(thumb)
            }
            if before_val.as_ref() != Some(&row) {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::PeopleManual,
                    key: key.clone(),
                    before: before_val,
                    after: Some(row),
                });
            }
            if let Some(before_del) = store.read_record(DocId::PeopleDeleted, &key)? {
                out.record_deltas.push(RecordDelta {
                    doc: DocId::PeopleDeleted,
                    key,
                    before: Some(before_del),
                    after: None,
                });
            }
        }
        "recommendation-reject" | "recommendation-undo" => {
            let vid = string(body, "vid")?;
            let store = JsonRecordStore::new(config.clone());
            let key = RecordKey::PersonVid {
                person: name.clone(),
                vid: vid.to_owned(),
            };
            let before_val = store.read_record(DocId::PersonRejections, &key)?;
            if command == "recommendation-undo" {
                let Some(existing) = before_val else {
                    return Err(changed());
                };
                if existing["id"] != string(body, "rejection_id")? {
                    return Err(changed());
                }
                out.record_deltas.push(RecordDelta {
                    doc: DocId::PersonRejections,
                    key,
                    before: Some(existing),
                    after: None,
                });
            } else {
                let guard = file_guard(config, vid)?;
                let path = string(&guard, "path")?;
                let stat = review::safe_source(config, path)?;
                if !recommendation_exists(config, &name, vid)? {
                    return Err(changed());
                }
                if body["path"] != path
                    || body["size"].as_u64() != Some(stat.len())
                    || body["mtime_ns"] != files::mtime_ns(&stat)
                {
                    return Err(changed());
                }
                out.guards["file"] = guard.clone();
                let next_val = json!({"id":id,"name":name,"vid":vid,"path":path,"size":stat.len(),"mtime_ns":files::mtime_ns(&stat),"at":at});
                if before_val.as_ref() != Some(&next_val) {
                    out.record_deltas.push(RecordDelta {
                        doc: DocId::PersonRejections,
                        key,
                        before: before_val,
                        after: Some(next_val),
                    });
                }
            }
        }
        "watermark-set" => {
            let key = string(body, "key")?;
            if key.len() != 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(bad("水印映射参数无效"));
            }
            let kind = string(body, "kind")?;
            let store = JsonRecordStore::new(config.clone());
            let rkey = RecordKey::WatermarkHandle(key.to_owned());
            let before_val = store.read_record(DocId::WatermarkMappings, &rkey)?;
            if kind == "remove" {
                if let Some(prev) = before_val {
                    out.record_deltas.push(RecordDelta {
                        doc: DocId::WatermarkMappings,
                        key: rkey,
                        before: Some(prev),
                        after: None,
                    });
                }
            } else {
                if !["person", "source"].contains(&kind) {
                    return Err(bad("映射类别无效"));
                }
                let candidate = &body["candidate"];
                if candidate["key"] != key {
                    return Err(changed());
                }
                let vid = string(body, "evidence_vid")?;
                let guard = file_guard(config, vid)?;
                let source_path = string(&guard, "path")?;
                let stat = review::safe_source(config, source_path)?;
                let matches_file = |record: &Value| {
                    record["path"] == source_path
                        && review::number(&record["size"]) == Some(stat.len() as i64)
                        && record["mtime_ns"] == files::mtime_ns(&stat)
                };
                let records = read(config, "watermarks/results.json", false)?;
                let record = &records[vid];
                let mut found = matches_file(record)
                    && record["candidates"]
                        .as_array()
                        .is_some_and(|rows| rows.contains(candidate));
                let path = config.base.join("processing/processing.db");
                if !found && path.exists() {
                    for task in db::rows(
                        &db::open_readonly(&path)?,
                        "SELECT * FROM tasks WHERE vid=?",
                        [vid],
                    )? {
                        let data = review::task_data(&task)?;
                        if matches_file(&task)
                            && data["watermark"]["candidates"]
                                .as_array()
                                .is_some_and(|rows| rows.contains(candidate))
                        {
                            found = true;
                        }
                    }
                }
                if !found {
                    return Err(changed());
                }
                out.guards["evidence"] = guard;
                let mut next_val = json!({"key":key,"text":candidate["text"],"token":candidate["token"],"platform":candidate["platform"],"kind":kind,"confirmed_at":at});
                if kind == "person" || kind == "channel" {
                    next_val["creator"] = json!(name);
                }
                if before_val.as_ref() != Some(&next_val) {
                    out.record_deltas.push(RecordDelta {
                        doc: DocId::WatermarkMappings,
                        key: rkey,
                        before: before_val,
                        after: Some(next_val),
                    });
                }
            }
            let (jobs, updates) = review::rule_task_updates(config, key, at)?;
            if !jobs.is_empty() {
                out.jobs_delta = Some(db::Delta {
                    tables: vec![crate::archive_ledger::table(
                        db::Table::Tasks,
                        vec!["vid".into()],
                        jobs,
                        updates,
                    )],
                    guards: vec![],
                });
            }
        }
        _ => return Err(bad("未知资料保存命令")),
    }
    Ok(out)
}
pub fn plan(config: &Config, request: Request) -> Result<Plan> {
    let body = request
        .payload
        .as_ref()
        .ok_or_else(|| bad("缺少资料内容"))?;
    let prepared = prepare(config, body, &request.id, None)?;
    let stored_request = compact_request(&request);
    Ok(Plan {
        id: request.id.clone(),
        action: request.action.clone(),
        person: String::new(),
        target_person: String::new(),
        request: stored_request,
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
                jobs: prepared.jobs_delta.is_some(),
                ledger: false,
            },
            data: serde_json::to_value(&prepared)?,
            result: prepared.result,
        }),
    })
}
pub fn revalidate(config: &Config, plan: &Plan) -> Result<()> {
    let body = plan.request.payload.as_ref().ok_or_else(|| bad("缺少资料内容"))?;
    let saved: Prepared = serde_json::from_value(plan.execution.as_ref().unwrap().data.clone())?;
    if !saved.artifact_documents.is_empty() {
        let command = string(body, "command")?;
        if command == "analysis-publish" {
            let state = analysis_state(config)?;
            if state["version"] != string(body, "version")? {
                return Err(changed());
            }
        } else if command == "health-finish" {
            let current = crate::video_health::report(config)?;
            if current["run_id"] != body["run_id"] || current["status"] != "running" {
                return Err(Error::conflict("体检运行代次已变化"));
            }
        }
        for art in &saved.artifact_documents {
            let current = metadata::file_digest(&config.base.join(&art.name))?.map(|(d, _)| d);
            if current != art.before_digest {
                return Err(changed().at(art.name.clone()));
            }
        }
        return Ok(());
    }
    let prepared = prepare(config, body, &plan.id, saved.at.as_deref())?;
    if serde_json::to_value(prepared)? != plan.execution.as_ref().unwrap().data {
        return Err(changed());
    }
    Ok(())
}
pub fn snapshot(_config: &Config, plan: &Plan, successful: &[usize]) -> Result<DomainSnapshot> {
    if !successful.is_empty() {
        return Err(bad("资料保存不能移动文件"));
    }
    let p: Prepared = serde_json::from_value(plan.execution.as_ref().unwrap().data.clone())?;
    Ok(DomainSnapshot {
        metadata: Snapshot {
            record_deltas: p.record_deltas,
            artifact_documents: p.artifact_documents,
            faces_delta: None,
            jobs_delta: p.jobs_delta,
        },
        ledger: None,
    })
}
pub fn execute(engine: &mut Engine, command: &str, mut body: Value) -> Result<Value> {
    if !body.is_object() {
        return Err(bad("资料请求必须是对象"));
    }
    if command == "review-peach-lookup" {
        let codes = names(&body["codes"])?;
        return crate::jav::lookup_peach(&engine.config, &codes);
    }
    if command == "processing-result" {
        return crate::processing_result::execute(engine, body);
    }
    if command.starts_with("processing-") {
        return crate::processing_scheduler::execute(engine, command, body);
    }
    if [
        "state",
        "check-state",
        "analysis-state",
        "reference-relocation",
    ]
    .contains(&command)
    {
        if engine.store.blocked()? {
            return Err(Error::new(
                503,
                "recovery_required",
                "资料操作需要恢复核对，暂不能建立新快照",
            ));
        }
        let check_gate = || -> Result<()> {
            match fs::symlink_metadata(engine.config.base.join(".review-write.lock")) {
                Ok(_) => Err(Error::new(
                    409,
                    "writer_busy",
                    "正在保存资料，请稍后读取快照",
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        };
        check_gate()?;
        let result = match command {
            "reference-relocation" => crate::reference_relocation::verify(engine, &body),
            "state" => material_state(&engine.config, &body["scope"]),
            "check-state" => check_state(&engine.config, &body["scope"], string(&body, "version")?),
            _ => analysis_state(&engine.config),
        };
        check_gate()?;
        return result;
    }
    let id = body
        .get("operation_id")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| bad("操作编号无效"))
        })
        .transpose()?
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    model::validate_id(&id)?;
    body.as_object_mut().unwrap().remove("operation_id");
    body.as_object_mut().unwrap().remove("at");
    body["command"] = json!(command);
    let compact_body = compact_request_body(command, &body);
    let legacy = if let Some(record) = engine.store.get(&id)? {
        let mut old = record.plan.request.payload.clone().unwrap_or(Value::Null);
        if let Some(o) = old.as_object_mut() {
            o.remove("at");
        }
        if record.plan.action != "metadata-write" || old != compact_body {
            return Err(Error::conflict("同一操作编号不能更换资料内容"));
        }
        if record.status == "rejected" {
            return Err(record
                .error
                .unwrap_or_else(|| Error::conflict("资料操作未通过预检")));
        }
        if let Some(result) = record.result {
            return Ok(result);
        }
        if record.status == "not_started" && !record.plan.version.is_empty() {
            Some(record.plan)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(plan) = legacy {
        return engine.apply(plan.request, plan.version);
    }
    engine.execute_direct(Request {
        id,
        action: "metadata-write".into(),
        person: String::new(),
        files: vec![],
        filename: String::new(),
        target_person: None,
        target_folder: None,
        payload: Some(body),
    })
}

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn faces_single_pass_digest_and_scoped_material_state_are_exact() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-shared-meta-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak")).unwrap();
        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let faces = rusqlite::Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT);
                 CREATE TABLE faces(vid TEXT, thumb TEXT, emb BLOB);",
            )
            .unwrap();
        let emb = vec![0u8; 2048];
        faces
            .execute(
                "INSERT INTO faces VALUES('v1', 't1.jpg', ?), ('v2', 't2.jpg', ?)",
                rusqlite::params![emb, vec![1u8; 16]],
            )
            .unwrap();
        let mut thumbs = BTreeSet::new();
        thumbs.insert("t1.jpg".to_string());
        let mut refs = ReferenceGuards::default();
        let digest1 = faces_digest_and_references(&faces, &thumbs, &mut refs).unwrap();
        assert_eq!(digest1, table_digest(&faces, "SELECT * FROM faces ORDER BY rowid").unwrap());
        assert!(refs.embedded.contains("v1"));
        assert!(!refs.embedded.contains("v2"));
        assert!(refs.anchored.contains("v1"));
        faces
            .execute("UPDATE faces SET thumb='t3.jpg' WHERE vid='v1'", [])
            .unwrap();
        let mut refs2 = ReferenceGuards::default();
        let digest2 = faces_digest_and_references(&faces, &thumbs, &mut refs2).unwrap();
        assert_ne!(digest1, digest2);
        assert!(refs2.embedded.contains("v1"));
        assert!(!refs2.anchored.contains("v1"));

        let scope = json!({"people": ["Alice"], "vids": ["v1"], "watermark_keys": []});
        let full = MaterialReader::new(&config).unwrap().state(&config, &scope).unwrap();
        let scoped = material_state(&config, &scope).unwrap();
        assert_eq!(full, scoped);
        assert_eq!(
            MaterialReader::new(&config).unwrap().material_only(&config, &scope).unwrap(),
            full["material"]
        );
        drop(faces);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_guard_returns_outside_media_scope_and_respects_scan_dirs() {
        let root = std::env::temp_dir().join(format!("face-shared-scope-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak")).unwrap();
        fs::create_dir_all(media.join("jav")).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let base = root.join("base");
        let media = root.join("media");
        let in_file = media.join("pikpak/in.mp4");
        let out_file = media.join("jav/out.mp4");
        fs::write(&in_file, b"in").unwrap();
        fs::write(&out_file, b"out").unwrap();

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let faces = rusqlite::Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch("CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT);")
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v-in', ?), ('v-out', ?)",
                rusqlite::params![
                    in_file.to_string_lossy().as_ref(),
                    out_file.to_string_lossy().as_ref()
                ],
            )
            .unwrap();
        drop(faces);

        assert!(
            material_state(&config, &json!({"people": [], "vids": ["v-in"], "watermark_keys": []}))
                .is_ok()
        );
        let err = material_state(
            &config,
            &json!({"people": [], "vids": ["v-out"], "watermark_keys": []}),
        )
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "outside_media_scope");

        let pconn = rusqlite::Connection::open(base.join("processing/processing.db")).unwrap();
        pconn
            .execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE tasks(vid TEXT PRIMARY KEY, path TEXT NOT NULL DEFAULT '', manual INTEGER NOT NULL DEFAULT 0, deferred INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '');",
            )
            .unwrap();
        pconn
            .execute(
                "INSERT INTO settings VALUES('scan_dirs', ?)",
                [json!(["pikpak", "jav"]).to_string()],
            )
            .unwrap();
        drop(pconn);

        assert!(
            material_state(
                &config,
                &json!({"people": [], "vids": ["v-out"], "watermark_keys": []})
            )
            .is_ok()
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn seed_budget_fixture(label: &str) -> (PathBuf, Config, PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = fs::canonicalize("/tmp").unwrap();
        let root = tmp.join(format!(
            "face-admin-u4-{label}-{}-{nanos}",
            std::process::id()
        ));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak/inbox")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Alice")).unwrap();
        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let pconn = crate::processing_scheduler::open_or_init(&config).unwrap();
        drop(pconn);
        (root, config, base, media)
    }

    fn row_bytes(config: &Config, op_id: &str) -> i64 {
        let db = db::open_readonly(&config.state_db()).unwrap();
        db.query_row(
            "SELECT LENGTH(plan) + LENGTH(COALESCE(evidence, '')) FROM operations WHERE id=?",
            [op_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn unit4_archive_review_and_publish_stay_under_64kb_on_5mb_fixtures() {
        let (root, config, base, media) = seed_budget_fixture("budget");
        let pad = "p".repeat(512);
        let identities: Vec<Value> = (0..8500)
            .map(|i| json!({"name": format!("Creator-{i}"), "tpl_faces": 1, "pad": pad, "vids": []}))
            .collect();
        let report_5mb = json!({"stats": {}, "identities": identities});
        fs::write(
            base.join("report.json"),
            serde_json::to_string(&report_5mb).unwrap(),
        )
        .unwrap();
        let hist_5mb: Vec<Value> = (0..8500)
            .map(|i| json!({"vid": format!("h-{i}"), "creator": "Alice", "undone": false, "pad": pad}))
            .collect();
        fs::write(
            base.join("archive-history.json"),
            serde_json::to_string(&hist_5mb).unwrap(),
        )
        .unwrap();

        let src_a = media.join("pikpak/inbox/a.mp4");
        let src_b = media.join("pikpak/inbox/b.mp4");
        fs::write(&src_a, b"video-a").unwrap();
        fs::write(&src_b, b"video-b").unwrap();
        let stat_a = fs::metadata(&src_a).unwrap();
        let stat_b = fs::metadata(&src_b).unwrap();

        let faces = rusqlite::Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES('v-a', ?, 'a.mp4', ''), ('v-b', ?, 'b.mp4', '')",
                rusqlite::params![
                    src_a.to_string_lossy().as_ref(),
                    src_b.to_string_lossy().as_ref(),
                ],
            )
            .unwrap();
        drop(faces);

        fs::write(
            base.join("watermarks/sources.json"),
            serde_json::to_string(&json!({
                "v-a": {"path": src_a, "size": stat_a.len(), "mtime_ns": files::mtime_ns(&stat_a)},
                "v-b": {"path": src_b, "size": stat_b.len(), "mtime_ns": files::mtime_ns(&stat_b)},
            }))
            .unwrap(),
        )
        .unwrap();

        let pconn = crate::processing_scheduler::open_or_init(&config).unwrap();
        let wm_key = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(b"OnlyFans\0Alice")
        );
        let wm_cand = json!({
            "key": wm_key,
            "kind": "account",
            "platform": "OnlyFans",
            "token": "Alice",
            "text": "OnlyFans.com/Alice",
            "frames": 6,
            "score": 0.99
        });
        let pdata = json!({
            "ready": true,
            "text_complete": true,
            "face_complete": true,
            "face_skipped": false,
            "watermark": {
                "vid": "v-b",
                "path": src_b,
                "size": stat_b.len(),
                "mtime_ns": files::mtime_ns(&stat_b),
                "status": "done",
                "pipeline": "paddleocr-test-v2",
                "candidates": [wm_cand]
            },
            "face": {"version": "v1", "reference_version": "r1", "matches": [], "thumbs": []},
            "folder": []
        });
        pconn
            .execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,data,auto_opt_out)
                 VALUES('v-b',?,'b.mp4',?,?,'review','face','batch-1',1000.0,1000.0,0,0,?,0)",
                rusqlite::params![
                    src_b.to_string_lossy().as_ref(),
                    stat_b.len() as i64,
                    files::mtime_ns(&stat_b),
                    pdata.to_string(),
                ],
            )
            .unwrap();
        drop(pconn);

        fs::write(
            base.join("watermarks/mappings.json"),
            serde_json::to_string(&json!({
                wm_key.clone(): {
                    "key": wm_key,
                    "kind": "person",
                    "creator": "Alice",
                    "platform": "OnlyFans",
                    "token": "Alice",
                    "text": "OnlyFans.com/Alice",
                    "confirmed_at": "2026-12-01T00:00:00Z"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut engine = Engine::new(config.clone()).unwrap();

        // 1. queue-confirm
        let peach = rusqlite::Connection::open(&config.ledger).unwrap();
        peach.execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql")).unwrap();
        peach.execute("INSERT INTO asset(location,path) VALUES('fixture',?)",
            [crate::metadata::win(&config, &src_a.to_string_lossy())]).unwrap();
        let jobs = crate::processing_scheduler::open_or_init(&config).unwrap();
        jobs.execute(
            "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,batch_id,created_at,updated_at,data)
             VALUES(?,?,?, ?,?,'review','fixture',1,1,?)",
            rusqlite::params!["v-a", src_a.to_string_lossy(), src_a.file_name().unwrap().to_string_lossy(),
                stat_a.len() as i64, crate::files::mtime_ns(&stat_a), json!({"ready":true,"kind":"none"}).to_string()],
        ).unwrap();
        let page = crate::archive_api::execute(&mut engine, "review-page", json!({"vid":"v-a"})).unwrap();
        let row = page["rows"].as_array().unwrap().iter().find(|r| r["vid"] == "v-a").unwrap();
        let op_qc = uuid::Uuid::new_v4().to_string();
        crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": op_qc,
                "vids": ["v-a"],
                "creator": "Alice",
                "source": "review",
                "review_session":page["session"], "review_tokens":{"v-a":row["review_token"]},
                "fingerprints": {"v-a": {"path": src_a, "size": stat_a.len(), "mtime_ns": files::mtime_ns(&stat_a)}}
            }),
        )
        .unwrap();
        assert!(row_bytes(&config, &op_qc) < 64 * 1024);

        // 2. archive-apply
        let prev = crate::archive::preview(&config).unwrap();
        let op_arch = uuid::Uuid::new_v4().to_string();
        crate::archive_api::execute(
            &mut engine,
            "archive-apply",
            json!({
                "operation_id": op_arch,
                "vids": ["v-a"],
                "row_versions": {"v-a": prev["row_versions"]["v-a"]},
            }),
        )
        .unwrap();
        assert!(row_bytes(&config, &op_arch) < 64 * 1024);

        // 3. auto-watermark-apply
        let aw_prev = crate::archive_api::execute(&mut engine, "auto-watermark-preview", json!({})).unwrap();
        let item_b = &aw_prev["groups"][0]["items"][0];
        let op_auto = uuid::Uuid::new_v4().to_string();
        crate::archive_api::execute(
            &mut engine,
            "auto-watermark-apply",
            json!({
                "operation_id": op_auto,
                "version": aw_prev["version"],
                "items": [{
                    "vid": item_b["vid"],
                    "person": "Alice",
                    "path": item_b["path"],
                    "size": item_b["size"],
                    "mtime_ns": item_b["mtime_ns"],
                }]
            }),
        )
        .unwrap();
        assert!(row_bytes(&config, &op_auto) < 64 * 1024);

        // 4. analysis-publish (~5 MB report.json)
        let state = analysis_state(&config).unwrap();
        let op_pub = uuid::Uuid::new_v4().to_string();
        execute(
            &mut engine,
            "analysis-publish",
            json!({
                "operation_id": op_pub,
                "version": state["version"],
                "outputs": {
                    "report.json": report_5mb
                }
            }),
        )
        .unwrap();
        assert!(row_bytes(&config, &op_pub) < 64 * 1024);
        assert!(
            !metadata::artifact_dir(&config, &op_pub).exists(),
            "staged artifacts must be cleaned up after commit"
        );

        // 5. rejected analysis-publish also cleans up staged artifacts
        let op_pub_bad = uuid::Uuid::new_v4().to_string();
        let err = execute(
            &mut engine,
            "analysis-publish",
            json!({
                "operation_id": op_pub_bad,
                "version": "stale-version",
                "outputs": {
                    "report.json": {"identities": []}
                }
            }),
        )
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert!(!metadata::artifact_dir(&config, &op_pub_bad).exists());

        // 6. health-start + health-finish with >100 KB incoming records
        let op_hstart = uuid::Uuid::new_v4().to_string();
        execute(
            &mut engine,
            "health-start",
            json!({"operation_id": op_hstart, "run_id": "run-budget"}),
        )
        .unwrap();
        let mut fake_records = serde_json::Map::new();
        let rec_pad = "r".repeat(200);
        for i in 0..800 {
            fake_records.insert(
                format!("hv-{i}"),
                json!({"path": format!("/missing/{i}.mp4"), "fingerprint": "x", "material": "y", "status": "healthy", "pad": rec_pad}),
            );
        }
        let op_hfin = uuid::Uuid::new_v4().to_string();
        execute(
            &mut engine,
            "health-finish",
            json!({
                "operation_id": op_hfin,
                "run_id": "run-budget",
                "result": {
                    "probed": 800,
                    "waiting": 0,
                    "records": Value::Object(fake_records),
                }
            }),
        )
        .unwrap();
        assert!(row_bytes(&config, &op_hfin) < 64 * 1024);
        assert!(!metadata::artifact_dir(&config, &op_hfin).exists());

        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn analysis_state_reads_scan_dirs_once_and_preserves_custom_scan_dirs() {
        let root = std::env::temp_dir().join(format!("face-scan-dirs-hoist-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Alice")).unwrap();
        fs::create_dir_all(media.join("jav")).unwrap();
        fs::create_dir_all(media.join("unlisted")).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let base = root.join("base");
        let media = root.join("media");

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };

        let faces = rusqlite::Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT);
                 CREATE TABLE faces(vid TEXT, thumb TEXT, emb BLOB);",
            )
            .unwrap();

        let mut in_scope_vids = Vec::new();
        for i in 0..10 {
            let file = media.join(format!("pikpak/p_{i}.mp4"));
            fs::write(&file, format!("p{i}").as_bytes()).unwrap();
            let vid = format!("v-pikpak-{i}");
            faces
                .execute(
                    "INSERT INTO videos VALUES(?, ?)",
                    rusqlite::params![vid, file.to_string_lossy().as_ref()],
                )
                .unwrap();
            in_scope_vids.push(vid);
        }
        let mut jav_vids = Vec::new();
        for i in 0..5 {
            let file = media.join(format!("jav/j_{i}.mp4"));
            fs::write(&file, format!("j{i}").as_bytes()).unwrap();
            let vid = format!("v-jav-{i}");
            faces
                .execute(
                    "INSERT INTO videos VALUES(?, ?)",
                    rusqlite::params![vid, file.to_string_lossy().as_ref()],
                )
                .unwrap();
            jav_vids.push(vid.clone());
            in_scope_vids.push(vid);
        }
        let alice_file = media.join("pikpak/creators/Alice/a0.mp4");
        fs::write(&alice_file, b"alice").unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v-alice', ?)",
                [alice_file.to_string_lossy().as_ref()],
            )
            .unwrap();
        in_scope_vids.push("v-alice".to_string());

        let missing_file = media.join("pikpak/missing.mp4");
        faces
            .execute(
                "INSERT INTO videos VALUES('v-missing', ?)",
                [missing_file.to_string_lossy().as_ref()],
            )
            .unwrap();
        in_scope_vids.push("v-missing".to_string());

        let unlisted_file = media.join("unlisted/u0.mp4");
        fs::write(&unlisted_file, b"unlisted").unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v-unlisted', ?)",
                [unlisted_file.to_string_lossy().as_ref()],
            )
            .unwrap();

        let stale_override_old = media.join("pikpak/stale_override.mp4");
        let override_jav = media.join("jav/override.mp4");
        fs::write(&override_jav, b"override").unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v-override', ?)",
                [stale_override_old.to_string_lossy().as_ref()],
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos VALUES('v-extra-pikpak', ?)",
                [media.join("pikpak/p_0.mp4").to_string_lossy().as_ref()],
            )
            .unwrap();
        in_scope_vids.push("v-override".to_string());
        drop(faces);

        fs::write(
            base.join("video-path-overrides.json"),
            serde_json::to_string(&json!({
                "v-override": override_jav.to_string_lossy()
            }))
            .unwrap(),
        )
        .unwrap();

        let pconn = rusqlite::Connection::open(base.join("processing/processing.db")).unwrap();
        pconn
            .execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE tasks(vid TEXT PRIMARY KEY, path TEXT NOT NULL DEFAULT '', manual INTEGER NOT NULL DEFAULT 0, deferred INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '');",
            )
            .unwrap();
        pconn
            .execute(
                "INSERT INTO settings VALUES('scan_dirs', ?)",
                [json!(["pikpak", "jav"]).to_string()],
            )
            .unwrap();

        review::reset_read_scan_dirs_calls();
        review::HISTORY_READS.set(0);
        let s1 = analysis_state(&config).unwrap();
        assert_eq!(review::HISTORY_READS.get(), 1);
        assert_eq!(review::read_scan_dirs_calls(), 1);

        review::reset_read_scan_dirs_calls();
        let mat = MaterialReader::new(&config)
            .unwrap()
            .state(&config, &json!({"people": [], "vids": in_scope_vids, "watermark_keys": []}))
            .unwrap();
        assert_eq!(review::read_scan_dirs_calls(), 1);
        assert!(mat["version"].as_str().is_some());

        let engine = Engine::new(config.clone()).unwrap();
        review::reset_read_scan_dirs_calls();
        let ref_state = crate::processing_scheduler::reference_state(&engine).unwrap();
        assert!(review::read_scan_dirs_calls() <= 2);
        assert_eq!(ref_state["input_version"], s1["version"]);
        drop(engine);

        pconn
            .execute(
                "UPDATE settings SET value=? WHERE key='scan_dirs'",
                [json!(["pikpak"]).to_string()],
            )
            .unwrap();
        drop(pconn);

        review::reset_read_scan_dirs_calls();
        let s2 = analysis_state(&config).unwrap();
        assert_eq!(review::read_scan_dirs_calls(), 1);
        assert_ne!(s1["version"], s2["version"]);

        fs::write(
            base.join("integration-queue.json"),
            serde_json::to_string(&json!([{"vid": jav_vids[0], "creator": "Alice"}])).unwrap(),
        )
        .unwrap();
        review::reset_read_scan_dirs_calls();
        let err = analysis_state(&config).unwrap_err();
        assert_eq!(review::read_scan_dirs_calls(), 1);
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "outside_media_scope");

        fs::remove_dir_all(root).unwrap();
    }
}
