//! Sidecars never become processing tasks. The writer admits each set as a normal
//! rollback-capable operation, after the owning videos have durable receipts.
use crate::{config::Config, engine::Engine, files, model::*, native::DomainSnapshot};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

fn ext(p: &Path) -> String {
    p.extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_lowercase()
}
fn image(p: &Path) -> bool {
    matches!(
        ext(p).as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "heic" | "bmp" | "tif" | "tiff"
    )
}
pub(crate) fn auxiliary(p: &Path) -> bool {
    image(p)
        || matches!(
            ext(p).as_str(),
            "nfo" | "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "txt"
        )
}
fn video(p: &Path) -> bool {
    matches!(
        ext(p).as_str(),
        "mp4"
            | "mov"
            | "m4v"
            | "avi"
            | "mkv"
            | "ts"
            | "mts"
            | "m2ts"
            | "wmv"
            | "webm"
            | "flv"
            | "mpg"
            | "mpeg"
            | "3gp"
            | "vob"
            | "mxf"
            | "rmvb"
    )
}
fn stem(p: &Path) -> String {
    files::folded_name(p.file_stem().and_then(|v| v.to_str()).unwrap_or_default())
}
fn eligible(c: &Config, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(c.media.join("pikpak")) else {
        return false;
    };
    rel.components().all(|part| {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        name.to_str().is_some_and(|s| {
            !s.starts_with('.')
                && !matches!(files::folded_name(s).as_str(), "channels" | "creators")
        })
    })
}
fn isolated(c: &Config, p: &Path) -> bool {
    eligible(c, p)
        && p.strip_prefix(c.media.join("pikpak"))
            .unwrap()
            .components()
            .count()
            >= 2
}
fn owned(uid: u32, gid: u32) -> bool {
    uid == 1000 && gid == 1000
}
#[derive(Default)]
struct Inventory {
    files: BTreeMap<PathBuf, String>,
    videos: BTreeSet<PathBuf>,
    children: Vec<PathBuf>,
    unsafe_entry: bool,
}
fn inventory(c: &Config, p: &Path) -> Result<Inventory> {
    if !eligible(c, p) {
        return Err(Error::conflict("目录超出整理范围"));
    }
    files::directory(p)?;
    let mut inv = Inventory::default();
    for entry in fs::read_dir(p)? {
        let e = entry?;
        let f = e.path();
        let t = e.file_type()?;
        if t.is_dir() {
            inv.children.push(f);
            continue;
        }
        if !t.is_file() || f.to_str().is_none() {
            inv.unsafe_entry = true;
            continue;
        }
        if video(&f) {
            inv.videos.insert(f);
        } else if auxiliary(&f) && !e.file_name().to_string_lossy().starts_with('.') {
            let stat = fs::symlink_metadata(&f)?;
            if !stat.is_file() || stat.len() == 0 {
                inv.unsafe_entry = true;
                continue;
            }
            inv.files
                .insert(f.clone(), files::fingerprint(f.to_str().unwrap(), &stat));
        } else {
            inv.unsafe_entry = true
        }
    }
    Ok(inv)
}
impl Inventory {
    fn leaf(&self) -> bool {
        self.children.is_empty() && !self.unsafe_entry
    }
    fn pack(&self) -> bool {
        self.leaf() && self.videos.is_empty() && self.files.keys().any(|p| image(p))
    }
}
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
type Cache = Option<(PathBuf, Instant, Vec<Value>)>;
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
pub fn list(c: &Config, q: &str, offset: usize) -> Result<Value> {
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| Error::conflict("目录缓存不可用"))?;
    let root = c.media.join("pikpak");
    if !matches!(cache.as_ref(),Some((p,t,_)) if p==&root&&t.elapsed().as_secs()<30) {
        let mut pending = vec![root.clone()];
        let mut rows = vec![];
        while let Some(dir) = pending.pop() {
            let inv = inventory(c, &dir)?;
            if isolated(c, &dir) && inv.pack() {
                let samples: Vec<_> = inv
                    .files
                    .keys()
                    .filter(|p| image(p))
                    .take(4)
                    .map(|p| p.strip_prefix(&root).unwrap())
                    .collect();
                rows.push(json!({"dir":dir.strip_prefix(&root).unwrap(),"count":inv.files.len(),"samples":samples,"version":hash(&inv.files)}));
            }
            pending.extend(inv.children.into_iter().filter(|p| eligible(c, p)));
        }
        rows.sort_by(|a, b| a["dir"].as_str().cmp(&b["dir"].as_str()));
        *cache = Some((root, Instant::now(), rows));
    }
    let q = q.to_lowercase();
    let rows: Vec<_> = cache
        .as_ref()
        .unwrap()
        .2
        .iter()
        .filter(|r| r["dir"].as_str().unwrap().to_lowercase().contains(&q))
        .collect();
    Ok(json!({"total":rows.len(),"items":rows.iter().skip(offset).take(24).collect::<Vec<_>>()}))
}
pub fn sample(c: &Config, rel: &str) -> Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::io::Read;
    let p = c.media.join("pikpak").join(rel);
    let dir = p.parent().ok_or_else(|| Error::conflict("图片路径无效"))?;
    if !isolated(c, dir) || !image(&p) || Path::new(rel).is_absolute() {
        return Err(Error::conflict("图片路径无效"));
    }
    let inv = inventory(c, dir)?;
    if !inv.pack() || !inv.files.contains_key(&p) {
        return Err(Error::conflict("图集已变化"));
    }
    let f: fs::File = openat(
        files::directory(dir)?,
        p.file_name().unwrap(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into();
    if !f.metadata()?.is_file() || f.metadata()?.len() > 20_000_000 {
        return Err(Error::conflict("无法预览图片"));
    }
    let mut data = vec![];
    f.take(20_000_000).read_to_end(&mut data)?;
    Ok(data)
}
fn make(
    c: &Config,
    r: Request,
    scope: MoveScope,
    entries: Vec<(PathBuf, PathBuf, String)>,
    data: Value,
) -> Result<Plan> {
    let target = match &scope.destination {
        ScopeRoot::Person(s) => s.clone(),
        _ => String::new(),
    };
    let mut dirs = BTreeSet::new();
    let mut folded = BTreeMap::new();
    let mut moves = vec![];
    let mut used = BTreeSet::new();
    for (src, dst, version) in entries {
        let stat = fs::symlink_metadata(&src)?;
        if c.fixture.is_none() && !owned(stat.uid(), stat.gid()) {
            return Err(Error::conflict("文件属主不是 1000:1000"));
        }
        let mut parent = dst.parent().unwrap();
        while !parent.try_exists()? {
            dirs.insert(parent.display().to_string());
            parent = parent
                .parent()
                .ok_or_else(|| Error::conflict("目标路径无效"))?
        }
        files::directory(parent)?;
        let mut candidate = dst.clone();
        for n in 2..=10001 {
            if files::cached_case_insensitive_entries(&mut folded, &candidate)?.is_empty()
                && used.insert(files::folded_path(&candidate))
            {
                break;
            }
            if matches!(scope.destination, ScopeRoot::Unorganized) || n > 10000 {
                return Err(Error::conflict("原路径已被占用"));
            }
            candidate = dst.with_file_name(format!(
                "{} ({n}).{}",
                dst.file_stem().unwrap().to_string_lossy(),
                ext(&dst)
            ));
        }
        let file = FileMove {
            src: src.display().to_string(),
            dst: candidate.display().to_string(),
            size: stat.len(),
            version,
            vids: vec![],
        };
        files::check_move(c, &scope, &file)?;
        moves.push(file);
    }
    if moves.is_empty() || moves.len() > 5000 {
        return Err(Error::conflict("文件数量超出范围"));
    }
    let mut plan = Plan {
        id: r.id.clone(),
        action: r.action.clone(),
        person: String::new(),
        target_person: target,
        request: r,
        total_bytes: moves.iter().map(|f| f.size).sum(),
        directories: dirs.into_iter().collect(),
        version: String::new(),
        ledger_version: String::new(),
        metadata_version: String::new(),
        execution: Some(ExecutionIntent {
            scopes: vec![scope; moves.len()],
            failure_policy: FailurePolicy::Rollback,
            stores: AffectedStores {
                ledger: true,
                jobs: false,
                faces: false,
            },
            data,
            result: json!({}),
        }),
        files: moves,
    };
    let stamp: String = crate::db::open_readonly(&c.ledger)?.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        [],
        |r| r.get(0),
    )?;
    plan.execution.as_mut().unwrap().data["timestamp"] = stamp.into();
    plan.version = hash(&plan);
    Ok(plan)
}
pub fn pack(c: &Config, r: Request) -> Result<Plan> {
    let b = r
        .payload
        .as_ref()
        .ok_or_else(|| Error::conflict("缺少图集"))?;
    let rel = Path::new(b["dir"].as_str().unwrap_or(""));
    let p = c.media.join("pikpak").join(rel);
    if rel.is_absolute() || !isolated(c, &p) {
        return Err(Error::conflict("请选择独立图集"));
    }
    let inv = inventory(c, &p)?;
    if !inv.pack() || b["version"] != hash(&inv.files) {
        return Err(Error::conflict("图集已变化，请刷新"));
    }
    let name = r.person.trim();
    let (dst, destination) = match b["kind"].as_str() {
        Some("creator") => {
            files::validate_name(name)?;
            let n = crate::person_registration::existing_spelling(c, name)?;
            (c.creators().join(&n), ScopeRoot::Person(n))
        }
        Some("peach") => {
            files::validate_name(name)?;
            (c.jav().join(name), ScopeRoot::Jav)
        }
        Some("stage") => (
            crate::staging::root(c).join("image-packs").join(&r.id),
            ScopeRoot::Staging,
        ),
        _ => return Err(Error::conflict("整理方式无效")),
    };
    let entries = inv
        .files
        .into_iter()
        .map(|(s, v)| {
            let d = dst.join(s.file_name().unwrap());
            (s, d, v)
        })
        .collect();
    make(
        c,
        r,
        MoveScope {
            source: ScopeRoot::Unorganized,
            destination,
        },
        entries,
        json!({}),
    )
}
pub fn snapshot(c: &Config, p: &Plan) -> Result<DomainSnapshot> {
    let mut metadata = crate::metadata::Snapshot::default();
    if matches!(
        p.execution.as_ref().unwrap().scopes[0].destination,
        ScopeRoot::Staging
    ) {
        use crate::record_store::{DocId, RecordDelta, RecordKey};
        for f in &p.files {
            metadata.record_deltas.push(RecordDelta{doc:DocId::StagingOrigins,key:RecordKey::StagedPath(f.dst.clone()),before:None,after:Some(json!({"operation":p.id,"original_path":f.src,"action":p.action,"vids":[],"person":"","source":"native-receipt"}))})
        }
    }
    Ok(DomainSnapshot {
        metadata,
        ledger: Some(crate::person_ledger::snapshot(c, p)?),
    })
}
pub fn relevant(p: &Plan) -> bool {
    matches!(
        p.action.as_str(),
        "archive"
            | "auto-archive"
            | "review-confirm-archive"
            | "review-peach-handoff"
            | "review-delete"
            | "archive-unarchive"
    )
}
fn parent(s: &str) -> &Path {
    Path::new(s).parent().unwrap()
}
// The queue can contain many rows from one folder. Read each directory once.
#[derive(Default)]
pub(crate) struct PreviewCache(BTreeMap<PathBuf, Option<Inventory>>);
impl PreviewCache {
    pub fn version(&mut self, c: &Config, src: &str) -> Option<String> {
        let dir = parent(src);
        let inv = self
            .0
            .entry(dir.to_owned())
            .or_insert_with(|| inventory(c, dir).ok())
            .as_ref()?;
        if inv.files.is_empty() {
            return None;
        }
        if inv.leaf() && isolated(c, dir) {
            return Some(hash(&(&inv.files, &inv.videos)));
        }
        let key = stem(Path::new(src));
        let related: Vec<_> = inv
            .files
            .iter()
            .filter(|(path, _)| stem(path) == key)
            .collect();
        (!related.is_empty()).then(|| hash(&related))
    }
}
// A disjoint handoff can settle between preview and apply. Freeze only the
// permitted sidecars. Re-evaluate video ownership under the writer gate.
pub fn seal_preview(c: &Config, plan: &mut Plan) {
    let inventory = capture(c, plan);
    let mut allowed = serde_json::Map::new();
    for folder in inventory.as_object().into_iter().flatten().map(|(_, v)| v) {
        if let Some(files) = folder["files"].as_object() {
            allowed.extend(files.clone());
        }
    }
    plan.execution.as_mut().unwrap().data["preview_sidecars"] = Value::Object(allowed);
    plan.version.clear();
    plan.version = hash(plan);
}
pub fn capture(c: &Config, p: &Plan) -> Value {
    let mut dirs = BTreeMap::new();
    if !matches!(p.action.as_str(), "archive-unarchive" | "review-delete") {
        for dir in p
            .files
            .iter()
            .map(|f| parent(&f.src))
            .collect::<BTreeSet<_>>()
        {
            if let Ok(mut inv) = inventory(c, dir) {
                let leaf = inv.leaf() && isolated(c, dir);
                if !leaf {
                    let stems: BTreeSet<_> = p
                        .files
                        .iter()
                        .filter(|f| parent(&f.src) == dir)
                        .map(|f| stem(Path::new(&f.src)))
                        .collect();
                    inv.files.retain(|path, _| stems.contains(&stem(path)));
                    inv.videos.retain(|path| stems.contains(&stem(path)));
                }
                if let Some(allowed) = p
                    .execution
                    .as_ref()
                    .and_then(|e| e.data["preview_sidecars"].as_object())
                {
                    inv.files.retain(|path, version| {
                        allowed.get(path.to_str().unwrap()).and_then(Value::as_str)
                            == Some(version.as_str())
                    });
                }
                dirs.insert(
                    dir,
                    json!({"files":inv.files,"videos":inv.videos,"leaf":leaf}),
                );
            }
        }
    }
    json!(dirs)
}

// Match local paths, mapped Peach paths, and historical mount prefixes.
fn key(path: &str) -> String {
    let normalized = files::folded_name(&path.replace('\\', "/"));
    normalized
        .split_once("/pikpak/")
        .map_or(normalized.clone(), |(_, rel)| format!("pikpak/{rel}"))
}
fn dir_key(src: &str) -> String {
    let normalized = key(src);
    normalized
        .rsplit_once('/')
        .map_or("", |(d, _)| d)
        .to_owned()
}
fn history_agrees(c: &Config, dir: &Path, proofs: &BTreeMap<String, Value>) -> Result<bool> {
    let history = crate::review::read(c, "archive-history.json", json!([]))?.1;
    let Some(rows) = history.as_array() else {
        return Ok(false);
    };
    let dir = key(&dir.to_string_lossy());
    for row in rows {
        if row["undone"] == true {
            continue;
        }
        let Some(src) = ["original_path", "src", "win_src", "path", "vid"]
            .iter()
            .find_map(|k| {
                row[*k]
                    .as_str()
                    .filter(|s| s.contains('/') || s.contains('\\'))
            })
        else {
            continue;
        };
        if dir_key(src) != dir {
            continue;
        }
        let Some(dst) = row["dst"].as_str().or_else(|| row["win_dst"].as_str()) else {
            return Ok(false);
        };
        if !proofs.get(&key(dst)).is_some_and(|v| {
            v["src"] == key(src) && v["op"] == crate::record_store::extract_archive_op_id(row)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}
// Older Peach handoffs and deletions have no archive-history entry. Index
// their original directories once, including rows from the previous schema.
fn index_legacy(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM companion_legacy WHERE dir=':indexed')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    {
        let mut stmt=tx.prepare("SELECT json_extract(f.value,'$.src') FROM operations o JOIN json_each(o.plan,'$.files') f WHERE o.status='complete' AND json_extract(o.plan,'$.action') IN ('archive','review-confirm-archive','auto-archive','review-delete','review-peach-handoff') AND json_extract(o.result,'$.companion_indexes') IS NULL")?;
        for src in stmt.query_map([], |r| r.get::<_, Option<String>>(0))? {
            if let Some(src) = src? {
                tx.execute(
                    "INSERT OR IGNORE INTO companion_legacy VALUES(?)",
                    [dir_key(&src)],
                )?;
            }
        }
    }
    let dirs = tx
        .prepare("SELECT DISTINCT dir FROM companion_videos")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for dir in dirs {
        tx.execute(
            "UPDATE companion_videos SET dir=? WHERE dir=?",
            params![key(&dir), dir],
        )?;
    }
    tx.execute("INSERT INTO companion_legacy VALUES(':indexed')", [])?;
    tx.commit()?;
    Ok(())
}
// Resolve prior moves independently of their current location. On undo the
// archived path has already disappeared, but its copy digest is still binding.
struct CommittedMove {
    file: FileMove,
    evidence: files::MoveEvidence,
    inherited: Option<String>,
}
impl CommittedMove {
    fn version(&self) -> Option<String> {
        files::verified_destination_version(&self.file, &self.evidence, self.inherited.as_deref())
    }

    fn digest(&self) -> Option<&str> {
        self.inherited
            .as_deref()
            .or_else(|| self.evidence.copy.as_ref()?.digest.as_deref())
    }
}

fn verified_move_version(
    db: &Connection,
    plan: &Plan,
    index: usize,
    file: &FileMove,
) -> Option<String> {
    let evidence = crate::store::read_file_evidence(db, &plan.id, index).ok()?;
    let forward = if is_restore(plan) {
        let child = plan.execution.as_ref()?.data["undo_links"][&file.src].as_str()?;
        Some(committed_move(db, child, None, &file.src)?)
    } else if plan.action == "archive-unarchive" {
        let data = &plan.execution.as_ref()?.data;
        let op = data["history_op_id"].as_str()?;
        let original = data["original_path"].as_str()?;
        Some(archive_move(db, op, original, &file.src)?)
    } else {
        None
    };
    let inherited = forward.as_ref().and_then(CommittedMove::digest);
    files::verified_destination_version(file, &evidence, inherited)
}

pub(crate) fn archive_version(
    db: &Connection,
    op: &str,
    original: &str,
    archived: &str,
) -> Option<String> {
    archive_move(db, op, original, archived)?.version()
}

fn archive_move(
    db: &Connection,
    op: &str,
    original: &str,
    archived: &str,
) -> Option<CommittedMove> {
    use rusqlite::OptionalExtension;
    let rename: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT move_id,digest FROM companion_renames WHERE op=? AND src=? AND dst=?",
            params![op, original, archived],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()?;
    if let Some((id, digest)) = rename {
        let raw:String=db.query_row("SELECT json_extract(plan,'$.files[0]') FROM operations WHERE id=? AND status='complete' AND json_extract(plan,'$.action')='rename-file'",[&id],|r|r.get(0)).ok()?;
        let file: FileMove = serde_json::from_str(&raw).ok()?;
        if file.dst != archived {
            return None;
        }
        let evidence = crate::store::read_file_evidence(db, &id, 0).ok()?;
        return Some(CommittedMove {
            file,
            evidence,
            inherited: digest,
        });
    }
    committed_move(db, op, Some(original), archived)
}
fn committed_move(
    db: &Connection,
    op: &str,
    original: Option<&str>,
    archived: &str,
) -> Option<CommittedMove> {
    let mut stmt = db.prepare(
        "SELECT f.key, f.value FROM operations o, json_each(o.plan,'$.files') f
         WHERE o.id=?1 AND o.status='complete' AND json_extract(o.plan,'$.id')=?1
           AND ((?2 IS NOT NULL AND json_extract(o.plan,'$.action') IN ('archive','review-confirm-archive','auto-archive','review-peach-handoff')
                 AND json_extract(f.value,'$.src')=?2)
             OR (?2 IS NULL AND json_extract(o.plan,'$.action')='companion-move'))
           AND json_extract(f.value,'$.dst')=?3
           AND (json_type(o.result,'$.companion_indexes') IS NULL OR
                f.key IN (SELECT value FROM json_each(o.result,'$.companion_indexes')))"
    ).ok()?;
    let mut rows = stmt.query(params![op, original, archived]).ok()?;
    let row = rows.next().ok()??;
    let index = usize::try_from(row.get::<_, i64>(0).ok()?).ok()?;
    let file: FileMove = serde_json::from_str(&row.get::<_, String>(1).ok()?).ok()?;
    if rows.next().ok()?.is_some() || !crate::store::read_committed_file(db, op, index).ok()? {
        return None;
    }
    let evidence = crate::store::read_file_evidence(db, op, index).ok()?;
    Some(CommittedMove {
        file,
        evidence,
        inherited: None,
    })
}

// The link belongs to a video, not permanently to its first archive operation.
// Keep this transition in the same transaction as the live video proofs.
fn update_video_owners(
    db: &Connection,
    p: &Plan,
    verified: &[(usize, Option<String>)],
) -> Result<()> {
    let undo = p.action == "archive-unarchive";
    let mut changes = BTreeMap::new();
    for (index, version) in verified {
        let file = &p.files[*index];
        let (source, destination) = if undo {
            let data = &p.execution.as_ref().unwrap().data;
            (
                data["original_path"].as_str().unwrap_or_default(),
                &file.src,
            )
        } else {
            (file.src.as_str(), &file.dst)
        };
        changes.insert((key(source), key(destination)), (file, version));
    }
    if changes.is_empty() {
        return Ok(());
    }
    // Only manifests with a recorded return can be rebound by a later archive.
    let mut stmt = db.prepare(
        r#"SELECT src,owners FROM companion_owned
           WHERE ?1 OR (instr(owners,'"returned"')>0
             AND json_extract(owners,'$.dedicated') IS NOT 1)"#,
    )?;
    let mut rows = stmt.query([undo])?;
    let mut updates = vec![];
    while let Some(row) = rows.next()? {
        let mut manifest: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let dedicated = manifest["dedicated"] == true;
        let mut changed = false;
        for owner in manifest["refs"].as_array_mut().into_iter().flatten() {
            let Some(src) = owner["src"].as_str() else {
                continue;
            };
            let Some(dst) = owner["dst"].as_str() else {
                continue;
            };
            let Some((file, version)) = changes.get(&(src.to_owned(), key(dst))) else {
                continue;
            };
            if undo {
                let data = &p.execution.as_ref().unwrap().data;
                if owner["op"] != data["history_op_id"] || dst != file.src {
                    continue;
                }
                // Only a dedicated sidecar can follow a verified keep-both rename.
                let version = version.as_ref().filter(|_| {
                    dedicated || (data["renamed_keep_both"] != true && key(&file.dst) == src)
                });
                owner["returned"] = json!({"path":file.dst,"version":version});
            } else {
                if version.is_none() || owner["returned"]["version"] != file.version {
                    continue;
                }
                owner["op"] = json!(p.id);
                owner["dst"] = json!(file.dst);
                owner["version"] = json!(version);
                owner.as_object_mut().unwrap().remove("returned");
            }
            changed = true;
        }
        if changed {
            updates.push((row.get::<_, String>(0)?, manifest.to_string()))
        }
    }
    for (src, manifest) in updates {
        db.execute(
            "UPDATE companion_owned SET owners=? WHERE src=?",
            params![manifest, src],
        )?;
    }
    Ok(())
}
fn video_version(path: &str) -> Option<String> {
    files::directory(parent(path)).ok()?;
    let stat = fs::symlink_metadata(path).ok()?;
    stat.is_file().then(|| files::fingerprint(path, &stat))
}
// Read the source directory once per undo, regardless of the number of images.
// The child move rechecks the same inventory under the writer gate.
fn returned_videos(c: &Config, dir: &Path) -> Option<BTreeMap<String, String>> {
    let inv = inventory(c, dir).ok()?;
    if !inv.leaf() {
        return None;
    }
    inv.videos
        .into_iter()
        .map(|path| {
            let path = path.to_str()?;
            Some((path.to_owned(), video_version(path)?))
        })
        .collect()
}

fn shared_return_safe(videos: &BTreeMap<String, String>, refs: &Value) -> bool {
    let Some(owners) = refs.as_array() else {
        return false;
    };
    !owners.is_empty()
        && videos.len() == owners.len()
        && owners.iter().all(|owner| {
            let returned = &owner["returned"];
            let Some(path) = returned["path"].as_str() else {
                return false;
            };
            videos.get(path).is_some_and(|v| returned["version"] == *v)
        })
}

fn tracked(db: &Connection, path: &str) -> Result<Option<(String, String, Option<String>)>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT op,src,version FROM companion_proofs WHERE dst=?",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

pub fn check_rename(c: &Config, p: &Plan) -> Result<()> {
    if p.action != "rename-file" {
        return Ok(());
    }
    let db = crate::db::open_readonly(&c.state_db())?;
    let file = p.file();
    if let Some((op, src, version)) = tracked(&db, &file.src)?
        && (version.as_ref().is_some_and(|v| *v != file.version)
            || archive_version(&db, &op, &src, &file.src).as_ref() != Some(&file.version))
    {
        return Err(Error::conflict("重命名来源与归档回执不匹配"));
    }
    if tracked(&db, &file.dst)?.is_some() {
        return Err(Error::conflict("重命名目标已有归档回执"));
    }
    Ok(())
}

// A completed same-directory rename preserves the original archive operation.
// Only a verified move can retarget proof and manifest rows.
fn record_rename(db: &Connection, p: &Plan) -> Result<()> {
    let f = p.file();
    let Some((op, original, prior)) = tracked(db, &f.src)? else {
        return Ok(());
    };
    if prior.is_some_and(|v| v != f.version) {
        return Ok(());
    }
    let Some(previous) = archive_move(db, &op, &original, &f.src) else {
        return Ok(());
    };
    let digest = previous.digest().map(str::to_owned);
    let evidence = crate::store::read_file_evidence(db, &p.id, 0)?;
    let Some(version) = files::verified_destination_version(f, &evidence, digest.as_deref()) else {
        return Ok(());
    };
    let digest = digest.or_else(|| evidence.copy.and_then(|proof| proof.digest));
    db.execute(
        "INSERT OR REPLACE INTO companion_renames VALUES(?,?,?,?,?)",
        params![op, original, f.dst, p.id, digest],
    )?;
    db.execute(
        "UPDATE companion_proofs SET dst=?,version=? WHERE dst=? AND op=?",
        params![f.dst, version, f.src, op],
    )?;
    db.execute(
        "UPDATE companion_videos SET dst=? WHERE src=? AND dst=?",
        params![f.dst, original, f.src],
    )?;
    db.execute(
        "UPDATE companion_owned SET owners=json_set(owners,
     '$.refs['||j.key||'].dst',?1,'$.refs['||j.key||'].version',?2)
     FROM (SELECT c.src AS owner_src,r.key FROM companion_owned c,json_each(c.owners,'$.refs') r
           WHERE json_extract(r.value,'$.op')=?3 AND json_extract(r.value,'$.dst')=?4) j
     WHERE companion_owned.src=j.owner_src",
        params![f.dst, version, op, f.src],
    )?;
    Ok(())
}

pub(crate) fn is_restore(p: &Plan) -> bool {
    p.action == "companion-move"
        && p.execution
            .as_ref()
            .is_some_and(|x| x.data["restore"] == true)
}
// A rewritten video must not be committed to Peach or moved back into the
// archive by compensation. Untracked legacy videos have no forward proof.
pub(crate) fn verify_video_return(db: &Connection, p: &Plan) -> Result<()> {
    if p.action == "archive-unarchive"
        && tracked(db, &p.file().src)?.is_some()
        && !restore_verified(db, p)
    {
        return Err(Error::conflict("撤回视频与归档移动证据不一致，请核对文件"));
    }
    Ok(())
}

pub(crate) fn restore_verified(db: &Connection, p: &Plan) -> bool {
    p.files
        .iter()
        .enumerate()
        .all(|(index, file)| verified_move_version(db, p, index, file).is_some())
}
pub fn record(db: &Connection, p: &Plan, result: &Value, ledger: &Path) -> Result<()> {
    if p.action == "rename-file" {
        return record_rename(db, p);
    }
    if !relevant(p) && p.action != "companion-move" {
        return Ok(());
    }

    if p.action == "companion-move" {
        let data = &p.execution.as_ref().unwrap().data;
        let mut count = 0;
        // Once the ledger refused this return, a later reappearance cannot authorize it.
        let withheld = is_restore(p) && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM steps WHERE operation_id=? AND phase='ledger_committed'
             AND json_extract(evidence,'$.withheld')=1)",
            [&p.id], |row| row.get::<_, bool>(0),
        )?;
        for (index, f) in p.files.iter().enumerate() {
            let version = if withheld {
                None
            } else {
                verified_move_version(db, p, index, f)
            };
            if let Some(version) = &version {
                if is_restore(p) {
                    if db.execute(
                        "DELETE FROM companion_owned WHERE dst=? AND version=?",
                        params![f.src, f.version],
                    )? != 1
                    {
                        return Err(Error::conflict("附件所有权已变化"));
                    }
                } else {
                    db.execute("INSERT INTO companion_owned VALUES(?,?,?,?)",params![f.src,f.dst,version,
                        json!({"refs":data["owners"][&f.src],"child":p.id,"dedicated":data["dedicated"][&f.src]}).to_string()])?;
                }
                count += 1;
            } else if is_restore(p) {
                crate::ledger::withhold_restore(ledger, p)?;
            }
            if let Some(parent) = data["parent"].as_str() {
                db.execute(
                    "INSERT INTO companion_children(parent,child,src,verified) VALUES(?,?,?,?)",
                    params![parent, p.id, f.src, version.is_some()],
                )?;
            }
        }
        db.execute(
            "UPDATE operations SET result=json_set(result,'$.changed',?,'$.held',?) WHERE id=?",
            params![count, p.files.len() as i64 - count, p.id],
        )?;
    } else {
        if p.action != "review-delete" {
            db.execute(
                "INSERT OR IGNORE INTO companion_pending(id) VALUES(?)",
                [&p.id],
            )?;
        }
        // Preserve unseen siblings even if another process removes one between batches.
        if let Some(before) = crate::store::read_latest_step(db, &p.id, "companion_inventory")? {
            for (dir, inv) in before
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, inv)| inv["leaf"] == true)
            {
                for path in inv["videos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    db.execute(
                        "INSERT OR IGNORE INTO companion_videos(src,dir,dst) VALUES(?,?,'')",
                        params![path, key(dir)],
                    )?;
                }
            }
        }
        let successful = result["companion_indexes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let verified: Vec<_> = successful
            .iter()
            .map(|idx| {
                let index = idx.as_u64().unwrap() as usize;
                (index, verified_move_version(db, p, index, &p.files[index]))
            })
            .collect();
        // Reject inside Store::complete's transaction, before removing ownership
        // or compacting the evidence needed for a guarded Peach compensation.
        if p.action == "archive-unarchive"
            && tracked(db, &p.file().src)?.is_some()
            && !matches!(verified.as_slice(), [(0, Some(_))])
        {
            return Err(Error::new(
                409, "video_return_changed", "撤回视频在回执提交前发生变化，请核对文件",
            ));
        }
        if p.action != "review-delete" {
            update_video_owners(db, p, &verified)?;
        }
        for (index, version) in verified {
            let f = &p.files[index];
            if p.action == "archive-unarchive" {
                let op = &p.execution.as_ref().unwrap().data["history_op_id"];
                if db.execute(
                    "DELETE FROM companion_proofs WHERE dst=? AND op=?",
                    params![f.src, op.as_str()],
                )? == 1
                {
                    db.execute("DELETE FROM companion_videos WHERE dst=?", [&f.src])?;
                }
            } else {
                let dir = dir_key(&f.src);
                let reused = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM companion_videos WHERE src=? AND dst!='' AND dst!=?)",
                    params![f.src, f.dst], |r|r.get::<_,bool>(0)
                )?;
                if reused {
                    db.execute("INSERT OR IGNORE INTO companion_legacy VALUES(?)", [&dir])?;
                }
                db.execute("INSERT INTO companion_videos VALUES(?,?,?) ON CONFLICT(src) DO UPDATE SET dst=excluded.dst,dir=excluded.dir",params![f.src,dir,f.dst])?;
                db.execute(
                    "INSERT OR REPLACE INTO companion_proofs(dst,src,op,version) VALUES(?,?,?,?)",
                    params![f.dst, f.src, p.id, version],
                )?;
            }
        }
    }
    Ok(())
}
type Entry = (PathBuf, PathBuf, String);
fn run(e: &mut Engine, scope: MoveScope, entries: Vec<Entry>, data: Value) -> Result<usize> {
    let r: Request = serde_json::from_value(
        json!({"id":uuid::Uuid::new_v4().to_string(),"action":"companion-move","person":""}),
    )?;
    let plan = make(&e.config, r, scope, entries, data)?;
    for f in &plan.files {
        if e.store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_owned WHERE src=?)",
            [&f.src],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::conflict("来源仍有历史附件，请核对"));
        }
    }
    e.store.save_preview(&plan, None, 600)?;
    e.apply(plan.request, plan.version)?;
    let count: i64 = e.store.db.query_row(
        "SELECT json_extract(result,'$.changed') FROM operations WHERE id=? AND status='complete'",
        [&plan.id],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}
fn restore(e: &mut Engine, p: &Plan, i: usize, done: &BTreeSet<String>) -> Result<(usize, usize)> {
    let f = &p.files[i];
    let sc = &p.execution.as_ref().unwrap().scopes[i];
    let data = &p.execution.as_ref().unwrap().data;
    let mut entries = vec![];
    let mut undo_links = json!({});
    let mut inventory = None;
    let mut check_returns = false;
    let mut returned_video = None;
    let mut held = 0;
    {
        let mut stmt=e.store.db.prepare("SELECT src,dst,version,owners FROM companion_owned
          WHERE EXISTS(SELECT 1 FROM json_each(owners,'$.refs') WHERE json_extract(value,'$.dst')=? AND json_extract(value,'$.op')=? AND json_extract(value,'$.src')=?)
          AND NOT EXISTS(SELECT 1 FROM json_each(owners,'$.refs') JOIN companion_proofs v ON v.dst=json_extract(value,'$.dst'))")?;
        let original = data["original_path"]
            .as_str()
            .ok_or_else(|| Error::conflict("缺少原路径"))?;
        let mut rows = stmt.query(params![
            f.src,
            data["history_op_id"].as_str(),
            key(original)
        ])?;
        while let Some(row) = rows.next()? {
            let mut dst = PathBuf::from(row.get::<_, String>(0)?);
            let src: String = row.get(1)?;
            if done.contains(&src) {
                continue;
            }
            let manifest: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
            if manifest["dedicated"] != true {
                let videos =
                    inventory.get_or_insert_with(|| returned_videos(&e.config, parent(&f.dst)));
                if !videos
                    .as_ref()
                    .is_some_and(|v| shared_return_safe(v, &manifest["refs"]))
                {
                    held += 1;
                    continue;
                }
                check_returns = true;
            } else {
                let returned = &manifest["refs"][0]["returned"];
                if returned["path"] != f.dst || !returned["version"].is_string() {
                    held += 1;
                    continue;
                }
                returned_video = Some(returned.clone());
                if data["renamed_keep_both"] == true {
                    dst = Path::new(&f.dst).with_extension(
                        dst.extension()
                            .ok_or_else(|| Error::conflict("附件缺少扩展名"))?,
                    );
                }
            }
            undo_links[&src] = manifest["child"].clone();
            entries.push((PathBuf::from(src), dst, row.get(2)?));
        }
    }
    if entries.is_empty() {
        return Ok((0, held));
    }
    let mut intent = json!({"restore":true,"parent":p.id});
    if let Some(video) = returned_video {
        intent["return_video"] = video;
    }
    if check_returns {
        intent["return_inventory"] = json!(inventory.flatten());
    }
    let mut moved = 0;
    // Scope Peach compensation to one restored asset; other files can succeed.
    for entry in entries {
        let src = entry.0.to_str().unwrap();
        intent["undo_links"] = json!({(src):undo_links[src]});
        match run(e, sc.clone(), vec![entry], intent.clone()) {
            Ok(1) => moved += 1,
            _ => held += 1,
        }
    }
    Ok((moved, held))
}
fn cleanup(c: &Config, dir: &Path) {
    if !isolated(c, dir) || files::directory(dir).is_err() {
        return;
    }
    if let (Ok(fd), Some(name)) = (files::directory(dir.parent().unwrap()), dir.file_name()) {
        let _ = rustix::fs::unlinkat(fd, name, rustix::fs::AtFlags::REMOVEDIR);
    }
}
fn follow(
    e: &mut Engine,
    p: &Plan,
    dir: &Path,
    before: &Value,
    ok: &[usize],
    done: &BTreeSet<String>,
) -> Result<(usize, usize)> {
    if before["files"].as_object().is_none_or(|o| o.is_empty()) {
        if before["leaf"] == true {
            cleanup(&e.config, dir)
        }
        return Ok((0, 0));
    }
    let inv = inventory(&e.config, dir)?;
    let previous: BTreeSet<PathBuf> = serde_json::from_value(before["videos"].clone())?;
    let folded_dir = key(&dir.to_string_lossy());
    let mut proofs = BTreeMap::new();
    let decisions = {
        let mut stmt = e
            .store
            .db
            .prepare("SELECT v.src,v.dst,p.op,p.version FROM companion_videos v LEFT JOIN companion_proofs p ON p.dst=v.dst AND p.src=v.src WHERE v.dir=?")?;
        stmt.query_map([&folded_dir], |r| {
            let src: String = r.get(0)?;
            let dst: String = r.get(1)?;
            if let (Some(op), Some(version)) = (
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ) && (op == p.id || (before["leaf"] == true && inv.leaf() && inv.videos.is_empty()))
                && archive_version(&e.store.db, &op, &src, &dst).as_ref() == Some(&version)
            {
                proofs.insert(
                    key(&dst),
                    json!({"src":key(&src),"dst":dst,"op":op,"version":version}),
                );
            }
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                PathBuf::from(r.get::<_, String>(1)?),
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    let mut groups = BTreeMap::<usize, Vec<Entry>>::new();
    let mut owners = json!({});
    let mut dedicated = json!({});
    let mut held = 0;
    let selected: Vec<_> = ok
        .iter()
        .copied()
        .filter(|&i| {
            parent(&p.files[i].src) == dir
                && !matches!(
                    p.execution.as_ref().unwrap().scopes[i].destination,
                    ScopeRoot::Staging
                )
        })
        .collect();
    let all = before["leaf"] == true
        && inv.leaf()
        && inv.videos.is_empty()
        && !selected.is_empty()
        && previous
            .iter()
            .all(|v| selected.iter().any(|&i| Path::new(&p.files[i].src) == v))
        && proofs.len() == decisions.len()
        && !e.store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_legacy WHERE dir=?)",
            [&folded_dir],
            |r| r.get::<_, bool>(0),
        )?
        && history_agrees(&e.config, dir, &proofs).unwrap_or(false)
        && decisions.values().all(|d| {
            d.parent().map(files::folded_path)
                == Some(files::folded_path(parent(&p.files[selected[0]].dst)))
        });
    let possible: BTreeSet<_> = previous
        .iter()
        .chain(decisions.keys())
        .chain(inv.videos.iter())
        .collect();
    for (s, v) in &inv.files {
        if done.contains(s.to_str().unwrap()) {
            continue;
        }
        if before["files"][s.to_str().unwrap()] != *v {
            if before["files"].get(s.to_str().unwrap()).is_some() {
                held += 1;
            }
            continue;
        }
        let matches: Vec<_> = possible.iter().filter(|x| stem(x) == stem(s)).collect();
        let idx = selected
            .iter()
            .copied()
            .find(|&i| stem(Path::new(&p.files[i].src)) == stem(s));
        let (i, dst, refs) = if let Some(i) = idx.filter(|_| matches.len() == 1) {
            let f = &p.files[i];
            let Some(proof) = proofs
                .get(&key(&f.dst))
                .filter(|proof| proof["op"] == p.id && proof["src"] == key(&f.src))
            else {
                held += 1;
                continue;
            };
            dedicated[s.to_str().unwrap()] = json!(true);
            (
                if all { selected[0] } else { i },
                Path::new(&f.dst).with_extension(s.extension().unwrap()),
                json!([proof]),
            )
        } else if matches.is_empty() && all {
            let i = selected[0];
            (
                i,
                parent(&p.files[i].dst).join(s.file_name().unwrap()),
                json!(proofs.values().collect::<Vec<_>>()),
            )
        } else {
            if before["leaf"] == true || idx.is_some() {
                held += 1
            }
            continue;
        };
        owners[s.to_str().unwrap()] = refs;
        groups
            .entry(i)
            .or_default()
            .push((s.clone(), dst, v.clone()));
    }
    let mut moved = 0;
    for (i, entries) in groups {
        let count = entries.len();
        match run(
            e,
            p.execution.as_ref().unwrap().scopes[i].clone(),
            entries,
            json!({"owners":owners,"dedicated":dedicated,"parent":p.id,"inventory":hash(&inv.files),"shared":all}),
        ) {
            Ok(n) => {
                moved += n;
                held += count - n;
            }
            Err(_) => held += count,
        }
    }
    cleanup(&e.config, dir);
    Ok((moved, held))
}
pub fn finish(e: &mut Engine, p: &Plan, mut result: Value) -> Result<Value> {
    if p.action == "image-pack" {
        let dir = parent(&p.file().src);
        cleanup(&e.config, dir);
        if let Some(cache) = CACHE.get()
            && let Ok(mut cache) = cache.try_lock()
            && let Some((root, _, rows)) = cache.as_mut()
            && let Ok(rel) = dir.strip_prefix(root)
        {
            rows.retain(|row| row["dir"] != rel.to_string_lossy().as_ref());
        }
        return Ok(result);
    }
    if !relevant(p) || p.action == "review-delete" {
        return Ok(result);
    }
    let ok: Vec<usize> = serde_json::from_value(result["companion_indexes"].clone())?;
    let before = e
        .store
        .latest_step(&p.id, "companion_inventory")?
        .unwrap_or_default();
    let (mut moved, mut held) = (0, 0);
    let mut done = BTreeSet::new();
    {
        let mut stmt = e
            .store
            .db
            .prepare("SELECT src,verified FROM companion_children WHERE parent=?")?;
        let mut rows = stmt.query([&p.id])?;
        while let Some(row) = rows.next()? {
            done.insert(row.get::<_, String>(0)?);
            if row.get::<_, bool>(1)? {
                moved += 1
            } else {
                held += 1
            }
        }
    }
    if p.action == "archive-unarchive" {
        for i in ok {
            match restore(e, p, i, &done) {
                Ok((m, h)) => {
                    moved += m;
                    held += h
                }
                Err(_) => held += 1,
            }
        }
    } else {
        for (dir, inv) in before.as_object().into_iter().flatten() {
            if inv["files"].as_object().is_some_and(|files| {
                !files.is_empty() && files.keys().all(|src| done.contains(src))
            }) {
                if inv["leaf"] == true {
                    cleanup(&e.config, Path::new(dir));
                }
                continue;
            }
            match follow(e, p, Path::new(dir), inv, &ok, &done) {
                Ok((m, h)) => {
                    moved += m;
                    held += h
                }
                Err(_) => held += 1,
            }
        }
    }
    if moved + held > 0 {
        result["companions"] = json!({"moved":moved,"held":held,"reason":if held>0{"归属未统一、文件发生变化或账本冲突，请核对源目录和目标目录"}else{""}});
    }
    let tx = e.store.db.transaction()?;
    tx.execute("DELETE FROM companion_pending WHERE id=?", [&p.id])?;
    if moved + held > 0 {
        tx.execute(
            "UPDATE operations SET result=? WHERE id=?",
            params![result.to_string(), p.id],
        )?;
        tx.execute(
            "UPDATE archive_outbox SET result=? WHERE op_id=?",
            params![result.to_string(), p.id],
        )?;
    }
    tx.commit()?;
    Ok(result)
}
pub fn revalidate(c: &Config, p: &Plan) -> Result<()> {
    if is_restore(p) {
        let ops = crate::db::open_readonly(&c.state_db())?;
        for file in &p.files {
            let child = p.execution.as_ref().unwrap().data["undo_links"][&file.src]
                .as_str()
                .ok_or_else(|| Error::conflict("缺少附件回执"))?;
            if committed_move(&ops, child, None, &file.src)
                .and_then(|m| m.version())
                .as_ref()
                != Some(&file.version)
            {
                return Err(Error::conflict("归档附件内容或目录已变化"));
            }
        }
    }
    // Check the exact owners of this child again under the writer gate.
    if p.action == "companion-move"
        && let Some(data) = p.execution.as_ref().map(|x| &x.data)
        && data["restore"] != true
    {
        let ops = crate::db::open_readonly(&c.state_db())?;
        let mut checked = BTreeSet::new();
        for file in &p.files {
            let refs = data["owners"][&file.src]
                .as_array()
                .filter(|refs| !refs.is_empty())
                .ok_or_else(|| Error::conflict("缺少归档视频证据"))?;
            for owner in refs {
                let dst = owner["dst"]
                    .as_str()
                    .ok_or_else(|| Error::conflict("缺少归档视频路径"))?;
                if !checked.insert(dst) {
                    continue;
                }
                let op = owner["op"]
                    .as_str()
                    .ok_or_else(|| Error::conflict("缺少归档操作编号"))?;
                let original: String = ops.query_row(
                    "SELECT src FROM companion_proofs WHERE dst=? AND op=?",
                    params![dst, op],
                    |r| r.get(0),
                )?;
                if !archive_version(&ops, op, &original, dst).is_some_and(|v| owner["version"] == v)
                {
                    return Err(Error::conflict("已归档视频发生变化，保留原附件"));
                }
            }
        }
    }

    if let Some(video) = p
        .execution
        .as_ref()
        .and_then(|x| x.data.get("return_video"))
        && !video["path"]
            .as_str()
            .and_then(video_version)
            .is_some_and(|v| video["version"] == v)
    {
        return Err(Error::conflict("撤回的视频已变化，保留原附件"));
    }
    if p.action == "image-pack" {
        if pack(c, p.request.clone())?.files != p.files {
            return Err(Error::conflict("图集已变化，请重新预览"));
        }
    } else if let Some(expected) = p.execution.as_ref().unwrap().data.get("return_inventory") {
        if expected.is_null() || json!(returned_videos(c, parent(&p.file().dst))) != *expected {
            return Err(Error::conflict("撤回目录中的视频已变化"));
        }
    } else if p.execution.as_ref().unwrap().data["shared"] == true {
        let inv = inventory(c, parent(&p.file().src))?;
        if !inv.leaf()
            || !inv.videos.is_empty()
            || p.execution.as_ref().unwrap().data["inventory"] != hash(&inv.files)
        {
            return Err(Error::conflict("目录已变化"));
        }
    }
    Ok(())
}
pub fn can_recreate(c: &Config, src: &str) -> bool {
    isolated(c, parent(src))
        && crate::db::open_readonly(&c.state_db())
            .ok()
            .and_then(|db| {
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM companion_videos WHERE src=?)",
                    [src],
                    |r| r.get::<_, bool>(0),
                )
                .ok()
            })
            .unwrap_or(false)
}

pub fn resume(e: &mut Engine) -> Result<()> {
    index_legacy(&mut e.store.db)?;
    let pending = {
        let mut stmt=e.store.db.prepare("SELECT plan,result FROM companion_pending JOIN operations USING(id) WHERE status='complete'")?;
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (plan, result) in pending {
        finish(
            e,
            &serde_json::from_str(&plan)?,
            serde_json::from_str(&result)?,
        )?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn companion_scope_and_ownership() {
        assert!(owned(1000, 1000));
        assert!(!owned(0, 1000));
        assert!(!owned(1000, 0));
        let root = fs::canonicalize("/tmp").unwrap().join(format!(
            "face-admin-person-fileops-inventory-{}",
            uuid::Uuid::new_v4()
        ));
        let c = Config {
            media: root.join("media"),
            base: root.join("base"),
            ledger: root.join("ledger.db"),
            fixture: Some(root.clone()),
            parity_root: None,
            token: None,
            bind: String::new(),
        };
        let base = c.media.join("pikpak");
        for dir in [&base, &base.join("inbox"), &base.join("My Telegram")] {
            assert!(!isolated(&c, dir));
        }
        let dir = base.join("inbox/set");
        fs::create_dir_all(&dir).unwrap();
        fs::write(root.join(".fileops-fixture"), "person file operations").unwrap();
        fs::write(dir.join("a.PNG"), b"image").unwrap();
        assert!(inventory(&c, &dir).unwrap().pack());
        fs::create_dir(dir.join("nested")).unwrap();
        assert!(!inventory(&c, &dir).unwrap().leaf());
        std::os::unix::fs::symlink(&dir, base.join("inbox/link")).unwrap();
        assert!(inventory(&c, &base.join("inbox/link")).is_err());
        assert!(inventory(&c, &base.join("CREATORS/foo")).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
