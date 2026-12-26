//! Entity-scoped metadata delta engine (`MetadataStore` + `JsonRecordStore`).
//!
//! Keeps all 21 native-owned JSON documents on disk as the canonical store for
//! external readers while performing target-state idempotent record-level reads,
//! precondition checks, patches, and symmetric rollbacks.

#![allow(dead_code)]

use crate::{
    config::Config,
    db, files, metadata,
    model::{Error, OperationError, Result, is_channel_row},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const MANUAL_LINKS_VERSION: i64 = 1;
const EXTERNAL_LINKS_SOURCE: &str = "nv-pu-sa";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonKind {
    Creator,
    Channel,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PersonKey {
    pub kind: PersonKind,
    pub name: String,
}

impl PersonKey {
    pub fn creator(name: impl Into<String>) -> Self {
        Self {
            kind: PersonKind::Creator,
            name: name.into(),
        }
    }

    pub fn channel(name: impl Into<String>) -> Self {
        Self {
            kind: PersonKind::Channel,
            name: name.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalDoc {
    AnalysisPublish,
    HealthFinish,
}

impl GlobalDoc {
    pub fn docs(self) -> &'static [DocId] {
        match self {
            Self::AnalysisPublish => &[
                DocId::Report,
                DocId::ClaimsDetail,
                DocId::Clusters,
                DocId::Promoted,
            ],
            Self::HealthFinish => &[DocId::VideoHealth, DocId::VideoHealthReports],
        }
    }
}

/// Entity-level footprint used instead of global workspace/directory snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityScope {
    pub vids: BTreeSet<String>,
    pub paths: BTreeSet<PathBuf>,
    pub staged_paths: BTreeSet<PathBuf>,
    pub people: BTreeSet<PersonKey>,
    pub global_docs: BTreeSet<GlobalDoc>,
}

impl EntityScope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.vids.is_empty()
            && self.paths.is_empty()
            && self.staged_paths.is_empty()
            && self.people.is_empty()
            && self.global_docs.is_empty()
    }

    pub fn intersects(&self, other: &Self) -> bool {
        !self.vids.is_disjoint(&other.vids)
            || !self.paths.is_disjoint(&other.paths)
            || !self.staged_paths.is_disjoint(&other.staged_paths)
            || !self.people.is_disjoint(&other.people)
            || !self.global_docs.is_disjoint(&other.global_docs)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePrecondition {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
}

/// All 21 native-owned JSON documents under `config.base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocId {
    PeopleDeleted,
    Report,
    ClaimsDetail,
    Clusters,
    IntegrationQueue,
    ArchiveHistory,
    PeopleManual,
    ChannelsManual,
    TemplateOverrides,
    WatermarkMappings,
    WatermarkResults,
    PersonRejections,
    VideoPathOverrides,
    PersonRenames,
    ManualLinks,
    ReviewedLinks,
    StagingOrigins,
    ReviewDecisions,
    VideoHealth,
    VideoHealthReports,
    Promoted,
}

impl DocId {
    pub const ALL: [DocId; 21] = [
        Self::PeopleDeleted,
        Self::Report,
        Self::ClaimsDetail,
        Self::Clusters,
        Self::IntegrationQueue,
        Self::ArchiveHistory,
        Self::PeopleManual,
        Self::ChannelsManual,
        Self::TemplateOverrides,
        Self::WatermarkMappings,
        Self::WatermarkResults,
        Self::PersonRejections,
        Self::VideoPathOverrides,
        Self::PersonRenames,
        Self::ManualLinks,
        Self::ReviewedLinks,
        Self::StagingOrigins,
        Self::ReviewDecisions,
        Self::VideoHealth,
        Self::VideoHealthReports,
        Self::Promoted,
    ];

    pub fn rel_path(self) -> &'static str {
        match self {
            Self::PeopleDeleted => "people-deleted.json",
            Self::Report => "report.json",
            Self::ClaimsDetail => "claims-detail.json",
            Self::Clusters => "clusters.json",
            Self::IntegrationQueue => "integration-queue.json",
            Self::ArchiveHistory => "archive-history.json",
            Self::PeopleManual => "people-manual.json",
            Self::ChannelsManual => "channels-manual.json",
            Self::TemplateOverrides => "template-overrides.json",
            Self::WatermarkMappings => "watermarks/mappings.json",
            Self::WatermarkResults => "watermarks/results.json",
            Self::PersonRejections => "person-rejections.json",
            Self::VideoPathOverrides => "video-path-overrides.json",
            Self::PersonRenames => "person-renames.json",
            Self::ManualLinks => "external-profiles/manual-links.json",
            Self::ReviewedLinks => "external-profiles/reviewed-links.json",
            Self::StagingOrigins => "staging-origins.json",
            Self::ReviewDecisions => "review-decisions.json",
            Self::VideoHealth => "video-health.json",
            Self::VideoHealthReports => "video-health-reports.json",
            Self::Promoted => "promoted.json",
        }
    }

    pub fn from_rel_path(path: &str) -> Option<Self> {
        let normalized = path
            .trim()
            .trim_start_matches("./")
            .trim_start_matches(".\\")
            .replace('\\', "/");
        Self::ALL.into_iter().find(|doc| doc.rel_path() == normalized)
    }

    pub fn path(self, base: &Path) -> PathBuf {
        base.join(self.rel_path())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RecordKey {
    QueueRows(String),
    LegacyRejection(String),
    Vid(String),
    ArchiveEntry { vid: String, op_id: String },
    Person(PersonKey),
    StagedPath(String),
    WatermarkHandle(String),
    PersonVid { person: String, vid: String },
    PersonAccount { person: String, account_key: String },
    LegacyCluster(usize),
    ClusterId(String),
    ClusterVid { cid: String, vid: String },
    VideoHealthHeader,
    WholeArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordDelta {
    pub doc: DocId,
    pub key: RecordKey,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordPrecondition {
    JsonRecord {
        doc: DocId,
        key: RecordKey,
        expected_digest: Option<String>,
    },
    PersonDirListing {
        person: PersonKey,
        listing_digest: String,
    },
    PersonQueuedVids {
        person: PersonKey,
        vids_digest: String,
    },
    TargetAbsent {
        path: PathBuf,
    },
    PeachAsset {
        path: PathBuf,
        expected_digest: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityPreconditionSet {
    pub scope: EntityScope,
    pub files: Vec<FilePrecondition>,
    pub records: Vec<RecordPrecondition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictDetail {
    pub http_status: u16,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<RecordKey>,
    pub retryable: bool,
}

impl ConflictDetail {
    pub fn into_error(self) -> Error {
        Error {
            code: self.code,
            error: self.message,
            status: self.http_status,
            path: self.path,
            step: None,
            mutation_outcome: None,
        }
    }

    pub fn into_operation_error(self) -> OperationError {
        OperationError {
            http_status: self.http_status,
            code: self.code,
            message: self.message,
            path: self.path,
            vid: self.vid,
            conflicting_op_id: None,
            retryable: self.retryable,
        }
    }

    fn from_error(err: Error, doc: Option<DocId>, key: Option<RecordKey>) -> Self {
        let vid = key.as_ref().and_then(record_key_vid);
        let op = OperationError::from_error(&err);
        Self {
            http_status: op.http_status,
            code: op.code,
            message: op.message,
            path: op.path,
            vid,
            doc,
            key,
            retryable: op.retryable,
        }
    }
}

/// Trait seam decoupling command execution and concurrency from underlying storage format.
pub trait MetadataStore: Send + Sync {
    fn read_record(&self, doc: DocId, key: &RecordKey) -> Result<Option<Value>>;
    fn record_digest(&self, doc: DocId, key: &RecordKey) -> Result<Option<String>>;
    fn check_preconditions(
        &self,
        set: &EntityPreconditionSet,
    ) -> std::result::Result<(), ConflictDetail>;
    fn compute_person_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
    ) -> Result<Vec<RecordDelta>>;
    /// Target-state idempotent: `current == after -> Ok`; `current == before -> write after`; else conflict.
    fn apply_deltas(&self, op_id: &str, deltas: &[RecordDelta]) -> Result<()>;
    /// Symmetric inverse: iterates in reverse swapping `(before, after)` with identical idempotency.
    fn rollback_deltas(&self, op_id: &str, deltas: &[RecordDelta]) -> Result<()>;
}

/// Record-level JSON patch store backed directly by the 21 files under `config.base`.
pub struct JsonRecordStore {
    config: Config,
}

impl JsonRecordStore {
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Capture file identity and mtime for `FilePrecondition`. Rejects symlinks and non-files.
    pub fn file_precondition(&self, path: &Path) -> Result<FilePrecondition> {
        let stat = fs::symlink_metadata(path).map_err(|e| Error::from(e).at(path_str(path)))?;
        if stat.file_type().is_symlink() || !stat.is_file() {
            return Err(Error::conflict("源文件不是常规文件或为符号链接").at(path_str(path)));
        }
        Ok(metadata_to_precondition(path, &stat))
    }

    /// Deterministic directory listing digest for `PersonDirListing` precondition checks.
    pub fn person_dir_listing_digest(&self, person: &PersonKey) -> Result<String> {
        let dir = self.person_root(person);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(canonical_digest(&json!({"exists": false})));
            }
            Err(e) => return Err(Error::from(e).at(path_str(&dir))),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::conflict("人物目录不能是符号链接").at(path_str(&dir)));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(Error::conflict("人物目录路径不是文件夹").at(path_str(&dir)));
            }
            Ok(_) => {}
        }
        if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
            let mut exact = false;
            match fs::read_dir(parent) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry.map_err(|e| Error::from(e).at(path_str(parent)))?;
                        if entry.file_name() == name {
                            exact = true;
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Ok(canonical_digest(&json!({"exists": false})));
                }
                Err(e) => return Err(Error::from(e).at(path_str(parent))),
            }
            if !exact {
                return Ok(canonical_digest(&json!({"exists": false})));
            }
        }

        let mut entries = Vec::<(String, u64, String)>::new();
        collect_dir_listing(&dir, &dir, &mut entries)?;
        entries.sort();
        let rows: Vec<Value> = entries
            .into_iter()
            .map(|(rel, size, mtime_ns)| json!({"rel": rel, "size": size, "mtime_ns": mtime_ns}))
            .collect();
        Ok(canonical_digest(&json!({"exists": true, "entries": rows})))
    }

    /// Sorted queued video IDs digest referencing `person` in `integration-queue.json`.
    pub fn person_queued_vids_digest(&self, person: &PersonKey) -> Result<String> {
        let doc = self.load_doc(DocId::IntegrationQueue)?;
        let vids: BTreeSet<String> = match doc.as_ref() {
            None => BTreeSet::new(),
            Some(val) => {
                let arr = val
                    .as_array()
                    .ok_or_else(|| contract_error(DocId::IntegrationQueue, &self.config.base))?;
                let mut set = BTreeSet::new();
                for row in arr {
                    let obj = row.as_object().ok_or_else(|| {
                        contract_error(DocId::IntegrationQueue, &self.config.base)
                    })?;
                    let row_val = Value::Object(obj.clone());
                    let kind_matches = match person.kind {
                        PersonKind::Channel => is_channel_row(&row_val),
                        PersonKind::Creator => !is_channel_row(&row_val),
                    };
                    if kind_matches
                        && obj.get("creator").and_then(Value::as_str) == Some(person.name.as_str())
                        && let Some(vid) = obj.get("vid").and_then(Value::as_str)
                    {
                        set.insert(vid.to_owned());
                    }
                }
                set
            }
        };
        Ok(canonical_digest(&json!(vids.into_iter().collect::<Vec<_>>())))
    }

    /// Canonical digest of the Peach `ledger.db` asset + `asset_entity` rows for `path`.
    pub fn peach_asset_digest(&self, path: &Path) -> Result<Option<String>> {
        if !self.config.ledger.exists() {
            return Ok(None);
        }
        let conn = db::open_readonly(&self.config.ledger)?;
        let win_path = metadata::win(&self.config, &path.display().to_string());
        let assets = db::rows(
            &conn,
            "SELECT * FROM asset WHERE path = ? ORDER BY id",
            [&win_path],
        )?;
        if assets.is_empty() {
            return Ok(None);
        }
        let mut links = Vec::new();
        for asset in &assets {
            let aid = db::integer(&asset["id"])?;
            let rows = db::rows(
                &conn,
                "SELECT * FROM asset_entity WHERE asset_id = ? ORDER BY entity_id, role, source",
                [aid],
            )?;
            links.extend(rows);
        }
        Ok(Some(canonical_digest(&json!({
            "assets": assets,
            "links": links,
        }))))
    }

    fn person_root(&self, person: &PersonKey) -> PathBuf {
        match person.kind {
            PersonKind::Creator => self.config.creators().join(&person.name),
            PersonKind::Channel => self.config.channels().join(&person.name),
        }
    }

    fn doc_path(&self, doc: DocId) -> PathBuf {
        doc.path(&self.config.base)
    }

    /// Verify relative ancestor directories and file path inside `config.base` contain no symlinks.
    fn check_doc_no_symlinks(&self, doc: DocId) -> Result<()> {
        if self
            .config
            .base
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(Error::conflict("元数据根目录不能是符号链接")
                .at(path_str(&self.config.base)));
        }
        let mut cur = self.config.base.clone();
        let rel = Path::new(doc.rel_path());
        for comp in rel.components() {
            if let Component::Normal(seg) = comp {
                cur.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    return Err(Error::conflict("元数据不能是符号链接").at(path_str(&cur)));
                }
            }
        }
        Ok(())
    }

    fn ensure_parent_dirs(&self, doc: DocId) -> Result<()> {
        self.check_doc_no_symlinks(doc)?;
        let mut cur = self.config.base.clone();
        let rel = Path::new(doc.rel_path());
        if let Some(parent) = rel.parent() {
            for comp in parent.components() {
                if let Component::Normal(seg) = comp {
                    cur.push(seg);
                    match fs::symlink_metadata(&cur) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            return Err(
                                Error::conflict("元数据目录不能是符号链接").at(path_str(&cur))
                            );
                        }
                        Ok(meta) if !meta.is_dir() => {
                            return Err(Error::new(
                                503,
                                "metadata_contract",
                                "元数据父路径不是目录",
                            )
                            .at(path_str(&cur)));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {
                            fs::create_dir(&cur).map_err(|err| Error::from(err).at(path_str(&cur)))?;
                        }
                        Err(e) => return Err(Error::from(e).at(path_str(&cur))),
                    }
                }
            }
        }
        Ok(())
    }

    fn load_doc(&self, doc: DocId) -> Result<Option<Value>> {
        self.check_doc_no_symlinks(doc)?;
        let path = self.doc_path(doc);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::from(e).at(path_str(&path))),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::conflict("元数据不能是符号链接").at(path_str(&path)));
                }
                if meta.len() > MAX_METADATA_BYTES {
                    return Err(Error::new(
                        413,
                        "metadata_limit",
                        "元数据超过单文档 64 MiB 安全限制",
                    )
                    .at(path_str(&path)));
                }
            }
        }
        let Some(raw) = files::read_optional(&path)? else {
            return Ok(None);
        };
        let value: Value = serde_json::from_str(&raw).map_err(|e| Error::from(e).at(path_str(&path)))?;
        validate_doc_shape(doc, &value, &self.config.base)?;
        Ok(Some(value))
    }

    fn write_doc(&self, doc: DocId, value: Option<&Value>, before_write: &mut impl FnMut(DocId, &[u8]) -> Result<()>) -> Result<()> {
        let path = self.doc_path(doc);
        match value {
            Some(v) => {
                validate_doc_shape(doc, v, &self.config.base)?;
                self.ensure_parent_dirs(doc)?;
                let mut bytes = serde_json::to_vec_pretty(v)?;
                bytes.push(b'\n');
                before_write(doc, &bytes)?;
                files::atomic_write(&path, &bytes)
            }
            None => {
                self.check_doc_no_symlinks(doc)?;
                match fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(Error::from(e).at(path_str(&path))),
                }
            }
        }
    }

    pub(crate) fn run_deltas(
        &self, deltas: &[RecordDelta], forward: bool,
        mut before_write: impl FnMut(DocId, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }

        // Phase 1: Validate and load every referenced document upfront without writing anything.
        let mut docs = BTreeMap::<DocId, Option<Value>>::new();
        for delta in deltas {
            if !docs.contains_key(&delta.doc) {
                docs.insert(delta.doc, self.load_doc(delta.doc)?);
            }
        }

        let mut dirty = BTreeSet::<DocId>::new();
        let iter: Box<dyn Iterator<Item = &RecordDelta>> = if forward {
            Box::new(deltas.iter())
        } else {
            Box::new(deltas.iter().rev())
        };

        // Phase 2: Verify target-state idempotency and mutate only in-memory copies.
        for delta in iter {
            let (expected_before, target_after) = if forward {
                (delta.before.as_ref(), delta.after.as_ref())
            } else {
                (delta.after.as_ref(), delta.before.as_ref())
            };

            let state = docs
                .get_mut(&delta.doc)
                .expect("every delta doc preloaded into working map");
            let current = get_record(state.as_ref(), delta.doc, &delta.key, &self.config.base)?;

            if canonical_opt_eq(current.as_ref(), target_after) {
                continue;
            }
            if !canonical_opt_eq(current.as_ref(), expected_before) {
                return Err(Error::conflict(format!(
                    "元数据记录 {} 在 {} 上发生并发漂移，拒绝部分写入",
                    describe_key(&delta.key),
                    delta.doc.rel_path()
                ))
                .at(path_str(&self.doc_path(delta.doc))));
            }

            set_record(state, delta.doc, &delta.key, target_after.cloned(), &self.config.base)?;
            dirty.insert(delta.doc);
        }

        // Phase 3: Flush strictly the dirty documents atomically.
        for doc in dirty {
            let val = docs.get(&doc).and_then(|v| v.as_ref());
            self.write_doc(doc, val, &mut before_write)?;
        }

        Ok(())
    }
}

impl MetadataStore for JsonRecordStore {
    fn read_record(&self, doc: DocId, key: &RecordKey) -> Result<Option<Value>> {
        let state = self.load_doc(doc)?;
        get_record(state.as_ref(), doc, key, &self.config.base)
    }

    fn record_digest(&self, doc: DocId, key: &RecordKey) -> Result<Option<String>> {
        Ok(self.read_record(doc, key)?.as_ref().map(canonical_digest))
    }

    fn check_preconditions(
        &self,
        set: &EntityPreconditionSet,
    ) -> std::result::Result<(), ConflictDetail> {
        for file in &set.files {
            let p = path_str(&file.path);
            let stat = fs::symlink_metadata(&file.path).map_err(|e| ConflictDetail {
                http_status: 409,
                code: "source_changed".into(),
                message: if e.kind() == ErrorKind::NotFound {
                    "源文件已被其他操作移走或删除".into()
                } else {
                    format!("无法读取源文件状态: {e}")
                },
                path: Some(p.clone()),
                vid: None,
                doc: None,
                key: None,
                retryable: false,
            })?;
            if stat.file_type().is_symlink() || !stat.is_file() {
                return Err(ConflictDetail {
                    http_status: 409,
                    code: "source_changed".into(),
                    message: "源文件已变为非常规文件或符号链接".into(),
                    path: Some(p),
                    vid: None,
                    doc: None,
                    key: None,
                    retryable: false,
                });
            }
            let current = metadata_to_precondition(&file.path, &stat);
            if &current != file {
                return Err(ConflictDetail {
                    http_status: 409,
                    code: "source_changed".into(),
                    message: "源文件已被修改或替换".into(),
                    path: Some(p),
                    vid: None,
                    doc: None,
                    key: None,
                    retryable: false,
                });
            }
        }

        for rec in &set.records {
            match rec {
                RecordPrecondition::JsonRecord {
                    doc,
                    key,
                    expected_digest,
                } => {
                    let actual = self
                        .record_digest(*doc, key)
                        .map_err(|e| ConflictDetail::from_error(e, Some(*doc), Some(key.clone())))?;
                    if &actual != expected_digest {
                        return Err(ConflictDetail {
                            http_status: 409,
                            code: "record_changed".into(),
                            message: format!(
                                "元数据记录 {} ({}) 已被其他操作更新",
                                doc.rel_path(),
                                describe_key(key)
                            ),
                            path: Some(path_str(&self.doc_path(*doc))),
                            vid: record_key_vid(key),
                            doc: Some(*doc),
                            key: Some(key.clone()),
                            retryable: false,
                        });
                    }
                }
                RecordPrecondition::PersonDirListing {
                    person,
                    listing_digest,
                } => {
                    let actual = self
                        .person_dir_listing_digest(person)
                        .map_err(|e| ConflictDetail::from_error(e, None, None))?;
                    if &actual != listing_digest {
                        return Err(ConflictDetail {
                            http_status: 409,
                            code: "person_directory_changed".into(),
                            message: format!("人物目录 {} 内容已发生变化", person.name),
                            path: Some(path_str(&self.person_root(person))),
                            vid: None,
                            doc: None,
                            key: Some(RecordKey::Person(person.clone())),
                            retryable: false,
                        });
                    }
                }
                RecordPrecondition::PersonQueuedVids {
                    person,
                    vids_digest,
                } => {
                    let actual = self
                        .person_queued_vids_digest(person)
                        .map_err(|e| ConflictDetail::from_error(e, Some(DocId::IntegrationQueue), None))?;
                    if &actual != vids_digest {
                        return Err(ConflictDetail {
                            http_status: 409,
                            code: "person_references_changed".into(),
                            message: format!("待归档队列中引用 {} 的视频集合已变化", person.name),
                            path: Some(path_str(&self.doc_path(DocId::IntegrationQueue))),
                            vid: None,
                            doc: Some(DocId::IntegrationQueue),
                            key: Some(RecordKey::Person(person.clone())),
                            retryable: false,
                        });
                    }
                }
                RecordPrecondition::TargetAbsent { path } => {
                    match fs::symlink_metadata(path) {
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Ok(_) => {
                            return Err(ConflictDetail {
                                http_status: 409,
                                code: "target_exists".into(),
                                message: "目标路径已存在文件或目录".into(),
                                path: Some(path_str(path)),
                                vid: None,
                                doc: None,
                                key: None,
                                retryable: false,
                            });
                        }
                        Err(e) => {
                            return Err(ConflictDetail::from_error(
                                Error::from(e).at(path_str(path)),
                                None,
                                None,
                            ));
                        }
                    }
                }
                RecordPrecondition::PeachAsset {
                    path,
                    expected_digest,
                } => {
                    let actual = self
                        .peach_asset_digest(path)
                        .map_err(|e| ConflictDetail::from_error(e, None, None))?;
                    if &actual != expected_digest {
                        return Err(ConflictDetail {
                            http_status: 409,
                            code: "peach_asset_changed".into(),
                            message: "Peach 账本对应资产状态已变化".into(),
                            path: Some(path_str(path)),
                            vid: None,
                            doc: None,
                            key: None,
                            retryable: false,
                        });
                    }
                }
            }
        }

        Ok(())
    }

    fn compute_person_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
    ) -> Result<Vec<RecordDelta>> {
        if let Some(target) = to {
            if target.kind != from.kind {
                return Err(Error::new(400, "invalid_request", "跨类型人物/频道不能合并或改名"));
            }
            if target.name == from.name {
                return Err(Error::new(400, "invalid_request", "源名称与目标名称不能相同"));
            }
        }

        let mut deltas = Vec::new();
        match from.kind {
            PersonKind::Channel => {
                self.collect_channels_manual_deltas(from, to, &mut deltas)?;
                self.collect_queue_person_deltas(from, to, &mut deltas)?;
            }
            PersonKind::Creator => {
                self.collect_people_manual_deltas(from, to, &mut deltas)?;
                self.collect_template_override_deltas(from, to, &mut deltas)?;
                self.collect_person_rename_deltas(from, to, &mut deltas)?;
                self.collect_watermark_mapping_deltas(from, to, &mut deltas)?;
                self.collect_person_rejection_deltas(from, to, &mut deltas)?;
                self.collect_external_link_deltas(DocId::ManualLinks, from, to, &mut deltas)?;
                self.collect_external_link_deltas(DocId::ReviewedLinks, from, to, &mut deltas)?;
                self.collect_queue_person_deltas(from, to, &mut deltas)?;
                self.collect_claims_person_deltas(from, to, &mut deltas)?;
                self.collect_report_person_deltas(from, to, &mut deltas)?;
            }
        }
        Ok(deltas)
    }

    fn apply_deltas(&self, _op_id: &str, deltas: &[RecordDelta]) -> Result<()> {
        self.run_deltas(deltas, true, |_, _| Ok(()))
    }

    fn rollback_deltas(&self, _op_id: &str, deltas: &[RecordDelta]) -> Result<()> {
        self.run_deltas(deltas, false, |_, _| Ok(()))
    }
}

impl JsonRecordStore {
    pub fn load_doc_opt(&self, doc: DocId) -> Result<Option<Value>> {
        self.load_doc(doc)
    }

    /// Pre-check that every record delta's on-disk record still equals either
    /// `before` or `after` without mutating any document.
    pub fn inspect_deltas(&self, deltas: &[RecordDelta]) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }
        let mut docs = BTreeMap::<DocId, Option<Value>>::new();
        for delta in deltas {
            if !docs.contains_key(&delta.doc) {
                docs.insert(delta.doc, self.load_doc(delta.doc)?);
            }
        }
        for delta in deltas {
            let state = docs
                .get(&delta.doc)
                .expect("every delta doc preloaded into working map");
            let current = get_record(state.as_ref(), delta.doc, &delta.key, &self.config.base)?;
            if !canonical_opt_eq(current.as_ref(), delta.before.as_ref())
                && !canonical_opt_eq(current.as_ref(), delta.after.as_ref())
            {
                return Err(Error::conflict(format!(
                    "元数据记录 {} 在 {} 上发生并发漂移",
                    describe_key(&delta.key),
                    delta.doc.rel_path()
                ))
                .at(path_str(&self.doc_path(delta.doc))));
            }
        }
        Ok(())
    }

    fn collect_channels_manual_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        if let Some(row) = self.read_record(DocId::ChannelsManual, &RecordKey::Person(from.clone()))? {
            out.push(RecordDelta {
                doc: DocId::ChannelsManual,
                key: RecordKey::Person(from.clone()),
                before: Some(row.clone()),
                after: None,
            });
            if let Some(target) = to
                && self
                    .read_record(DocId::ChannelsManual, &RecordKey::Person(target.clone()))?
                    .is_none()
            {
                let mut moved = row;
                if let Some(obj) = moved.as_object_mut() {
                    obj.insert("name".into(), json!(target.name));
                }
                out.push(RecordDelta {
                    doc: DocId::ChannelsManual,
                    key: RecordKey::Person(target.clone()),
                    before: None,
                    after: Some(moved),
                });
            }
        }
        Ok(())
    }

    fn collect_people_manual_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        if let Some(row) = self.read_record(DocId::PeopleManual, &RecordKey::Person(from.clone()))? {
            out.push(RecordDelta {
                doc: DocId::PeopleManual,
                key: RecordKey::Person(from.clone()),
                before: Some(row.clone()),
                after: None,
            });
            if let Some(target) = to
                && self
                    .read_record(DocId::PeopleManual, &RecordKey::Person(target.clone()))?
                    .is_none()
            {
                let mut moved = row;
                if let Some(obj) = moved.as_object_mut() {
                    obj.insert("name".into(), json!(target.name));
                }
                out.push(RecordDelta {
                    doc: DocId::PeopleManual,
                    key: RecordKey::Person(target.clone()),
                    before: None,
                    after: Some(moved),
                });
            }
        }
        Ok(())
    }

    fn collect_template_override_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        if let Some(val) =
            self.read_record(DocId::TemplateOverrides, &RecordKey::Person(from.clone()))?
        {
            out.push(RecordDelta {
                doc: DocId::TemplateOverrides,
                key: RecordKey::Person(from.clone()),
                before: Some(val.clone()),
                after: None,
            });
            if let Some(target) = to
                && self
                    .read_record(DocId::TemplateOverrides, &RecordKey::Person(target.clone()))?
                    .is_none()
            {
                out.push(RecordDelta {
                    doc: DocId::TemplateOverrides,
                    key: RecordKey::Person(target.clone()),
                    before: None,
                    after: Some(val),
                });
            }
        }
        Ok(())
    }

    fn collect_person_rename_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(DocId::PersonRenames)? else {
            if let Some(target) = to {
                out.push(RecordDelta {
                    doc: DocId::PersonRenames,
                    key: RecordKey::Person(from.clone()),
                    before: None,
                    after: Some(json!(target.name)),
                });
            }
            return Ok(());
        };
        let obj = doc
            .as_object()
            .ok_or_else(|| contract_error(DocId::PersonRenames, &self.config.base))?;
        let mut from_already_mapped = false;
        for (alias, dst) in obj {
            let Some(dst_str) = dst.as_str() else {
                return Err(contract_error(DocId::PersonRenames, &self.config.base));
            };
            match to {
                Some(target) => {
                    if alias == &from.name {
                        from_already_mapped = true;
                        out.push(RecordDelta {
                            doc: DocId::PersonRenames,
                            key: RecordKey::Person(PersonKey::creator(alias.clone())),
                            before: Some(dst.clone()),
                            after: Some(json!(target.name)),
                        });
                    } else if dst_str == from.name {
                        out.push(RecordDelta {
                            doc: DocId::PersonRenames,
                            key: RecordKey::Person(PersonKey::creator(alias.clone())),
                            before: Some(dst.clone()),
                            after: Some(json!(target.name)),
                        });
                    }
                }
                None => {
                    if alias == &from.name || dst_str == from.name {
                        out.push(RecordDelta {
                            doc: DocId::PersonRenames,
                            key: RecordKey::Person(PersonKey::creator(alias.clone())),
                            before: Some(dst.clone()),
                            after: None,
                        });
                    }
                }
            }
        }
        if let Some(target) = to
            && !from_already_mapped
        {
            out.push(RecordDelta {
                doc: DocId::PersonRenames,
                key: RecordKey::Person(from.clone()),
                before: None,
                after: Some(json!(target.name)),
            });
        }
        Ok(())
    }

    fn collect_watermark_mapping_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(DocId::WatermarkMappings)? else {
            return Ok(());
        };
        let obj = doc
            .as_object()
            .ok_or_else(|| contract_error(DocId::WatermarkMappings, &self.config.base))?;
        for (handle, entry) in obj {
            let is_person = entry.get("kind").and_then(Value::as_str) == Some("person");
            let matches_from =
                entry.get("creator").and_then(Value::as_str) == Some(from.name.as_str());
            if !is_person || !matches_from {
                continue;
            }
            let after = match to {
                None => None,
                Some(target) => {
                    let mut next = entry.clone();
                    if let Some(m) = next.as_object_mut() {
                        m.insert("creator".into(), json!(target.name));
                    }
                    Some(next)
                }
            };
            out.push(RecordDelta {
                doc: DocId::WatermarkMappings,
                key: RecordKey::WatermarkHandle(handle.clone()),
                before: Some(entry.clone()),
                after,
            });
        }
        Ok(())
    }

    fn collect_person_rejection_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(DocId::PersonRejections)? else {
            return Ok(());
        };
        let obj = doc
            .as_object()
            .ok_or_else(|| contract_error(DocId::PersonRejections, &self.config.base))?;
        for (raw_key, val) in obj {
            let Ok(pair) = serde_json::from_str::<Vec<String>>(raw_key) else {
                continue;
            };
            if pair.len() != 2 || pair[0] != from.name {
                continue;
            }
            let vid = pair[1].clone();
            out.push(RecordDelta {
                doc: DocId::PersonRejections,
                key: RecordKey::PersonVid {
                    person: from.name.clone(),
                    vid: vid.clone(),
                },
                before: Some(val.clone()),
                after: None,
            });
            if let Some(target) = to {
                let target_raw = person_rejection_map_key(&target.name, &vid);
                if !obj.contains_key(&target_raw) {
                    let mut next = val.clone();
                    if let Some(m) = next.as_object_mut() {
                        if m.get("name").and_then(Value::as_str) == Some(from.name.as_str()) {
                            m.insert("name".into(), json!(target.name));
                        }
                        if m.get("person").and_then(Value::as_str) == Some(from.name.as_str()) {
                            m.insert("person".into(), json!(target.name));
                        }
                    }
                    out.push(RecordDelta {
                        doc: DocId::PersonRejections,
                        key: RecordKey::PersonVid {
                            person: target.name.clone(),
                            vid,
                        },
                        before: None,
                        after: Some(next),
                    });
                }
            }
        }
        Ok(())
    }

    fn collect_external_link_deltas(
        &self,
        doc_id: DocId,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(doc_id)? else {
            return Ok(());
        };
        let Some(links) = external_links_slice(&doc, doc_id, &self.config.base)? else {
            return Ok(());
        };
        let (person_field, is_nested) = match doc_id {
            DocId::ManualLinks => ("creator", true),
            DocId::ReviewedLinks => ("person", false),
            _ => return Ok(()),
        };

        let existing_target_accounts: BTreeSet<String> = if let Some(target) = to {
            links
                .iter()
                .filter_map(|row| {
                    let person = row.get(person_field).and_then(Value::as_str)?;
                    if person != target.name {
                        return None;
                    }
                    extract_account_key(row, is_nested).map(str::to_owned)
                })
                .collect()
        } else {
            BTreeSet::new()
        };

        for row in links {
            let Some(person) = row.get(person_field).and_then(Value::as_str) else {
                continue;
            };
            if person != from.name {
                continue;
            }
            let Some(account_key) = extract_account_key(row, is_nested) else {
                continue;
            };
            out.push(RecordDelta {
                doc: doc_id,
                key: RecordKey::PersonAccount {
                    person: from.name.clone(),
                    account_key: account_key.to_owned(),
                },
                before: Some(row.clone()),
                after: None,
            });
            if let Some(target) = to
                && !existing_target_accounts.contains(account_key)
            {
                let mut next = row.clone();
                if let Some(m) = next.as_object_mut() {
                    m.insert(person_field.into(), json!(target.name));
                }
                out.push(RecordDelta {
                    doc: doc_id,
                    key: RecordKey::PersonAccount {
                        person: target.name.clone(),
                        account_key: account_key.to_owned(),
                    },
                    before: None,
                    after: Some(next),
                });
            }
        }
        Ok(())
    }

    fn collect_queue_person_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(DocId::IntegrationQueue)? else {
            return Ok(());
        };
        let arr = doc
            .as_array()
            .ok_or_else(|| contract_error(DocId::IntegrationQueue, &self.config.base))?;
        for row in arr {
            let obj = row
                .as_object()
                .ok_or_else(|| contract_error(DocId::IntegrationQueue, &self.config.base))?;
            let row_val = Value::Object(obj.clone());
            let row_kind_matches = match from.kind {
                PersonKind::Channel => is_channel_row(&row_val),
                PersonKind::Creator => !is_channel_row(&row_val),
            };
            if !row_kind_matches
                || obj.get("creator").and_then(Value::as_str) != Some(from.name.as_str())
            {
                continue;
            }
            let Some(vid) = obj.get("vid").and_then(Value::as_str) else {
                continue;
            };
            let after = match to {
                None => None,
                Some(target) => {
                    let mut next = row.clone();
                    if let Some(m) = next.as_object_mut() {
                        m.insert("creator".into(), json!(target.name));
                        if m.get("suggested").and_then(Value::as_str) == Some(from.name.as_str()) {
                            m.insert("suggested".into(), json!(target.name));
                        }
                    }
                    Some(next)
                }
            };
            out.push(RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid(vid.to_owned()),
                before: Some(row.clone()),
                after,
            });
        }
        Ok(())
    }

    fn collect_claims_person_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(doc) = self.load_doc(DocId::ClaimsDetail)? else {
            return Ok(());
        };
        let arr = doc
            .as_array()
            .ok_or_else(|| contract_error(DocId::ClaimsDetail, &self.config.base))?;
        let existing_target_vids: BTreeSet<String> = if let Some(target) = to {
            arr.iter()
                .filter_map(|r| {
                    if r.get("name").and_then(Value::as_str) == Some(target.name.as_str()) {
                        r.get("vid").and_then(Value::as_str).map(str::to_owned)
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            BTreeSet::new()
        };

        for row in arr {
            if row.get("name").and_then(Value::as_str) != Some(from.name.as_str()) {
                continue;
            }
            let Some(vid) = row.get("vid").and_then(Value::as_str) else {
                continue;
            };
            out.push(RecordDelta {
                doc: DocId::ClaimsDetail,
                key: RecordKey::PersonVid {
                    person: from.name.clone(),
                    vid: vid.to_owned(),
                },
                before: Some(row.clone()),
                after: None,
            });
            if let Some(target) = to
                && !existing_target_vids.contains(vid)
            {
                let mut next = row.clone();
                if let Some(m) = next.as_object_mut() {
                    m.insert("name".into(), json!(target.name));
                }
                out.push(RecordDelta {
                    doc: DocId::ClaimsDetail,
                    key: RecordKey::PersonVid {
                        person: target.name.clone(),
                        vid: vid.to_owned(),
                    },
                    before: None,
                    after: Some(next),
                });
            }
        }
        Ok(())
    }

    fn collect_report_person_deltas(
        &self,
        from: &PersonKey,
        to: Option<&PersonKey>,
        out: &mut Vec<RecordDelta>,
    ) -> Result<()> {
        let Some(from_ident) = self.read_record(DocId::Report, &RecordKey::Person(from.clone()))?
        else {
            return Ok(());
        };
        out.push(RecordDelta {
            doc: DocId::Report,
            key: RecordKey::Person(from.clone()),
            before: Some(from_ident.clone()),
            after: None,
        });
        if let Some(target) = to {
            let existing = self.read_record(DocId::Report, &RecordKey::Person(target.clone()))?;
            match existing {
                None => {
                    let mut moved = from_ident;
                    if let Some(m) = moved.as_object_mut() {
                        m.insert("name".into(), json!(target.name));
                    }
                    out.push(RecordDelta {
                        doc: DocId::Report,
                        key: RecordKey::Person(target.clone()),
                        before: None,
                        after: Some(moved),
                    });
                }
                Some(to_ident) => {
                    let merged = merge_report_identities(&from_ident, &to_ident);
                    out.push(RecordDelta {
                        doc: DocId::Report,
                        key: RecordKey::Person(target.clone()),
                        before: Some(to_ident),
                        after: Some(merged),
                    });
                }
            }
        }
        Ok(())
    }
}

fn merge_report_identities(from_ident: &Value, to_ident: &Value) -> Value {
    let mut merged = to_ident.clone();
    let Some(obj) = merged.as_object_mut() else {
        return to_ident.clone();
    };
    let mut seen_vids = BTreeSet::<String>::new();
    let mut vids = Vec::<Value>::new();
    for src in [to_ident, from_ident] {
        if let Some(list) = src.get("vids").and_then(Value::as_array) {
            for item in list {
                let vid = item.get("vid").and_then(Value::as_str);
                match vid {
                    Some(v) if seen_vids.insert(v.to_owned()) => vids.push(item.clone()),
                    Some(_) => {}
                    None => vids.push(item.clone()),
                }
            }
        }
    }
    if !vids.is_empty() || obj.contains_key("vids") {
        obj.insert("vids".into(), Value::Array(vids));
    }
    Value::Object(obj.clone())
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

pub(crate) fn collect_vids_array_deltas<F>(
    before_obj: &Value,
    after_obj: &Value,
    doc: DocId,
    make_key: F,
) -> Option<Vec<RecordDelta>>
where
    F: Fn(&str) -> RecordKey,
{
    let (Some(orig_map), Some(next_map)) = (before_obj.as_object(), after_obj.as_object()) else {
        return None;
    };
    let non_vids_changed = orig_map
        .iter()
        .filter(|(k, _)| k.as_str() != "vids")
        .any(|(k, v)| next_map.get(k) != Some(v))
        || next_map
            .iter()
            .filter(|(k, _)| k.as_str() != "vids")
            .any(|(k, v)| orig_map.get(k) != Some(v));
    if non_vids_changed {
        return None;
    }
    let before_vids = before_obj.get("vids").and_then(Value::as_array)?;
    let after_vids = after_obj.get("vids").and_then(Value::as_array)?;
    let mut before_by_vid = BTreeMap::new();
    for item in before_vids {
        if !item.is_object() {
            return None;
        }
        let vid = item.get("vid").and_then(Value::as_str)?;
        if before_by_vid.insert(vid, item).is_some() {
            return None;
        }
    }
    let mut after_by_vid = BTreeMap::new();
    for item in after_vids {
        if !item.is_object() {
            return None;
        }
        let vid = item.get("vid").and_then(Value::as_str)?;
        if after_by_vid.insert(vid, item).is_some() {
            return None;
        }
    }
    let all_vids: BTreeSet<&str> = before_by_vid
        .keys()
        .chain(after_by_vid.keys())
        .copied()
        .collect();
    let mut deltas = Vec::new();
    for vid in all_vids {
        let before = before_by_vid.get(vid).copied();
        let after = after_by_vid.get(vid).copied();
        if before != after {
            deltas.push(RecordDelta {
                doc,
                key: make_key(vid),
                before: before.cloned(),
                after: after.cloned(),
            });
        }
    }
    Some(deltas)
}

/// Emit compact per-record deltas for path-rewriting auxiliary documents (`report.json`,
/// `claims-detail.json`, `clusters.json`, `template-overrides.json`, `watermarks/mappings.json`).
pub fn path_rewrite_record_deltas(
    config: &Config,
    plan: &crate::model::Plan,
    docs: &[DocId],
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
    if selected_vids.is_empty() && src_paths.is_empty() {
        return Ok(Vec::new());
    }

    let store = JsonRecordStore::new(config.clone());
    let mut deltas = Vec::new();

    for &doc in docs {
        match doc {
            DocId::Report => {
                if let Some(report_doc) = store.load_doc_opt(DocId::Report)?
                    && let Some(people) = report_doc.get("identities").and_then(Value::as_array)
                {
                    for person in people {
                        if !value_references_plan(person, &selected_vids, &src_paths) {
                            continue;
                        }
                        let Some(name) = person.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let transformed = metadata::transform(config, person, plan);
                        if transformed == *person {
                            continue;
                        }
                        if let Some(vid_deltas) = collect_vids_array_deltas(
                            person,
                            &transformed,
                            DocId::Report,
                            |vid| RecordKey::PersonVid {
                                person: name.to_owned(),
                                vid: vid.to_owned(),
                            },
                        ) {
                            deltas.extend(vid_deltas);
                        } else {
                            deltas.push(RecordDelta {
                                doc: DocId::Report,
                                key: RecordKey::Person(PersonKey::creator(name)),
                                before: Some(person.clone()),
                                after: Some(transformed),
                            });
                        }
                    }
                }
            }
            DocId::ClaimsDetail => {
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
                        let next = metadata::transform(config, row, plan);
                        if next == *row {
                            continue;
                        }
                        let key = match row.get("name").and_then(Value::as_str) {
                            Some(person) => RecordKey::PersonVid {
                                person: person.to_owned(),
                                vid: vid.to_owned(),
                            },
                            None => RecordKey::Vid(vid.to_owned()),
                        };
                        deltas.push(RecordDelta {
                            doc: DocId::ClaimsDetail,
                            key,
                            before: Some(row.clone()),
                            after: Some(next),
                        });
                    }
                }
            }
            DocId::Clusters => {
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
                        if transformed == *cluster {
                            continue;
                        }
                        if let Some(vid_deltas) = collect_vids_array_deltas(
                            cluster,
                            &transformed,
                            DocId::Clusters,
                            |vid| RecordKey::ClusterVid {
                                cid: cid.to_owned(),
                                vid: vid.to_owned(),
                            },
                        ) {
                            deltas.extend(vid_deltas);
                        } else {
                            deltas.push(RecordDelta {
                                doc: DocId::Clusters,
                                key: RecordKey::ClusterId(cid.to_owned()),
                                before: Some(cluster.clone()),
                                after: Some(transformed),
                            });
                        }
                    }
                }
            }
            DocId::TemplateOverrides => {
                if let Some(doc_val) = store.load_doc_opt(DocId::TemplateOverrides)?
                    && let Some(obj) = doc_val.as_object()
                {
                    for (person_name, val) in obj {
                        if !value_references_plan(val, &selected_vids, &src_paths) {
                            continue;
                        }
                        let next = metadata::transform(config, val, plan);
                        if next != *val {
                            deltas.push(RecordDelta {
                                doc: DocId::TemplateOverrides,
                                key: RecordKey::Person(PersonKey::creator(person_name)),
                                before: Some(val.clone()),
                                after: Some(next),
                            });
                        }
                    }
                }
            }
            DocId::WatermarkMappings => {
                if let Some(doc_val) = store.load_doc_opt(DocId::WatermarkMappings)?
                    && let Some(obj) = doc_val.as_object()
                {
                    for (handle, val) in obj {
                        if !value_references_plan(val, &selected_vids, &src_paths) {
                            continue;
                        }
                        let next = metadata::transform(config, val, plan);
                        if next != *val {
                            deltas.push(RecordDelta {
                                doc: DocId::WatermarkMappings,
                                key: RecordKey::WatermarkHandle(handle.clone()),
                                before: Some(val.clone()),
                                after: Some(next),
                            });
                        }
                    }
                }
            }
            _ => return Err(unsupported_key_error(doc, &RecordKey::WholeArtifact, &config.base)),
        }
    }

    Ok(deltas)
}

pub(crate) fn append_archive_history_upsert_delta(
    history_rows: &[Value],
    plan_id: &str,
    row: Value,
    seen: &mut BTreeSet<(String, String)>,
    deltas: &mut Vec<RecordDelta>,
) {
    let vid = row["vid"].as_str().unwrap_or("").to_owned();
    let mut before_same = None;
    for existing in history_rows {
        if existing["vid"] != vid {
            continue;
        }
        let ex_op = extract_archive_op_id(existing);
        if ex_op == plan_id {
            before_same = Some(existing.clone());
        } else if existing["undone"] != true && seen.insert((vid.clone(), ex_op.clone())) {
            deltas.push(RecordDelta {
                doc: DocId::ArchiveHistory,
                key: RecordKey::ArchiveEntry {
                    vid: vid.clone(),
                    op_id: ex_op,
                },
                before: Some(existing.clone()),
                after: None,
            });
        }
    }
    if seen.insert((vid.clone(), plan_id.to_owned())) {
        deltas.push(RecordDelta {
            doc: DocId::ArchiveHistory,
            key: RecordKey::ArchiveEntry {
                vid,
                op_id: plan_id.to_owned(),
            },
            before: before_same,
            after: Some(row),
        });
    }
}

pub(crate) fn append_video_path_override_deltas(
    store: &JsonRecordStore,
    vids: &[String],
    dst: &str,
    seen: &mut BTreeSet<String>,
    deltas: &mut Vec<RecordDelta>,
) -> Result<()> {
    for id in vids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let key = RecordKey::Vid(id.clone());
        let before = store.read_record(DocId::VideoPathOverrides, &key)?;
        let after = Some(json!(dst));
        if before != after {
            deltas.push(RecordDelta {
                doc: DocId::VideoPathOverrides,
                key,
                before,
                after,
            });
        }
    }
    Ok(())
}

/// Recursive key-sorted canonical SHA-256 digest (immune to `serde_json` feature flags).
pub fn canonical_digest(value: &Value) -> String {
    let mut buf = Vec::with_capacity(256);
    write_canonical_json(&mut buf, value);
    format!("{:x}", Sha256::digest(&buf))
}

pub fn canonical_opt_digest(value: Option<&Value>) -> Option<String> {
    value.map(canonical_digest)
}

fn canonical_opt_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(va), Some(vb)) => canonical_eq(va, vb),
        _ => false,
    }
}

fn canonical_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| canonical_eq(x, y))
        }
        (Value::Object(ma), Value::Object(mb)) => {
            ma.len() == mb.len()
                && ma
                    .iter()
                    .all(|(k, va)| mb.get(k).is_some_and(|vb| canonical_eq(va, vb)))
        }
        _ => false,
    }
}

fn write_canonical_json(buf: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_writer(&mut *buf, value).expect("canonical primitive serialize");
        }
        Value::Array(arr) => {
            buf.push(b'[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                write_canonical_json(buf, item);
            }
            buf.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
            buf.push(b'{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                serde_json::to_writer(&mut *buf, k).expect("canonical key serialize");
                buf.push(b':');
                write_canonical_json(buf, v);
            }
            buf.push(b'}');
        }
    }
}

fn collect_dir_listing(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, u64, String)>,
) -> Result<()> {
    let mut children = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| Error::from(e).at(path_str(dir)))? {
        let entry = entry.map_err(|e| Error::from(e).at(path_str(dir)))?;
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        let meta = fs::symlink_metadata(&child).map_err(|e| Error::from(e).at(path_str(&child)))?;
        if meta.file_type().is_symlink() {
            return Err(Error::conflict("人物目录内不能包含符号链接").at(path_str(&child)));
        }
        let rel = child
            .strip_prefix(root)
            .unwrap_or(&child)
            .to_string_lossy()
            .replace('\\', "/");
        if meta.is_dir() {
            out.push((format!("dir:{rel}"), 0, String::new()));
            collect_dir_listing(root, &child, out)?;
        } else {
            out.push((rel, meta.len(), files::mtime_ns(&meta)));
        }
    }
    Ok(())
}

fn metadata_to_precondition(path: &Path, stat: &fs::Metadata) -> FilePrecondition {
    let mtime_ns = i128::from(stat.mtime())
        .saturating_mul(1_000_000_000)
        .saturating_add(i128::from(stat.mtime_nsec()))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    FilePrecondition {
        path: path.to_path_buf(),
        dev: stat.dev(),
        ino: stat.ino(),
        size: stat.len(),
        mtime_ns,
    }
}

fn path_str(path: &Path) -> String {
    path.display().to_string()
}

fn contract_error(doc: DocId, base: &Path) -> Error {
    Error::new(503, "metadata_contract", "元数据格式不符").at(path_str(&doc.path(base)))
}

fn contract_msg(doc: DocId, base: &Path, msg: impl Into<String>) -> Error {
    Error::new(503, "metadata_contract", msg).at(path_str(&doc.path(base)))
}

fn unsupported_key_error(doc: DocId, key: &RecordKey, base: &Path) -> Error {
    Error::new(
        400,
        "invalid_request",
        format!(
            "文档 {} 不支持记录键 {:?}",
            doc.rel_path(),
            describe_key(key)
        ),
    )
    .at(path_str(&doc.path(base)))
}

fn ambiguous_key_error(doc: DocId, vid: &str, base: &Path) -> Error {
    Error::conflict(format!(
        "文档 {} 中存在多条 {} 记录，必须使用更精确的记录键",
        doc.rel_path(),
        vid
    ))
    .at(path_str(&doc.path(base)))
}

fn record_key_vid(key: &RecordKey) -> Option<String> {
    match key {
        RecordKey::Vid(v)
        | RecordKey::QueueRows(v)
        | RecordKey::ArchiveEntry { vid: v, .. }
        | RecordKey::PersonVid { vid: v, .. }
        | RecordKey::ClusterVid { vid: v, .. } => Some(v.clone()),
        _ => None,
    }
}

fn describe_key(key: &RecordKey) -> String {
    match key {
        RecordKey::Vid(v) => format!("vid:{v}"),
        RecordKey::QueueRows(v) => format!("queue_rows:{v}"),
        RecordKey::LegacyRejection(k) => format!("legacy_rejection:{k}"),
        RecordKey::ArchiveEntry { vid, op_id } => format!("archive:({vid},{op_id})"),
        RecordKey::Person(p) => format!("person:{:?}:{}", p.kind, p.name),
        RecordKey::StagedPath(p) => format!("staged:{p}"),
        RecordKey::WatermarkHandle(k) => format!("wm:{k}"),
        RecordKey::PersonVid { person, vid } => format!("person_vid:({person},{vid})"),
        RecordKey::PersonAccount {
            person,
            account_key,
        } => format!("account:({person},{account_key})"),
        RecordKey::LegacyCluster(i) => format!("legacy_cluster:{i}"),
        RecordKey::ClusterId(cid) => format!("cluster:{cid}"),
        RecordKey::ClusterVid { cid, vid } => format!("cluster_vid:({cid},{vid})"),
        RecordKey::VideoHealthHeader => "video_health_header".into(),
        RecordKey::WholeArtifact => "whole_artifact".into(),
    }
}

pub(crate) fn person_rejection_map_key(person: &str, vid: &str) -> String {
    serde_json::to_string(&json!([person, vid])).expect("string array serializable")
}

// Historical rows without profile IDs can only be removed/restored by exact value.
pub(crate) fn account_record_key(row: &Value, nested: bool) -> String {
    extract_account_key(row, nested).map(str::to_owned)
        .unwrap_or_else(|| format!("legacy:{}", canonical_digest(row)))
}

pub(crate) fn extract_account_key(row: &Value, is_nested: bool) -> Option<&str> {
    if is_nested {
        row.get("profile")
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
    } else {
        row.get("profile_id").and_then(Value::as_str)
    }
}

/**
 * `true` only for the exact bytes a retired writer once left behind: an object whose
 * sole key is `links` with an empty array, and no `version` / `source` at all.
 * Anything with real rows or an explicit wrong header keeps the strict 503.
 */
fn is_headerless_empty_external_links_shell(obj: &serde_json::Map<String, Value>) -> bool {
    !obj.contains_key("version")
        && !obj.contains_key("source")
        && obj.len() == 1
        && obj.get("links").is_some_and(|links| {
            links.as_array().is_some_and(|rows| rows.is_empty())
        })
}

fn external_links_slice<'a>(
    doc: &'a Value,
    doc_id: DocId,
    base: &Path,
) -> Result<Option<&'a Vec<Value>>> {
    let obj = doc
        .as_object()
        .ok_or_else(|| contract_error(doc_id, base))?;
    if obj.is_empty() || is_headerless_empty_external_links_shell(obj) {
        // Empty wrapper `{}` and the historical headerless empty shell both mean
        // "no links yet"; `set_record` re-adds the canonical header on next write.
        return Ok(None);
    }
    let valid_ver = obj.get("version").and_then(Value::as_i64) == Some(MANUAL_LINKS_VERSION);
    let valid_src = obj.get("source").and_then(Value::as_str) == Some(EXTERNAL_LINKS_SOURCE);
    let Some(links) = obj.get("links").and_then(Value::as_array) else {
        return Err(contract_msg(doc_id, base, "外部账号关联包装字段无效"));
    };
    if !valid_ver || !valid_src {
        return Err(contract_msg(doc_id, base, "外部账号关联版本或来源字段无效"));
    }
    for item in links {
        if !item.is_object() {
            return Err(contract_error(doc_id, base));
        }
    }
    Ok(Some(links))
}

pub fn extract_archive_op_id(row: &Value) -> String {
    if let Some(op) = row.get("operation_id").and_then(Value::as_str)
        && !op.is_empty()
    {
        return op.to_owned();
    }
    if let Some(manifest) = row.get("manifest").and_then(Value::as_str)
        && !manifest.is_empty()
    {
        return manifest.strip_prefix("rust:").unwrap_or(manifest).to_owned();
    }
    String::new()
}

fn archive_row_matches(row: &Value, vid: &str, op_id: &str) -> bool {
    if row.get("vid").and_then(Value::as_str) != Some(vid) {
        return false;
    }
    let row_op = row.get("operation_id").and_then(Value::as_str).unwrap_or("");
    let row_manifest = row.get("manifest").and_then(Value::as_str).unwrap_or("");
    if op_id.is_empty() {
        row_op.is_empty() && row_manifest.is_empty()
    } else {
        row_op == op_id
            || row_manifest == op_id
            || row_manifest == format!("rust:{op_id}")
    }
}

fn validate_review_decisions(doc: &Value, base: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let obj = doc
        .as_object()
        .ok_or_else(|| contract_error(DocId::ReviewDecisions, base))?;
    let parse_list = |field: &str| -> Result<Vec<String>> {
        match obj.get(field) {
            None | Some(Value::Null) => Ok(vec![]),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(contract_msg(
                            DocId::ReviewDecisions,
                            base,
                            "review-decisions 必须为字符串数组",
                        ));
                    };
                    out.push(s.to_owned());
                }
                Ok(out)
            }
            Some(_) => Err(contract_error(DocId::ReviewDecisions, base)),
        }
    };
    let approved = parse_list("approved")?;
    let rejected = parse_list("rejected")?;
    let approved_set: BTreeSet<&str> = approved.iter().map(String::as_str).collect();
    if rejected.iter().any(|v| approved_set.contains(v.as_str())) {
        return Err(contract_msg(
            DocId::ReviewDecisions,
            base,
            "review-decisions 同一视频不能同时出现在 approved 与 rejected",
        ));
    }
    Ok((approved, rejected))
}

fn validate_doc_shape(doc: DocId, value: &Value, base: &Path) -> Result<()> {
    match doc {
        DocId::PeopleDeleted
        | DocId::TemplateOverrides
        | DocId::WatermarkMappings
        | DocId::WatermarkResults
        | DocId::PersonRejections
        | DocId::VideoPathOverrides
        | DocId::PersonRenames
        | DocId::StagingOrigins
        | DocId::VideoHealthReports => {
            if !value.is_object() {
                return Err(contract_error(doc, base));
            }
            if doc == DocId::PersonRenames {
                for v in value.as_object().unwrap().values() {
                    if !v.is_string() {
                        return Err(contract_error(doc, base));
                    }
                }
            }
        }
        DocId::ClaimsDetail
        | DocId::Clusters
        | DocId::IntegrationQueue
        | DocId::ArchiveHistory
        | DocId::PeopleManual
        | DocId::ChannelsManual => {
            let arr = value.as_array().ok_or_else(|| contract_error(doc, base))?;
            for item in arr {
                if !item.is_object() {
                    return Err(contract_error(doc, base));
                }
            }
        }
        DocId::Promoted => {
            if !value.is_array() {
                return Err(contract_error(doc, base));
            }
        }
        DocId::Report => {
            let obj = value.as_object().ok_or_else(|| contract_error(doc, base))?;
            match obj.get("identities") {
                None | Some(Value::Null) => {}
                Some(Value::Array(arr)) => {
                    for ident in arr {
                        let iobj = ident.as_object().ok_or_else(|| contract_error(doc, base))?;
                        match iobj.get("vids") {
                            None | Some(Value::Null) | Some(Value::Array(_)) => {}
                            Some(_) => return Err(contract_error(doc, base)),
                        }
                    }
                }
                Some(_) => return Err(contract_error(doc, base)),
            }
        }
        DocId::ManualLinks | DocId::ReviewedLinks => {
            let _ = external_links_slice(value, doc, base)?;
        }
        DocId::ReviewDecisions => {
            let _ = validate_review_decisions(value, base)?;
        }
        DocId::VideoHealth => {
            let obj = value.as_object().ok_or_else(|| contract_error(doc, base))?;
            match obj.get("records") {
                None | Some(Value::Null) | Some(Value::Object(_)) => {}
                Some(_) => return Err(contract_error(doc, base)),
            }
        }
    }
    Ok(())
}

fn default_container(doc: DocId) -> Value {
    match doc {
        DocId::PeopleDeleted
        | DocId::TemplateOverrides
        | DocId::WatermarkMappings
        | DocId::WatermarkResults
        | DocId::PersonRejections
        | DocId::VideoPathOverrides
        | DocId::PersonRenames
        | DocId::StagingOrigins
        | DocId::VideoHealthReports => json!({}),
        DocId::ClaimsDetail
        | DocId::Clusters
        | DocId::IntegrationQueue
        | DocId::ArchiveHistory
        | DocId::PeopleManual
        | DocId::ChannelsManual
        | DocId::Promoted => json!([]),
        DocId::Report => json!({"stats": {}, "identities": []}),
        DocId::ManualLinks | DocId::ReviewedLinks => json!({
            "version": MANUAL_LINKS_VERSION,
            "source": EXTERNAL_LINKS_SOURCE,
            "links": []
        }),
        DocId::ReviewDecisions => json!({"approved": [], "rejected": []}),
        DocId::VideoHealth => json!({"records": {}}),
    }
}

fn get_record(
    state: Option<&Value>,
    doc: DocId,
    key: &RecordKey,
    base: &Path,
) -> Result<Option<Value>> {
    // Reject unsupported (DocId, RecordKey) pairs eagerly even if file does not exist yet.
    ensure_key_supported(doc, key, base)?;
    let Some(val) = state else {
        return Ok(None);
    };
    if matches!(key, RecordKey::WholeArtifact) {
        return Ok(Some(val.clone()));
    }

    match (doc, key) {
        (DocId::PeopleDeleted | DocId::TemplateOverrides | DocId::PersonRenames, RecordKey::Person(p)) => {
            Ok(val.as_object().and_then(|m| m.get(&p.name)).cloned())
        }
        (DocId::WatermarkMappings, RecordKey::WatermarkHandle(k)) => {
            Ok(val.as_object().and_then(|m| m.get(k)).cloned())
        }
        (DocId::WatermarkResults | DocId::VideoPathOverrides | DocId::VideoHealthReports, RecordKey::Vid(vid)) => {
            Ok(val.as_object().and_then(|m| m.get(vid)).cloned())
        }
        (DocId::StagingOrigins, RecordKey::StagedPath(path)) => {
            Ok(val.as_object().and_then(|m| m.get(path)).cloned())
        }
        (DocId::PersonRejections, RecordKey::PersonVid { person, vid }) => {
            let mk = person_rejection_map_key(person, vid);
            Ok(val.as_object().and_then(|m| m.get(&mk)).cloned())
        }
        (DocId::PeopleManual | DocId::ChannelsManual, RecordKey::Person(p)) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("name").and_then(Value::as_str) == Some(p.name.as_str()))
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "人物目录存在重复名称记录"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::IntegrationQueue, RecordKey::QueueRows(vid)) => {
            let rows = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            Ok(Some(Value::Array(rows.iter().filter(|r| r["vid"] == *vid).cloned().collect())))
        }
        (DocId::PersonRejections, RecordKey::LegacyRejection(raw)) => Ok(val.get(raw).cloned()),
        (DocId::IntegrationQueue, RecordKey::Vid(vid)) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("vid").and_then(Value::as_str) == Some(vid.as_str()))
                .collect();
            if matches.len() > 1 {
                return Err(ambiguous_key_error(doc, vid, base));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::ClaimsDetail, RecordKey::Vid(vid)) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("vid").and_then(Value::as_str) == Some(vid.as_str()))
                .collect();
            if matches.len() > 1 {
                return Err(ambiguous_key_error(doc, vid, base));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::ClaimsDetail, RecordKey::PersonVid { person, vid }) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| {
                    r.get("name").and_then(Value::as_str) == Some(person.as_str())
                        && r.get("vid").and_then(Value::as_str) == Some(vid.as_str())
                })
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "claims-detail 存在重复 (name, vid) 记录"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::ArchiveHistory, RecordKey::ArchiveEntry { vid, op_id }) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| archive_row_matches(r, vid, op_id))
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "archive-history 存在重复 (vid, op_id) 记录"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::Report, RecordKey::Person(p)) => {
            let Some(arr) = val.get("identities").and_then(Value::as_array) else {
                return Ok(None);
            };
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("name").and_then(Value::as_str) == Some(p.name.as_str()))
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "report.identities 存在重复人物"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::Report, RecordKey::PersonVid { person, vid }) => {
            let Some(arr) = val.get("identities").and_then(Value::as_array) else {
                return Ok(None);
            };
            let ident_matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("name").and_then(Value::as_str) == Some(person.as_str()))
                .collect();
            if ident_matches.len() > 1 {
                return Err(contract_msg(doc, base, "report.identities 存在重复人物"));
            }
            let Some(ident) = ident_matches.into_iter().next() else {
                return Ok(None);
            };
            let Some(vids) = ident.get("vids").and_then(Value::as_array) else {
                return Ok(None);
            };
            let vmatches: Vec<&Value> = vids
                .iter()
                .filter(|v| v.get("vid").and_then(Value::as_str) == Some(vid.as_str()))
                .collect();
            if vmatches.len() > 1 {
                return Err(contract_msg(doc, base, "report.identities[].vids 存在重复 vid"));
            }
            Ok(vmatches.into_iter().next().cloned())
        }
        (DocId::Clusters, RecordKey::LegacyCluster(index)) => {
            Ok(val.get(*index).filter(|row| row["cid"].is_null()).cloned())
        }
        (DocId::Clusters, RecordKey::ClusterId(cid)) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("cid").and_then(Value::as_str) == Some(cid.as_str()))
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "clusters 存在重复 cid"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::Clusters, RecordKey::ClusterVid { cid, vid }) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let cmatches: Vec<&Value> = arr
                .iter()
                .filter(|r| r.get("cid").and_then(Value::as_str) == Some(cid.as_str()))
                .collect();
            if cmatches.len() > 1 {
                return Err(contract_msg(doc, base, "clusters 存在重复 cid"));
            }
            let Some(cluster) = cmatches.into_iter().next() else {
                return Ok(None);
            };
            let vids = match cluster.get("vids") {
                None | Some(Value::Null) => return Ok(None),
                Some(Value::Array(v)) => v,
                Some(_) => return Err(contract_error(doc, base)),
            };
            let vmatches: Vec<&Value> = vids
                .iter()
                .filter(|v| v.get("vid").and_then(Value::as_str) == Some(vid.as_str()))
                .collect();
            if vmatches.len() > 1 {
                return Err(contract_msg(doc, base, "clusters[].vids 存在重复 vid"));
            }
            Ok(vmatches.into_iter().next().cloned())
        }
        (DocId::ManualLinks, RecordKey::PersonAccount { person, account_key }) => {
            let Some(links) = external_links_slice(val, doc, base)? else {
                return Ok(None);
            };
            let matches: Vec<&Value> = links
                .iter()
                .filter(|r| {
                    r.get("creator").and_then(Value::as_str) == Some(person.as_str())
                        && account_record_key(r, true) == *account_key
                })
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "manual-links 存在重复账号关联"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::ReviewedLinks, RecordKey::PersonAccount { person, account_key }) => {
            let Some(links) = external_links_slice(val, doc, base)? else {
                return Ok(None);
            };
            let matches: Vec<&Value> = links
                .iter()
                .filter(|r| {
                    r.get("person").and_then(Value::as_str) == Some(person.as_str())
                        && account_record_key(r, false) == *account_key
                })
                .collect();
            if matches.len() > 1 {
                return Err(contract_msg(doc, base, "reviewed-links 存在重复账号记录"));
            }
            Ok(matches.into_iter().next().cloned())
        }
        (DocId::ReviewDecisions, RecordKey::Vid(vid)) => {
            let (approved, rejected) = validate_review_decisions(val, base)?;
            if approved.iter().any(|v| v == vid) {
                Ok(Some(json!("approved")))
            } else if rejected.iter().any(|v| v == vid) {
                Ok(Some(json!("rejected")))
            } else {
                Ok(None)
            }
        }
        (DocId::VideoHealth, RecordKey::Vid(vid)) => {
            let Some(records) = val.get("records").and_then(Value::as_object) else {
                return Ok(None);
            };
            Ok(records.get(vid).cloned())
        }
        (DocId::VideoHealth, RecordKey::VideoHealthHeader) => {
            let obj = val.as_object().ok_or_else(|| contract_error(doc, base))?;
            let mut header = serde_json::Map::new();
            for (k, v) in obj {
                if k != "records" {
                    header.insert(k.clone(), v.clone());
                }
            }
            Ok(Some(Value::Object(header)))
        }
        (DocId::Promoted, RecordKey::Vid(vid)) => {
            let arr = val.as_array().ok_or_else(|| contract_error(doc, base))?;
            let matches: Vec<&Value> = arr
                .iter()
                .filter(|r| {
                    r.get("vid").and_then(Value::as_str) == Some(vid.as_str())
                        || r.as_str() == Some(vid.as_str())
                })
                .collect();
            if matches.len() > 1 {
                return Err(ambiguous_key_error(doc, vid, base));
            }
            Ok(matches.into_iter().next().cloned())
        }
        _ => Err(unsupported_key_error(doc, key, base)),
    }
}

fn ensure_key_supported(doc: DocId, key: &RecordKey, base: &Path) -> Result<()> {
    if matches!(key, RecordKey::WholeArtifact) {
        return Ok(());
    }
    let ok = match (doc, key) {
        (
            DocId::PeopleDeleted
            | DocId::Report
            | DocId::PeopleManual
            | DocId::TemplateOverrides
            | DocId::PersonRenames,
            RecordKey::Person(p),
        ) => p.kind == PersonKind::Creator,
        (DocId::ChannelsManual, RecordKey::Person(p)) => p.kind == PersonKind::Channel,
        (
            DocId::Report | DocId::ClaimsDetail | DocId::PersonRejections,
            RecordKey::PersonVid { .. },
        ) => true,
        (
            DocId::ClaimsDetail
            | DocId::IntegrationQueue
            | DocId::WatermarkResults
            | DocId::VideoPathOverrides
            | DocId::ReviewDecisions
            | DocId::VideoHealth
            | DocId::VideoHealthReports
            | DocId::Promoted,
            RecordKey::Vid(_),
        ) => true,
        (DocId::IntegrationQueue, RecordKey::QueueRows(_))
        | (DocId::PersonRejections, RecordKey::LegacyRejection(_)) => true,
        (DocId::ArchiveHistory, RecordKey::ArchiveEntry { .. }) => true,
        (DocId::Clusters, RecordKey::LegacyCluster(_) | RecordKey::ClusterId(_) | RecordKey::ClusterVid { .. }) => true,
        (DocId::WatermarkMappings, RecordKey::WatermarkHandle(_)) => true,
        (DocId::ManualLinks | DocId::ReviewedLinks, RecordKey::PersonAccount { .. }) => true,
        (DocId::StagingOrigins, RecordKey::StagedPath(_)) => true,
        (DocId::VideoHealth, RecordKey::VideoHealthHeader) => true,
        _ => false,
    };
    if !ok {
        return Err(unsupported_key_error(doc, key, base));
    }
    Ok(())
}

fn set_record(
    state: &mut Option<Value>,
    doc: DocId,
    key: &RecordKey,
    target: Option<Value>,
    base: &Path,
) -> Result<()> {
    ensure_key_supported(doc, key, base)?;
    if matches!(key, RecordKey::WholeArtifact) {
        if let Some(ref val) = target {
            validate_doc_shape(doc, val, base)?;
        }
        *state = target;
        return Ok(());
    }

    if state.is_none() {
        if target.is_none() {
            return Ok(());
        }
        *state = Some(default_container(doc));
    }
    let doc_val = state.as_mut().unwrap();

    match (doc, key) {
        (DocId::PeopleDeleted | DocId::TemplateOverrides | DocId::PersonRenames, RecordKey::Person(p)) => {
            if doc == DocId::PersonRenames
                && let Some(ref v) = target
                && !v.is_string()
            {
                return Err(contract_msg(doc, base, "person-renames 值必须为字符串"));
            }
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    obj.insert(p.name.clone(), v);
                }
                None => {
                    obj.remove(&p.name);
                }
            }
        }
        (DocId::WatermarkMappings, RecordKey::WatermarkHandle(k)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    obj.insert(k.clone(), v);
                }
                None => {
                    obj.remove(k);
                }
            }
        }
        (DocId::WatermarkResults | DocId::VideoPathOverrides | DocId::VideoHealthReports, RecordKey::Vid(vid)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    obj.insert(vid.clone(), v);
                }
                None => {
                    obj.remove(vid);
                }
            }
        }
        (DocId::StagingOrigins, RecordKey::StagedPath(path)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    obj.insert(path.clone(), v);
                }
                None => {
                    obj.remove(path);
                }
            }
        }
        (DocId::IntegrationQueue, RecordKey::QueueRows(vid)) => {
            let rows = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            let Some(Value::Array(next)) = target else { return Err(contract_error(doc, base)); };
            for row in &next {
                ensure_object_field_match(row, "vid", vid, doc, base)?;
            }
            let pos = rows.iter().position(|r| r["vid"] == *vid).unwrap_or(rows.len());
            rows.retain(|r| r["vid"] != *vid);
            rows.splice(pos..pos, next);
        }
        (DocId::PersonRejections, RecordKey::LegacyRejection(raw)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            if let Some(v) = target { obj.insert(raw.clone(), v); } else { obj.remove(raw); }
        }
        (DocId::PersonRejections, RecordKey::PersonVid { person, vid }) => {
            let mk = person_rejection_map_key(person, vid);
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    obj.insert(mk, v);
                }
                None => {
                    obj.remove(&mk);
                }
            }
        }
        (DocId::PeopleManual | DocId::ChannelsManual, RecordKey::Person(p)) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| r.get("name").and_then(Value::as_str) == Some(p.name.as_str()),
                target,
                doc,
                base,
                |v| ensure_object_field_match(v, "name", &p.name, doc, base),
            )?;
        }
        (DocId::IntegrationQueue | DocId::ClaimsDetail, RecordKey::Vid(vid)) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| r.get("vid").and_then(Value::as_str) == Some(vid.as_str()),
                target,
                doc,
                base,
                |v| ensure_object_field_match(v, "vid", vid, doc, base),
            )?;
        }
        (DocId::ClaimsDetail, RecordKey::PersonVid { person, vid }) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| {
                    r.get("name").and_then(Value::as_str) == Some(person.as_str())
                        && r.get("vid").and_then(Value::as_str) == Some(vid.as_str())
                },
                target,
                doc,
                base,
                |v| {
                    ensure_object_field_match(v, "name", person, doc, base)?;
                    ensure_object_field_match(v, "vid", vid, doc, base)
                },
            )?;
        }
        (DocId::ArchiveHistory, RecordKey::ArchiveEntry { vid, op_id }) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| archive_row_matches(r, vid, op_id),
                target,
                doc,
                base,
                |v| ensure_object_field_match(v, "vid", vid, doc, base),
            )?;
        }
        (DocId::Report, RecordKey::Person(p)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            if !obj.contains_key("stats") {
                obj.insert("stats".into(), json!({}));
            }
            if !obj.get("identities").is_some_and(Value::is_array) {
                obj.insert("identities".into(), json!([]));
            }
            let arr = obj
                .get_mut("identities")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| r.get("name").and_then(Value::as_str) == Some(p.name.as_str()),
                target,
                doc,
                base,
                |v| ensure_object_field_match(v, "name", &p.name, doc, base),
            )?;
        }
        (DocId::Report, RecordKey::PersonVid { person, vid }) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            if !obj.contains_key("stats") {
                obj.insert("stats".into(), json!({}));
            }
            if !obj.get("identities").is_some_and(Value::is_array) {
                if target.is_none() {
                    return Ok(());
                }
                obj.insert("identities".into(), json!([]));
            }
            let idents = obj
                .get_mut("identities")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| contract_error(doc, base))?;
            let pos = idents
                .iter()
                .position(|r| r.get("name").and_then(Value::as_str) == Some(person.as_str()));
            match pos {
                None => {
                    if let Some(v_obj) = target {
                        ensure_object_field_match(&v_obj, "vid", vid, doc, base)?;
                        idents.push(json!({"name": person, "vids": [v_obj]}));
                    }
                }
                Some(idx) => {
                    let ident = idents[idx]
                        .as_object_mut()
                        .ok_or_else(|| contract_error(doc, base))?;
                    if !ident.get("vids").is_some_and(Value::is_array) {
                        if target.is_none() {
                            return Ok(());
                        }
                        ident.insert("vids".into(), json!([]));
                    }
                    let vids = ident
                        .get_mut("vids")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| contract_error(doc, base))?;
                    splice_array_by(
                        vids,
                        |v| v.get("vid").and_then(Value::as_str) == Some(vid.as_str()),
                        target,
                        doc,
                        base,
                        |v| ensure_object_field_match(v, "vid", vid, doc, base),
                    )?;
                }
            }
        }
        (DocId::Clusters, RecordKey::LegacyCluster(index)) => {
            let row = doc_val.get_mut(*index).filter(|row| row["cid"].is_null())
                .ok_or_else(|| contract_error(doc, base))?;
            *row = target.filter(|v| v.is_object() && v["cid"].is_null())
                .ok_or_else(|| contract_error(doc, base))?;
        }
        (DocId::Clusters, RecordKey::ClusterId(cid)) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| r.get("cid").and_then(Value::as_str) == Some(cid.as_str()),
                target,
                doc,
                base,
                |v| ensure_object_field_match(v, "cid", cid, doc, base),
            )?;
        }
        (DocId::Clusters, RecordKey::ClusterVid { cid, vid }) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            let pos = arr
                .iter()
                .position(|r| r.get("cid").and_then(Value::as_str) == Some(cid.as_str()));
            match pos {
                None => {
                    if let Some(v_obj) = target {
                        ensure_object_field_match(&v_obj, "vid", vid, doc, base)?;
                        arr.push(json!({"cid": cid, "vids": [v_obj]}));
                    }
                }
                Some(idx) => {
                    let cluster = arr[idx]
                        .as_object_mut()
                        .ok_or_else(|| contract_error(doc, base))?;
                    if !cluster.get("vids").is_some_and(Value::is_array) {
                        if target.is_none() {
                            return Ok(());
                        }
                        cluster.insert("vids".into(), json!([]));
                    }
                    let vids = cluster
                        .get_mut("vids")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| contract_error(doc, base))?;
                    splice_array_by(
                        vids,
                        |v| v.get("vid").and_then(Value::as_str) == Some(vid.as_str()),
                        target,
                        doc,
                        base,
                        |v| ensure_object_field_match(v, "vid", vid, doc, base),
                    )?;
                }
            }
        }
        (DocId::ManualLinks | DocId::ReviewedLinks, RecordKey::PersonAccount { person, account_key }) => {
            let is_manual = doc == DocId::ManualLinks;
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            if is_headerless_empty_external_links_shell(obj) {
                if target.is_none() {
                    return Ok(());
                }
                obj.clear();
            }
            if obj.is_empty() {
                if target.is_none() {
                    return Ok(());
                }
                obj.insert("version".into(), json!(MANUAL_LINKS_VERSION));
                obj.insert("source".into(), json!(EXTERNAL_LINKS_SOURCE));
                obj.insert("links".into(), json!([]));
            }
            let links = obj
                .get_mut("links")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| contract_error(doc, base))?;
            let person_field = if is_manual { "creator" } else { "person" };
            splice_array_by(
                links,
                |r| {
                    r.get(person_field).and_then(Value::as_str) == Some(person.as_str())
                        && account_record_key(r, is_manual) == *account_key
                },
                target,
                doc,
                base,
                |v| {
                    ensure_object_field_match(v, person_field, person, doc, base)?;
                    if account_record_key(v, is_manual) != *account_key {
                        return Err(contract_msg(doc, base, "账号关联键值不匹配"));
                    }
                    Ok(())
                },
            )?;
        }
        (DocId::ReviewDecisions, RecordKey::Vid(vid)) => {
            let (mut approved, mut rejected) = validate_review_decisions(doc_val, base)?;
            approved.retain(|v| v != vid);
            rejected.retain(|v| v != vid);
            match target.as_ref() {
                None => {}
                Some(Value::String(s)) if s == "approved" => approved.push(vid.clone()),
                Some(Value::String(s)) if s == "rejected" => rejected.push(vid.clone()),
                Some(_) => {
                    return Err(contract_msg(
                        doc,
                        base,
                        "review-decisions 记录值必须为 \"approved\"、\"rejected\" 或 null",
                    ));
                }
            }
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            obj.insert("approved".into(), json!(approved));
            obj.insert("rejected".into(), json!(rejected));
        }
        (DocId::VideoHealth, RecordKey::Vid(vid)) => {
            let obj = doc_val.as_object_mut().ok_or_else(|| contract_error(doc, base))?;
            if !obj.get("records").is_some_and(Value::is_object) {
                if target.is_none() {
                    return Ok(());
                }
                obj.insert("records".into(), json!({}));
            }
            let records = obj
                .get_mut("records")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| contract_error(doc, base))?;
            match target {
                Some(v) => {
                    records.insert(vid.clone(), v);
                }
                None => {
                    records.remove(vid);
                }
            }
        }
        (DocId::VideoHealth, RecordKey::VideoHealthHeader) => {
            match target {
                None => {
                    let has_records = doc_val
                        .get("records")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty());
                    if !has_records {
                        *state = None;
                    } else if let Some(obj) = doc_val.as_object_mut() {
                        obj.retain(|k, _| k == "records");
                    }
                }
                Some(Value::Object(mut header)) => {
                    if header.contains_key("records") {
                        return Err(contract_msg(
                            doc,
                            base,
                            "video-health 头部记录不能包含 records",
                        ));
                    }
                    let existing_records = doc_val
                        .as_object()
                        .and_then(|o| o.get("records"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    header.insert("records".into(), existing_records);
                    *doc_val = Value::Object(header);
                }
                Some(_) => return Err(contract_error(doc, base)),
            }
        }
        (DocId::Promoted, RecordKey::Vid(vid)) => {
            let arr = doc_val.as_array_mut().ok_or_else(|| contract_error(doc, base))?;
            splice_array_by(
                arr,
                |r| {
                    r.get("vid").and_then(Value::as_str) == Some(vid.as_str())
                        || r.as_str() == Some(vid.as_str())
                },
                target,
                doc,
                base,
                |v| {
                    if v.is_string() && v.as_str() != Some(vid.as_str()) {
                        return Err(contract_msg(doc, base, "promoted 字符串项必须与 vid 一致"));
                    }
                    if v.is_object() {
                        ensure_object_field_match(v, "vid", vid, doc, base)?;
                    }
                    Ok(())
                },
            )?;
        }
        _ => return Err(unsupported_key_error(doc, key, base)),
    }
    Ok(())
}

fn ensure_object_field_match(
    val: &Value,
    field: &str,
    expected: &str,
    doc: DocId,
    base: &Path,
) -> Result<()> {
    let Some(obj) = val.as_object() else {
        return Err(contract_error(doc, base));
    };
    if let Some(actual) = obj.get(field).and_then(Value::as_str)
        && actual != expected
    {
        return Err(contract_msg(
            doc,
            base,
            format!("增量记录字段 {field} 与键名不匹配"),
        ));
    }
    Ok(())
}

fn splice_array_by<P, V>(
    arr: &mut Vec<Value>,
    predicate: P,
    target: Option<Value>,
    doc: DocId,
    base: &Path,
    validate_target: V,
) -> Result<()>
where
    P: Fn(&Value) -> bool,
    V: Fn(&Value) -> Result<()>,
{
    let positions: Vec<usize> = arr
        .iter()
        .enumerate()
        .filter_map(|(i, v)| predicate(v).then_some(i))
        .collect();
    if positions.len() > 1 {
        return Err(contract_msg(doc, base, "数组中匹配同一主键的记录超过一条"));
    }
    match (positions.into_iter().next(), target) {
        (Some(idx), Some(next)) => {
            validate_target(&next)?;
            arr[idx] = next;
        }
        (Some(idx), None) => {
            arr.remove(idx);
        }
        (None, Some(next)) => {
            validate_target(&next)?;
            arr.push(next);
        }
        (None, None) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};
    use std::os::unix::fs::symlink;

    struct TestFixture {
        root: PathBuf,
        store: JsonRecordStore,
    }

    impl TestFixture {
        fn new(label: &str) -> Self {
            let tmp_base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let root = tmp_base.join(format!(
                "fileops-record-store-{}-{}",
                label,
                uuid::Uuid::new_v4()
            ));
            let base = root.join("base");
            let media = root.join("media");
            let ledger = root.join("ledger.db");
            fs::create_dir_all(&base).unwrap();
            fs::create_dir_all(media.join("pikpak/creators")).unwrap();
            fs::create_dir_all(media.join("pikpak/channels")).unwrap();
            Self {
                root,
                store: JsonRecordStore::new(Config {
                    base,
                    media,
                    ledger,
                    bind: "127.0.0.1:0".into(),
                    token: None,
                    fixture: None,
                    parity_root: None,
                }),
            }
        }

        fn config(&self) -> &Config {
            self.store.config()
        }

        fn seed_ledger(&self) {
            let conn = Connection::open(&self.config().ledger).unwrap();
            conn.execute_batch(include_str!(
                "../../../tests/fixtures/peach-contract-schema.sql"
            ))
            .unwrap();
        }
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn seed_person_dir(dir: &Path, files: &[(&str, &[u8])]) {
        fs::create_dir_all(dir).unwrap();
        for (rel, body) in files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
    }

    #[test]
    fn group1_all_21_docs_round_trip_and_schema_nuances() {
        let fx = TestFixture::new("g1-all21");

        // Pre-seed header/non-empty nuance docs to prove header & sibling preservation.
        fs::create_dir_all(fx.config().base.join("watermarks")).unwrap();
        fs::create_dir_all(fx.config().base.join("external-profiles")).unwrap();
        fs::write(
            fx.config().base.join("report.json"),
            r#"{"stats":{"faces":42},"identities":[{"name":"Alice","score":9,"vids":[{"vid":"v1","s":0.9},{"vid":"v2","s":0.8}]}]}"#,
        )
        .unwrap();
        fs::write(
            fx.config().base.join("claims-detail.json"),
            r#"[{"vid":"v-multi","name":"Alice","s":0.9},{"vid":"v-multi","name":"Bob","s":0.7},{"vid":"v-solo","name":"Carol","s":0.8}]"#,
        )
        .unwrap();
        fs::write(
            fx.config().base.join("clusters.json"),
            r#"[{"vids":[{"vid":"legacy-no-cid"}]},{"cid":"c1","vids":[{"vid":"v1"},{"vid":"v2"}]}]"#,
        )
        .unwrap();
        fs::write(
            fx.config().base.join("archive-history.json"),
            r#"[{"vid":"v-hist","operation_id":"op-old","undone":true},{"vid":"v-hist","manifest":"rust:op-active","undone":false}]"#,
        )
        .unwrap();
        fs::write(
            fx.config().base.join("video-health.json"),
            r#"{"schema":1,"status":"running","run_id":"r1","records":{"v0":{"ok":true}}}"#,
        )
        .unwrap();
        // Empty wrapper `{}` is accepted on disk for manual-links / reviewed-links / review-decisions.
        fs::write(fx.config().base.join("external-profiles/manual-links.json"), "{}").unwrap();
        fs::write(fx.config().base.join("external-profiles/reviewed-links.json"), "{}").unwrap();
        fs::write(fx.config().base.join("review-decisions.json"), "{}").unwrap();

        // ClaimsDetail: single-row Vid succeeds, multi-row Vid fails with 409 ambiguous_record_key.
        assert!(
            fx.store
                .read_record(DocId::ClaimsDetail, &RecordKey::Vid("v-solo".into()))
                .unwrap()
                .is_some()
        );
        let amb = fx
            .store
            .read_record(DocId::ClaimsDetail, &RecordKey::Vid("v-multi".into()))
            .unwrap_err();
        assert_eq!(amb.status, 409);
        assert_eq!(
            fx.store
                .read_record(
                    DocId::ClaimsDetail,
                    &RecordKey::PersonVid {
                        person: "Bob".into(),
                        vid: "v-multi".into()
                    }
                )
                .unwrap()
                .unwrap()["s"],
            json!(0.7)
        );

        // ArchiveHistory: rejects bare Vid key, resolves distinct (vid, op_id) and rust:<op_id>.
        assert_eq!(
            fx.store
                .read_record(DocId::ArchiveHistory, &RecordKey::Vid("v-hist".into()))
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            fx.store
                .read_record(
                    DocId::ArchiveHistory,
                    &RecordKey::ArchiveEntry {
                        vid: "v-hist".into(),
                        op_id: "op-old".into()
                    }
                )
                .unwrap()
                .unwrap()["undone"],
            json!(true)
        );
        assert_eq!(
            fx.store
                .read_record(
                    DocId::ArchiveHistory,
                    &RecordKey::ArchiveEntry {
                        vid: "v-hist".into(),
                        op_id: "op-active".into()
                    }
                )
                .unwrap()
                .unwrap()["undone"],
            json!(false)
        );

        // Apply one delta per DocId across all 21 documents.
        let mut tested_docs = BTreeSet::new();
        let all_deltas = vec![
            RecordDelta {
                doc: DocId::PeopleDeleted,
                key: RecordKey::Person(PersonKey::creator("Gone")),
                before: None,
                after: Some(json!({"operation": "op-1"})),
            },
            RecordDelta {
                doc: DocId::Report,
                key: RecordKey::PersonVid {
                    person: "Alice".into(),
                    vid: "v1".into(),
                },
                before: Some(json!({"vid": "v1", "s": 0.9})),
                after: None,
            },
            RecordDelta {
                doc: DocId::ClaimsDetail,
                key: RecordKey::PersonVid {
                    person: "Bob".into(),
                    vid: "v-multi".into(),
                },
                before: Some(json!({"vid": "v-multi", "name": "Bob", "s": 0.7})),
                after: Some(json!({"vid": "v-multi", "name": "Bob", "s": 0.95})),
            },
            RecordDelta {
                doc: DocId::Clusters,
                key: RecordKey::ClusterVid {
                    cid: "c1".into(),
                    vid: "v2".into(),
                },
                before: Some(json!({"vid": "v2"})),
                after: None,
            },
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("vq1".into()),
                before: None,
                after: Some(json!({"vid": "vq1", "creator": "Alice"})),
            },
            RecordDelta {
                doc: DocId::ArchiveHistory,
                key: RecordKey::ArchiveEntry {
                    vid: "v-new".into(),
                    op_id: "op-3".into(),
                },
                before: None,
                after: Some(json!({"vid": "v-new", "manifest": "rust:op-3", "undone": false})),
            },
            RecordDelta {
                doc: DocId::PeopleManual,
                key: RecordKey::Person(PersonKey::creator("Alice")),
                before: None,
                after: Some(json!({"name": "Alice", "created_at": "2026-01-01T00:00:00Z"})),
            },
            RecordDelta {
                doc: DocId::ChannelsManual,
                key: RecordKey::Person(PersonKey::channel("NewsCh")),
                before: None,
                after: Some(json!({"name": "NewsCh", "created_at": "2026-01-01T00:00:00Z"})),
            },
            RecordDelta {
                doc: DocId::TemplateOverrides,
                key: RecordKey::Person(PersonKey::creator("Alice")),
                before: None,
                after: Some(json!({"groups": ["g1"], "at": "2026-01-01T00:00:00Z"})),
            },
            RecordDelta {
                doc: DocId::WatermarkMappings,
                key: RecordKey::WatermarkHandle("0".repeat(64)),
                before: None,
                after: Some(json!({"key": "0".repeat(64), "kind": "person", "creator": "Alice"})),
            },
            RecordDelta {
                doc: DocId::WatermarkResults,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"handles": ["abc"]})),
            },
            RecordDelta {
                doc: DocId::PersonRejections,
                key: RecordKey::PersonVid {
                    person: "Alice".into(),
                    vid: "v9".into(),
                },
                before: None,
                after: Some(json!({"person": "Alice", "vid": "v9", "at": "2026-01-01T00:00:00Z"})),
            },
            RecordDelta {
                doc: DocId::VideoPathOverrides,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("R:\\media\\pikpak\\creators\\Alice\\v1.mp4")),
            },
            RecordDelta {
                doc: DocId::PersonRenames,
                key: RecordKey::Person(PersonKey::creator("OldAlice")),
                before: None,
                after: Some(json!("Alice")),
            },
            RecordDelta {
                doc: DocId::ManualLinks,
                key: RecordKey::PersonAccount {
                    person: "Alice".into(),
                    account_key: "acc-1".into(),
                },
                before: None,
                after: Some(json!({"creator": "Alice", "profile": {"id": "acc-1", "handle": "@alice"}})),
            },
            RecordDelta {
                doc: DocId::ReviewedLinks,
                key: RecordKey::PersonAccount {
                    person: "Alice".into(),
                    account_key: "acc-1".into(),
                },
                before: None,
                after: Some(json!({"person": "Alice", "profile_id": "acc-1", "status": "confirmed"})),
            },
            RecordDelta {
                doc: DocId::StagingOrigins,
                key: RecordKey::StagedPath("/media/pikpak/.face-cleanup-staging/v1.mp4".into()),
                before: None,
                after: Some(json!({"original": "/media/pikpak/inbox/v1.mp4"})),
            },
            RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("approved")),
            },
            RecordDelta {
                doc: DocId::VideoHealth,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"ok": false, "code": "corrupt"})),
            },
            RecordDelta {
                doc: DocId::VideoHealthReports,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"summary": "corrupt"})),
            },
            RecordDelta {
                doc: DocId::Promoted,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"vid": "v1", "reason": "manual"})),
            },
        ];

        for d in &all_deltas {
            tested_docs.insert(d.doc);
        }
        assert_eq!(tested_docs.len(), 21);

        fx.store.apply_deltas("op-all-21", &all_deltas).unwrap();

        for d in &all_deltas {
            let actual = fx.store.read_record(d.doc, &d.key).unwrap();
            assert_eq!(actual, d.after, "read-back mismatch for {:?}", d.doc);
        }

        // Verify PersonRejections key format matches exact compact JSON `[person, vid]`.
        let rej_raw: Value =
            serde_json::from_str(&fs::read_to_string(fx.config().base.join("person-rejections.json")).unwrap())
                .unwrap();
        assert!(rej_raw.as_object().unwrap().contains_key(r#"["Alice","v9"]"#));

        // Verify Report stats + sibling vid v2 remained intact, and Clusters legacy entry remained intact.
        let report_val: Value =
            serde_json::from_str(&fs::read_to_string(fx.config().base.join("report.json")).unwrap()).unwrap();
        assert_eq!(report_val["stats"]["faces"], json!(42));
        assert_eq!(report_val["identities"][0]["vids"].as_array().unwrap().len(), 1);
        assert_eq!(report_val["identities"][0]["vids"][0]["vid"], json!("v2"));

        let clusters_val: Value =
            serde_json::from_str(&fs::read_to_string(fx.config().base.join("clusters.json")).unwrap()).unwrap();
        assert!(clusters_val.as_array().unwrap()[0].get("cid").is_none());

        // Verify VideoHealth preserved schema/status/run_id/v0 while splicing v1.
        let vh_val: Value =
            serde_json::from_str(&fs::read_to_string(fx.config().base.join("video-health.json")).unwrap()).unwrap();
        assert_eq!(vh_val["run_id"], json!("r1"));
        assert_eq!(vh_val["records"]["v0"]["ok"], json!(true));
        assert_eq!(vh_val["records"]["v1"]["code"], json!("corrupt"));

        // Verify ManualLinks / ReviewedLinks wrapper fields materialized cleanly from `{}`.
        let ml_val: Value = serde_json::from_str(
            &fs::read_to_string(fx.config().base.join("external-profiles/manual-links.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(ml_val["version"], json!(1));
        assert_eq!(ml_val["source"], json!("nv-pu-sa"));
        assert_eq!(ml_val["links"][0]["creator"], json!("Alice"));

        let rl_val: Value = serde_json::from_str(
            &fs::read_to_string(fx.config().base.join("external-profiles/reviewed-links.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rl_val["links"][0]["person"], json!("Alice"));
        assert_eq!(rl_val["links"][0]["profile_id"], json!("acc-1"));
    }

    #[test]
    fn group2_target_state_idempotency_and_canonical_key_order_invariance() {
        let fx = TestFixture::new("g2-idemp");
        assert_eq!(
            canonical_digest(&json!({"b": 2, "a": {"z": 1, "x": [3, {"d": 4, "c": 5}]}})),
            canonical_digest(&json!({"a": {"x": [3, {"c": 5, "d": 4}], "z": 1}, "b": 2}))
        );

        let d1 = RecordDelta {
            doc: DocId::IntegrationQueue,
            key: RecordKey::Vid("v1".into()),
            before: None,
            after: Some(json!({"vid": "v1", "creator": "Alice", "meta": {"b": 2, "a": 1}})),
        };
        let d2 = RecordDelta {
            doc: DocId::ReviewDecisions,
            key: RecordKey::Vid("v1".into()),
            before: None,
            after: Some(json!("approved")),
        };

        // Simulate partial crash where d1 already wrote with differently sorted JSON keys.
        let d1_reordered = RecordDelta {
            doc: DocId::IntegrationQueue,
            key: RecordKey::Vid("v1".into()),
            before: None,
            after: Some(json!({"creator": "Alice", "meta": {"a": 1, "b": 2}, "vid": "v1"})),
        };
        fx.store.apply_deltas("op-partial", &[d1_reordered]).unwrap();

        // Replay full batch [d1, d2]: d1 sees target state (different key order) -> no-op; d2 applies.
        fx.store.apply_deltas("op-replay", &[d1.clone(), d2.clone()]).unwrap();
        // Second replay is pure no-op.
        let path = fx.config().base.join("integration-queue.json");
        let stat_before = fs::metadata(&path).unwrap();
        fx.store.apply_deltas("op-replay-2", &[d1, d2]).unwrap();
        let stat_after = fs::metadata(&path).unwrap();
        assert_eq!(stat_before.ino(), stat_after.ino());
    }

    #[test]
    fn group3_disjoint_key_concurrent_splice_preservation() {
        let fx = TestFixture::new("g3-disjoint");
        fs::write(
            fx.config().base.join("report.json"),
            r#"{"stats":{},"identities":[{"name":"Alice","vids":[{"vid":"v1","s":0.9},{"vid":"v2","s":0.8}]}]}"#,
        )
        .unwrap();

        // Op A edits v1 across queue, path overrides, archive history, review-decisions, report[Alice,v1]
        // while Op B edits v2 across the very same files with disjoint keys.
        let op_a = vec![
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"vid": "v1", "creator": "Alice"})),
            },
            RecordDelta {
                doc: DocId::VideoPathOverrides,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("/p/v1.mp4")),
            },
            RecordDelta {
                doc: DocId::ArchiveHistory,
                key: RecordKey::ArchiveEntry {
                    vid: "v1".into(),
                    op_id: "op-a".into(),
                },
                before: None,
                after: Some(json!({"vid": "v1", "operation_id": "op-a"})),
            },
            RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("approved")),
            },
            RecordDelta {
                doc: DocId::Report,
                key: RecordKey::PersonVid {
                    person: "Alice".into(),
                    vid: "v1".into(),
                },
                before: Some(json!({"vid": "v1", "s": 0.9})),
                after: None,
            },
        ];

        let op_b = vec![
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("v2".into()),
                before: None,
                after: Some(json!({"vid": "v2", "creator": "Bob"})),
            },
            RecordDelta {
                doc: DocId::VideoPathOverrides,
                key: RecordKey::Vid("v2".into()),
                before: None,
                after: Some(json!("/p/v2.mp4")),
            },
            RecordDelta {
                doc: DocId::ArchiveHistory,
                key: RecordKey::ArchiveEntry {
                    vid: "v2".into(),
                    op_id: "op-b".into(),
                },
                before: None,
                after: Some(json!({"vid": "v2", "operation_id": "op-b"})),
            },
            RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid("v2".into()),
                before: None,
                after: Some(json!("rejected")),
            },
            RecordDelta {
                doc: DocId::Report,
                key: RecordKey::PersonVid {
                    person: "Alice".into(),
                    vid: "v2".into(),
                },
                before: Some(json!({"vid": "v2", "s": 0.8})),
                after: Some(json!({"vid": "v2", "s": 0.99})),
            },
        ];

        fx.store.apply_deltas("op-a", &op_a).unwrap();
        fx.store.apply_deltas("op-b", &op_b).unwrap();

        assert_eq!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("v1".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("Alice")
        );
        assert_eq!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("v2".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("Bob")
        );
        assert_eq!(
            fx.store
                .read_record(DocId::ReviewDecisions, &RecordKey::Vid("v1".into()))
                .unwrap(),
            Some(json!("approved"))
        );
        assert_eq!(
            fx.store
                .read_record(DocId::ReviewDecisions, &RecordKey::Vid("v2".into()))
                .unwrap(),
            Some(json!("rejected"))
        );
        assert!(
            fx.store
                .read_record(
                    DocId::Report,
                    &RecordKey::PersonVid {
                        person: "Alice".into(),
                        vid: "v1".into()
                    }
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fx.store
                .read_record(
                    DocId::Report,
                    &RecordKey::PersonVid {
                        person: "Alice".into(),
                        vid: "v2".into()
                    }
                )
                .unwrap()
                .unwrap()["s"],
            json!(0.99)
        );
    }

    #[test]
    fn group4_same_key_conflict_rejects_with_zero_partial_disk_writes() {
        let fx = TestFixture::new("g4-atomicity");
        fx.store
            .apply_deltas(
                "seed",
                &[RecordDelta {
                    doc: DocId::VideoPathOverrides,
                    key: RecordKey::Vid("v1".into()),
                    before: None,
                    after: Some(json!("/external-edit.mp4")),
                }],
            )
            .unwrap();

        let queue_path = fx.config().base.join("integration-queue.json");
        assert!(!queue_path.exists());

        // First delta is valid against disk; second delta has drifted `before` (`None` vs `Some(...)`).
        let bad_batch = vec![
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"vid": "v1", "creator": "Alice"})),
            },
            RecordDelta {
                doc: DocId::VideoPathOverrides,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("/stale-write.mp4")),
            },
        ];

        let err = fx.store.apply_deltas("op-conflict", &bad_batch).unwrap_err();
        assert_eq!(err.status, 409);
        // Atomicity: first document must NOT be written when second delta fails!
        assert!(!queue_path.exists());
        assert_eq!(
            fx.store
                .read_record(DocId::VideoPathOverrides, &RecordKey::Vid("v1".into()))
                .unwrap(),
            Some(json!("/external-edit.mp4"))
        );
    }

    #[test]
    fn group5_interleaved_rollback_symmetry_and_double_rollback() {
        let fx = TestFixture::new("g5-rollback");
        let op1 = vec![
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!({"vid": "v1", "creator": "Alice"})),
            },
            RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("approved")),
            },
            RecordDelta {
                doc: DocId::VideoPathOverrides,
                key: RecordKey::Vid("v1".into()),
                before: None,
                after: Some(json!("/v1.mp4")),
            },
        ];
        // Partial op1 (only first delta applied before simulated crash), interleaved with op2 on v2.
        fx.store.apply_deltas("op1-partial", &op1[..1]).unwrap();
        let op2 = vec![
            RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid("v2".into()),
                before: None,
                after: Some(json!({"vid": "v2", "creator": "Bob"})),
            },
            RecordDelta {
                doc: DocId::ReviewDecisions,
                key: RecordKey::Vid("v2".into()),
                before: None,
                after: Some(json!("rejected")),
            },
        ];
        fx.store.apply_deltas("op2", &op2).unwrap();

        // Roll back ALL of op1 cleanly: applied delta reverts, unapplied deltas are no-op, op2 stays!
        fx.store.rollback_deltas("op1-rb", &op1).unwrap();
        fx.store.rollback_deltas("op1-rb-twice", &op1).unwrap();

        assert!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("v1".into()))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("v2".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("Bob")
        );
        assert_eq!(
            fx.store
                .read_record(DocId::ReviewDecisions, &RecordKey::Vid("v2".into()))
                .unwrap(),
            Some(json!("rejected"))
        );

        // WholeArtifact rollback symmetry (when file was absent before).
        let whole = vec![RecordDelta {
            doc: DocId::Promoted,
            key: RecordKey::WholeArtifact,
            before: None,
            after: Some(json!([{"vid": "vp1"}])),
        }];
        fx.store.apply_deltas("op-pub", &whole).unwrap();
        assert!(fx.config().base.join("promoted.json").exists());
        fx.store.rollback_deltas("op-pub-rb", &whole).unwrap();
        assert!(!fx.config().base.join("promoted.json").exists());
    }

    #[test]
    fn group6_malformed_json_bad_wrappers_and_symlink_refusals() {
        let fx = TestFixture::new("g6-malformed");

        // Wrong top-level type
        fs::write(fx.config().base.join("integration-queue.json"), "{}").unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("v1".into()))
                .unwrap_err()
                .status,
            503
        );

        // Bad external-profiles wrapper
        fs::create_dir_all(fx.config().base.join("external-profiles")).unwrap();
        fs::write(
            fx.config().base.join("external-profiles/manual-links.json"),
            r#"{"version":2,"source":"nv-pu-sa","links":[]}"#,
        )
        .unwrap();
        assert_eq!(
            fx.store
                .read_record(
                    DocId::ManualLinks,
                    &RecordKey::PersonAccount {
                        person: "A".into(),
                        account_key: "k".into()
                    }
                )
                .unwrap_err()
                .status,
            503
        );

        // Bad review-decisions: non-string item, and overlapping vid in approved & rejected
        fs::write(
            fx.config().base.join("review-decisions.json"),
            r#"{"approved":[123],"rejected":[]}"#,
        )
        .unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::ReviewDecisions, &RecordKey::Vid("v1".into()))
                .unwrap_err()
                .status,
            503
        );
        fs::write(
            fx.config().base.join("review-decisions.json"),
            r#"{"approved":["dup"],"rejected":["dup"]}"#,
        )
        .unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::ReviewDecisions, &RecordKey::Vid("dup".into()))
                .unwrap_err()
                .status,
            503
        );

        // Malformed JSON syntax
        fs::write(fx.config().base.join("people-deleted.json"), "{broken").unwrap();
        assert!(
            fx.store
                .read_record(DocId::PeopleDeleted, &RecordKey::Person(PersonKey::creator("A")))
                .is_err()
        );

        // File symlink refusal
        let outside = fx.root.join("outside.json");
        fs::write(&outside, "{}").unwrap();
        symlink(&outside, fx.config().base.join("video-path-overrides.json")).unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::VideoPathOverrides, &RecordKey::Vid("v1".into()))
                .unwrap_err()
                .status,
            409
        );

        // Parent directory symlink refusal (`watermarks` -> outside dir)
        let outside_dir = fx.root.join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        symlink(&outside_dir, fx.config().base.join("watermarks")).unwrap();
        assert_eq!(
            fx.store
                .apply_deltas(
                    "op-sym-dir",
                    &[RecordDelta {
                        doc: DocId::WatermarkResults,
                        key: RecordKey::Vid("v1".into()),
                        before: None,
                        after: Some(json!({"ok": true})),
                    }]
                )
                .unwrap_err()
                .status,
            409
        );
    }

    #[test]
    fn group6b_headerless_empty_external_links_shell_is_empty_and_self_heals() {
        let fx = TestFixture::new("g6b-headerless-shell");
        fs::create_dir_all(fx.config().base.join("external-profiles")).unwrap();
        let manual = fx.config().base.join("external-profiles/manual-links.json");
        let reviewed = fx.config().base.join("external-profiles/reviewed-links.json");
        // Exact production bytes (item 132): 16-byte `{\n "links": []\n}` written by a
        // retired writer, missing `version` and `source`. It used to fail every whole-person
        // operation with 503 `metadata_contract`.
        const SHELL: &[u8; 16] = b"{\n \"links\": []\n}";
        fs::write(&manual, SHELL).unwrap();
        fs::write(&reviewed, SHELL).unwrap();

        // Reads treat the shell as an empty store instead of a broken contract.
        assert_eq!(fx.store.load_doc_opt(DocId::ManualLinks).unwrap(), Some(json!({"links": []})));
        let key = RecordKey::PersonAccount {
            person: "A".into(),
            account_key: "k".into(),
        };
        assert_eq!(fx.store.read_record(DocId::ManualLinks, &key).unwrap(), None);
        assert_eq!(fx.store.read_record(DocId::ReviewedLinks, &key).unwrap(), None);
        fx.store
            .inspect_deltas(&[RecordDelta {
                doc: DocId::ManualLinks,
                key: key.clone(),
                before: None,
                after: None,
            }])
            .unwrap();

        // Deleting nothing leaves the shell untouched (no spurious rewrite of an empty store).
        fx.store
            .apply_deltas(
                "op-shell-noop",
                &[RecordDelta {
                    doc: DocId::ManualLinks,
                    key: key.clone(),
                    before: None,
                    after: None,
                }],
            )
            .unwrap();
        assert_eq!(fs::read(&manual).unwrap(), SHELL);

        // The next real write promotes the shell to the canonical wrapper in place.
        let link = json!({"id":"link-1","creator":"A","profile":{"id":"k","handle":"h","name":"n","description":"d"},"linked_at":"2026-12-19T00:00:00Z","source_fetched_at":"2026-12-19T00:00:00Z"});
        fx.store
            .apply_deltas(
                "op-shell-heal",
                &[RecordDelta {
                    doc: DocId::ManualLinks,
                    key: key.clone(),
                    before: None,
                    after: Some(link.clone()),
                }],
            )
            .unwrap();
        let healed: Value = serde_json::from_slice(&fs::read(&manual).unwrap()).unwrap();
        assert_eq!(
            healed,
            json!({"version": 1, "source": "nv-pu-sa", "links": [link]})
        );
        assert_eq!(
            fx.store.read_record(DocId::ManualLinks, &key).unwrap(),
            Some(link)
        );

        // Same promotion for reviewed-links when its first row arrives.
        let reviewed_link = json!({"person":"A","profile_id":"k","handle":"h","confidence":"reference","evidence":"e","reviewed_at":"2026-12-19T00:00:00Z"});
        fx.store
            .apply_deltas(
                "op-shell-heal-reviewed",
                &[RecordDelta {
                    doc: DocId::ReviewedLinks,
                    key: key.clone(),
                    before: None,
                    after: Some(reviewed_link.clone()),
                }],
            )
            .unwrap();
        let healed: Value = serde_json::from_slice(&fs::read(&reviewed).unwrap()).unwrap();
        assert_eq!(
            healed,
            json!({"version": 1, "source": "nv-pu-sa", "links": [reviewed_link]})
        );

        // Strictness is untouched: rows without a header, or a wrong header, still fail 503.
        for (label, bytes) in [
            ("rows-without-header", r#"{"links":[{"creator":"A","profile":{"id":"k"}}]}"#),
            ("wrong-version", r#"{"version":2,"source":"nv-pu-sa","links":[]}"#),
            ("wrong-source", r#"{"version":1,"source":"other","links":[]}"#),
            ("version-only", r#"{"version":1,"links":[]}"#),
            ("source-only", r#"{"source":"nv-pu-sa","links":[]}"#),
            ("extra-key", r#"{"links":[],"updated_at":"2026-11-07T00:00:00Z"}"#),
            ("links-not-array", r#"{"links":{}}"#),
        ] {
            fs::write(&manual, bytes).unwrap();
            let err = fx
                .store
                .read_record(DocId::ManualLinks, &key)
                .unwrap_err();
            assert_eq!(err.status, 503, "{label}");
            assert_eq!(err.code, "metadata_contract", "{label}");
        }
    }

    #[test]
    fn group7_scopes_preconditions_peach_and_compute_person_deltas() {
        let fx = TestFixture::new("g7-preconditions");
        fx.seed_ledger();

        // EntityScope disjoint vs intersecting across all 5 sets
        let mut s1 = EntityScope::new();
        s1.vids.insert("v1".into());
        assert!(!s1.is_empty());
        let mut s2 = EntityScope::new();
        s2.vids.insert("v2".into());
        assert!(!s1.intersects(&s2));
        s2.global_docs.insert(GlobalDoc::AnalysisPublish);
        let mut s3 = EntityScope::new();
        s3.global_docs.insert(GlobalDoc::AnalysisPublish);
        assert!(s2.intersects(&s3));
        assert_eq!(GlobalDoc::AnalysisPublish.docs().len(), 4);
        assert_eq!(GlobalDoc::HealthFinish.docs().len(), 2);

        // FilePrecondition + TargetAbsent + JsonRecord + PersonDirListing + PersonQueuedVids + PeachAsset
        let alice_dir = fx.config().creators().join("Alice");
        seed_person_dir(&alice_dir, &[("v1.mp4", b"video-bytes")]);
        let v1_path = alice_dir.join("v1.mp4");
        let absent_target = fx.config().creators().join("Bob/v1.mp4");
        let fp = fx.store.file_precondition(&v1_path).unwrap();

        let peach_conn = Connection::open(&fx.config().ledger).unwrap();
        let win_v1 = metadata::win(fx.config(), &v1_path.display().to_string());
        peach_conn
            .execute(
                "INSERT INTO entity(id,kind,canonical_name,normalized_name,metadata_json,created_at,updated_at)
                 VALUES(1,'creator','Alice','alice','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        peach_conn
            .execute(
                "INSERT INTO asset(id,location,path,medium) VALUES(10,'local',?,'video')",
                params![win_v1],
            )
            .unwrap();
        peach_conn
            .execute(
                "INSERT INTO asset_entity(asset_id,entity_id,role,source,confidence,metadata_json,first_seen_at,last_seen_at)
                 VALUES(10,1,'performer','face-curation-8919',0.95,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        drop(peach_conn);

        fx.store
            .apply_deltas(
                "seed-queue",
                &[RecordDelta {
                    doc: DocId::IntegrationQueue,
                    key: RecordKey::Vid("qv1".into()),
                    before: None,
                    after: Some(json!({"vid": "qv1", "creator": "Alice"})),
                }],
            )
            .unwrap();

        let dir_digest = fx
            .store
            .person_dir_listing_digest(&PersonKey::creator("Alice"))
            .unwrap();
        let qvids_digest = fx
            .store
            .person_queued_vids_digest(&PersonKey::creator("Alice"))
            .unwrap();
        let peach_digest = fx.store.peach_asset_digest(&v1_path).unwrap();
        assert!(peach_digest.is_some());
        let rec_digest = fx
            .store
            .record_digest(DocId::IntegrationQueue, &RecordKey::Vid("qv1".into()))
            .unwrap();

        let pset = EntityPreconditionSet {
            scope: s1,
            files: vec![fp],
            records: vec![
                RecordPrecondition::JsonRecord {
                    doc: DocId::IntegrationQueue,
                    key: RecordKey::Vid("qv1".into()),
                    expected_digest: rec_digest,
                },
                RecordPrecondition::PersonDirListing {
                    person: PersonKey::creator("Alice"),
                    listing_digest: dir_digest,
                },
                RecordPrecondition::PersonQueuedVids {
                    person: PersonKey::creator("Alice"),
                    vids_digest: qvids_digest,
                },
                RecordPrecondition::TargetAbsent {
                    path: absent_target.clone(),
                },
                RecordPrecondition::PeachAsset {
                    path: v1_path.clone(),
                    expected_digest: peach_digest,
                },
            ],
        };
        assert!(fx.store.check_preconditions(&pset).is_ok());

        // Trigger PeachAsset drift on asset_entity and verify precise ConflictDetail.
        let peach_conn = Connection::open(&fx.config().ledger).unwrap();
        peach_conn
            .execute(
                "UPDATE asset_entity SET role = 'other' WHERE asset_id = 10",
                [],
            )
            .unwrap();
        drop(peach_conn);
        let c_err = fx.store.check_preconditions(&pset).unwrap_err();
        assert_eq!(c_err.code, "peach_asset_changed");
        assert_eq!(c_err.into_operation_error().http_status, 409);

        // Verify PersonQueuedVids distinguishes Creator vs Channel with same name!
        fx.store
            .apply_deltas(
                "seed-channel-q",
                &[
                    RecordDelta {
                        doc: DocId::ChannelsManual,
                        key: RecordKey::Person(PersonKey::channel("SameName")),
                        before: None,
                        after: Some(json!({"name": "SameName"})),
                    },
                    RecordDelta {
                        doc: DocId::IntegrationQueue,
                        key: RecordKey::Vid("qch1".into()),
                        before: None,
                        after: Some(json!({"vid": "qch1", "creator": "SameName", "target_kind": "channel"})),
                    },
                ],
            )
            .unwrap();

        let ch_deltas = fx
            .store
            .compute_person_deltas(
                &PersonKey::channel("SameName"),
                Some(&PersonKey::channel("NewName")),
            )
            .unwrap();
        fx.store.apply_deltas("ch-merge", &ch_deltas).unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::IntegrationQueue, &RecordKey::Vid("qch1".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("NewName")
        );

        // Compute & apply Creator merge deltas across all creator-referenced docs.
        fx.store
            .apply_deltas(
                "seed-creator-merge",
                &[
                    RecordDelta {
                        doc: DocId::PeopleManual,
                        key: RecordKey::Person(PersonKey::creator("Alice")),
                        before: None,
                        after: Some(json!({"name": "Alice"})),
                    },
                    RecordDelta {
                        doc: DocId::TemplateOverrides,
                        key: RecordKey::Person(PersonKey::creator("Alice")),
                        before: None,
                        after: Some(json!({"groups": ["a"]})),
                    },
                    RecordDelta {
                        doc: DocId::PersonRenames,
                        key: RecordKey::Person(PersonKey::creator("LegacyAlice")),
                        before: None,
                        after: Some(json!("Alice")),
                    },
                    RecordDelta {
                        doc: DocId::WatermarkMappings,
                        key: RecordKey::WatermarkHandle("wm1".into()),
                        before: None,
                        after: Some(json!({"key": "wm1", "kind": "person", "creator": "Alice"})),
                    },
                    RecordDelta {
                        doc: DocId::WatermarkMappings,
                        key: RecordKey::WatermarkHandle("wm-src".into()),
                        before: None,
                        after: Some(json!({"key": "wm-src", "kind": "source", "creator": "Alice"})),
                    },
                    RecordDelta {
                        doc: DocId::PersonRejections,
                        key: RecordKey::PersonVid {
                            person: "Alice".into(),
                            vid: "qv1".into(),
                        },
                        before: None,
                        after: Some(json!({"person": "Alice", "vid": "qv1"})),
                    },
                    RecordDelta {
                        doc: DocId::ManualLinks,
                        key: RecordKey::PersonAccount {
                            person: "Alice".into(),
                            account_key: "k1".into(),
                        },
                        before: None,
                        after: Some(json!({"creator": "Alice", "profile": {"id": "k1"}})),
                    },
                    RecordDelta {
                        doc: DocId::ReviewedLinks,
                        key: RecordKey::PersonAccount {
                            person: "Alice".into(),
                            account_key: "k1".into(),
                        },
                        before: None,
                        after: Some(json!({"person": "Alice", "profile_id": "k1"})),
                    },
                    RecordDelta {
                        doc: DocId::ClaimsDetail,
                        key: RecordKey::PersonVid {
                            person: "Alice".into(),
                            vid: "qv1".into(),
                        },
                        before: None,
                        after: Some(json!({"name": "Alice", "vid": "qv1", "s": 0.9})),
                    },
                    RecordDelta {
                        doc: DocId::Report,
                        key: RecordKey::Person(PersonKey::creator("Alice")),
                        before: None,
                        after: Some(json!({"name": "Alice", "vids": [{"vid": "qv1"}]})),
                    },
                    RecordDelta {
                        doc: DocId::Report,
                        key: RecordKey::Person(PersonKey::creator("Bob")),
                        before: None,
                        after: Some(json!({"name": "Bob", "vids": [{"vid": "bv1"}]})),
                    },
                ],
            )
            .unwrap();

        let merge_deltas = fx
            .store
            .compute_person_deltas(
                &PersonKey::creator("Alice"),
                Some(&PersonKey::creator("Bob")),
            )
            .unwrap();
        fx.store.apply_deltas("merge-alice-bob", &merge_deltas).unwrap();

        assert_eq!(
            fx.store
                .read_record(DocId::PersonRenames, &RecordKey::Person(PersonKey::creator("LegacyAlice")))
                .unwrap(),
            Some(json!("Bob"))
        );
        assert_eq!(
            fx.store
                .read_record(DocId::PersonRenames, &RecordKey::Person(PersonKey::creator("Alice")))
                .unwrap(),
            Some(json!("Bob"))
        );
        assert_eq!(
            fx.store
                .read_record(DocId::WatermarkMappings, &RecordKey::WatermarkHandle("wm1".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("Bob")
        );
        // Source watermark must NOT be renamed when kind != "person".
        assert_eq!(
            fx.store
                .read_record(DocId::WatermarkMappings, &RecordKey::WatermarkHandle("wm-src".into()))
                .unwrap()
                .unwrap()["creator"],
            json!("Alice")
        );
        let bob_report = fx
            .store
            .read_record(DocId::Report, &RecordKey::Person(PersonKey::creator("Bob")))
            .unwrap()
            .unwrap();
        assert_eq!(bob_report["vids"].as_array().unwrap().len(), 2);

        // Full rollback of creator merge restores exact pre-merge state!
        fx.store
            .rollback_deltas("rb-merge", &merge_deltas)
            .unwrap();
        let alice_report = fx
            .store
            .read_record(DocId::Report, &RecordKey::Person(PersonKey::creator("Alice")))
            .unwrap();
        assert!(alice_report.is_some());
        assert_eq!(
            fx.store
                .read_record(DocId::PersonRenames, &RecordKey::Person(PersonKey::creator("LegacyAlice")))
                .unwrap(),
            Some(json!("Alice"))
        );
        assert!(
            fx.store
                .read_record(DocId::PersonRenames, &RecordKey::Person(PersonKey::creator("Alice")))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn record_key_and_delta_serde_roundtrip_all_variants() {
        let keys = vec![
            RecordKey::Vid("v1".into()),
            RecordKey::ArchiveEntry {
                vid: "v2".into(),
                op_id: "op-1".into(),
            },
            RecordKey::Person(PersonKey::creator("Alice")),
            RecordKey::Person(PersonKey::channel("NewsCh")),
            RecordKey::StagedPath("/media/pikpak/.face-cleanup-staging/a.mp4".into()),
            RecordKey::WatermarkHandle("deadbeef".into()),
            RecordKey::PersonVid {
                person: "Alice".into(),
                vid: "v3".into(),
            },
            RecordKey::PersonAccount {
                person: "Alice".into(),
                account_key: "acc-1".into(),
            },
            RecordKey::ClusterId("c1".into()),
            RecordKey::ClusterVid {
                cid: "c1".into(),
                vid: "v4".into(),
            },
            RecordKey::VideoHealthHeader,
            RecordKey::WholeArtifact,
        ];
        for key in keys {
            let delta = RecordDelta {
                doc: DocId::IntegrationQueue,
                key,
                before: Some(json!({"vid": "v1"})),
                after: None,
            };
            let encoded = serde_json::to_string(&delta).expect("RecordDelta must serialize");
            let decoded: RecordDelta =
                serde_json::from_str(&encoded).expect("RecordDelta must deserialize");
            assert_eq!(decoded, delta);
        }
    }

    #[test]
    fn video_health_header_preserves_records_across_apply_idempotency_and_rollback() {
        let fx = TestFixture::new("vh-header");

        // 1. Create video-health.json header from absent state.
        let header_start = json!({
            "status": "running",
            "run_id": "run-1",
            "started_at": "2026-12-13T00:00:00Z",
            "schema": 2,
        });
        let delta_start = RecordDelta {
            doc: DocId::VideoHealth,
            key: RecordKey::VideoHealthHeader,
            before: None,
            after: Some(header_start.clone()),
        };
        fx.store
            .apply_deltas("vh-1", std::slice::from_ref(&delta_start))
            .unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::VideoHealth, &RecordKey::VideoHealthHeader)
                .unwrap(),
            Some(header_start.clone())
        );

        // 2. Seed 120 video records in `records` via Vid deltas.
        let rec_deltas: Vec<RecordDelta> = (0..120)
            .map(|i| RecordDelta {
                doc: DocId::VideoHealth,
                key: RecordKey::Vid(format!("v-{i}")),
                before: None,
                after: Some(json!({"status": "healthy", "hidden": false, "index": i})),
            })
            .collect();
        fx.store.apply_deltas("vh-seed", &rec_deltas).unwrap();

        // 3. Update header while preserving all 120 `records` entries.
        let header_next = json!({
            "status": "interrupted",
            "run_id": "run-1",
            "started_at": "2026-12-13T00:00:00Z",
            "completed_at": "2026-12-13T00:01:00Z",
            "error": "stopped",
            "schema": 2,
        });
        let delta_upd = RecordDelta {
            doc: DocId::VideoHealth,
            key: RecordKey::VideoHealthHeader,
            before: Some(header_start.clone()),
            after: Some(header_next.clone()),
        };
        fx.store
            .apply_deltas("vh-2", std::slice::from_ref(&delta_upd))
            .unwrap();
        // Idempotent re-apply succeeds.
        fx.store
            .apply_deltas("vh-2", std::slice::from_ref(&delta_upd))
            .unwrap();

        let disk_after = fx.store.load_doc_opt(DocId::VideoHealth).unwrap().unwrap();
        assert_eq!(disk_after["status"], "interrupted");
        assert_eq!(disk_after["records"].as_object().unwrap().len(), 120);

        // 4. Add one more concurrent record (v-120), then roll back header update -> v-120 survives!
        let rec_extra = RecordDelta {
            doc: DocId::VideoHealth,
            key: RecordKey::Vid("v-120".into()),
            before: None,
            after: Some(json!({"status": "corrupt", "hidden": true})),
        };
        fx.store.apply_deltas("vh-extra", &[rec_extra]).unwrap();

        fx.store.rollback_deltas("vh-rb2", &[delta_upd]).unwrap();
        assert_eq!(
            fx.store
                .read_record(DocId::VideoHealth, &RecordKey::VideoHealthHeader)
                .unwrap(),
            Some(header_start)
        );
        let disk_rb2 = fx.store.load_doc_opt(DocId::VideoHealth).unwrap().unwrap();
        assert_eq!(disk_rb2["records"].as_object().unwrap().len(), 121);
        assert_eq!(disk_rb2["records"]["v-120"]["hidden"], true);

        // 5. Rolling back the initial header creation preserves non-empty `records` rather than deleting the file.
        fx.store.rollback_deltas("vh-rb1", &[delta_start]).unwrap();
        let disk_rb1 = fx.store.load_doc_opt(DocId::VideoHealth).unwrap().unwrap();
        assert!(disk_rb1.get("status").is_none());
        assert_eq!(disk_rb1["records"].as_object().unwrap().len(), 121);
    }
}
