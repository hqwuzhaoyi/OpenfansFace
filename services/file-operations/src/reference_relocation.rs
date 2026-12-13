//! Read-only evidence bridge for immutable feature caches after committed native moves.
//! Cache/model interpretation stays in the worker; journal interpretation stays here.
use crate::{
    config::Config,
    db,
    engine::Engine,
    files,
    model::{self, Error, FileMove, Result},
    processing_result, review, store,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

pub(crate) const PROC_RESULTS_BY_VID_SQL: &str =
    "SELECT result FROM _face_admin_processing_results WHERE json_extract(result,'$.vid')=?";
pub(crate) const VERIFY_ORIGIN_SQL: &str = "SELECT o.id,json_extract(o.plan,'$.version'),m.file_index,json_extract(o.plan,'$.files[' || m.file_index || ']'),CASE WHEN json_type(o.evidence,'$.files')='array' THEN json_extract(o.evidence,'$.files[' || m.file_index || '].source_identity') ELSE json_extract(o.evidence,'$.source_identity') END FROM operation_file_moves m JOIN operations o ON o.id=m.operation_id WHERE m.vid=?1 AND o.status='complete' ORDER BY m.op_rowid DESC,m.file_index LIMIT 1025";

fn rejected() -> Error {
    Error::conflict("特征来源没有完整且仍有效的原生移动回执")
}
fn text<'a>(body: &'a Value, key: &str) -> Result<&'a str> {
    body[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(rejected)
}
fn identity_matches(a: &Value, b: &Value) -> bool {
    ["dev", "ino", "size", "mtime_ns"]
        .iter()
        .all(|k| a[*k].is_string() && a[*k] == b[*k])
}
/// Tolerates Linux NFSv4 kernel `st_dev` reassignment across host reboots while
/// still requiring matching inode, byte size, and mtime_ns.
fn identity_matches_cross_boot(a: &Value, b: &Value) -> bool {
    a["dev"].is_string()
        && b["dev"].is_string()
        && ["ino", "size", "mtime_ns"]
            .iter()
            .all(|k| a[*k].is_string() && a[*k] == b[*k])
}
fn origin_matches(origin: &Value, path: &str, identity: &Value) -> bool {
    origin["path"] == path
        && ["size", "mtime_ns"]
            .iter()
            .all(|k| origin[*k].is_string() && origin[*k] == identity[*k])
        && origin
            .get("ino")
            .is_none_or(|v| v.is_string() && *v == identity["ino"])
        && identity["dev"].is_string()
        && origin.get("dev").is_none_or(Value::is_string)
}
pub fn verify(engine: &Engine, body: &Value) -> Result<Value> {
    let config = &engine.config;
    let vid = text(body, "vid")?;
    let source = text(body, "source")?;
    let cache = Path::new(text(body, "cache")?);
    let digest = text(body, "cache_sha256")?;
    let origin = &body["origin"];
    let sources = review::indexed_sources(config)?;
    if review::source(config, vid, &sources).as_deref() != Some(source)
        || !Path::new(source).starts_with(config.media.join("pikpak"))
        || Path::new(source).starts_with(config.channels())
        || fs::canonicalize(source)? != Path::new(source)
        || fs::canonicalize(cache)? != cache
        || processing_result::artifact_hash(cache)? != digest
    {
        return Err(rejected());
    }
    let current = files::identity(&fs::metadata(source)?);
    if !identity_matches(&current, &body["current_identity"]) {
        return Err(rejected());
    }
    let legacy = config
        .base
        .join("processing/faces")
        .join(format!("{:x}.npz", Sha256::digest(vid.as_bytes())));
    if cache != legacy {
        if !cache.starts_with(config.base.join("processing/attempts"))
            || cache.file_name().and_then(|s| s.to_str()) != Some("features.npz")
        {
            return Err(rejected());
        }
        let conn = db::open(&config.base.join("processing/processing.db"))?;
        let mut found = false;
        for row in db::rows(&conn, PROC_RESULTS_BY_VID_SQL, [vid])? {
            let result: Value = serde_json::from_str(row["result"].as_str().ok_or_else(rejected)?)?;
            let face = &result["data"]["face"];
            let identity = face
                .get("source_identity")
                .unwrap_or(&result["source_identity"]);
            if result["ok"] == true
                && result["accepted"] == true
                && face["feature_cache"] == cache.to_str().unwrap()
                && face["feature_cache_sha256"] == digest
                && origin_matches(
                    origin,
                    result["task"]["path"].as_str().unwrap_or(""),
                    identity,
                )
                && ["dev", "ino"].iter().all(|k| origin[*k] == identity[*k])
            {
                found = true;
                break;
            }
        }
        if !found {
            return Err(rejected());
        }
    }
    let result = verify_origin(config, &engine.store.db, body)?;
    if processing_result::artifact_hash(cache)? != digest {
        return Err(rejected());
    }
    Ok(
        json!({"verified":true,"version":model::hash(&json!([result["version"],cache,digest])),"current_identity":current,"cache_sha256":digest}),
    )
}

/// Scalar-only release diagnostic. This does not authorize or adopt a feature
/// cache: it reads no NPZ member/media content and is not used by model loading.
pub fn diagnostic(config: &Config, body: &Value) -> Result<Value> {
    let db = rusqlite::Connection::open_with_flags(
        config.state_db(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(15))?;
    let schema: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if schema != crate::store::SCHEMA_VERSION {
        return Err(rejected());
    }
    let check = || -> Result<()> {
        if crate::control::read(&config.base.join(".review-write.lock"), crate::control::MARKER_LIMIT)?.is_some()
            || db.query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE status IN ('accepted','running','recovery_needed'))", [], |r| r.get::<_,bool>(0))? { return Err(rejected()); }
        Ok(())
    };
    check()?;
    let result = verify_origin(config, &db, body)?;
    check()?;
    Ok(result)
}

pub(crate) fn verify_origin(config: &Config, db: &rusqlite::Connection, body: &Value) -> Result<Value> {
    let vid = text(body, "vid")?;
    let source = text(body, "source")?;
    let origin = &body["origin"];
    if !Path::new(source).starts_with(config.media.join("pikpak"))
        || Path::new(source).starts_with(config.channels())
        || fs::canonicalize(source)? != Path::new(source)
    {
        return Err(rejected());
    }
    let current = files::identity(&fs::metadata(source)?);
    if !identity_matches(&current, &body["current_identity"]) {
        return Err(rejected());
    }
    // Only this stable video's history is streamed, with the same fixed bounds
    // for strict cache verification and the scalar-only release diagnostic.
    // Scalar projections deliberately avoid fetching complete Plan/DomainSnapshot
    // JSON, which can contain historical embedding BLOB snapshots.
    let mut query = db.prepare(VERIFY_ORIGIN_SQL)?;
    let mut operations = query.query([vid])?;
    let mut endpoint = source.to_owned();
    let mut identity = current.clone();
    let mut chain = vec![];
    let mut visited = 0;
    let mut used_operation = String::new();
    while let Some(row) = operations.next()? {
        visited += 1;
        if visited > 1024 || chain.len() >= 128 {
            return Err(rejected());
        }
        let id: String = row.get(0)?;
        if id == used_operation {
            continue;
        }
        let version: String = row.get(1)?;
        let index = usize::try_from(row.get::<_, i64>(2)?).map_err(|_| rejected())?;
        let file: FileMove = serde_json::from_str(&row.get::<_, String>(3)?)?;
        if file.dst != endpoint || !file.vids.iter().any(|v| v == vid) {
            continue;
        }
        if !store::read_committed_file(db, &id, index)? {
            continue;
        }
        let from: Value = serde_json::from_str(&row.get::<_, String>(4)?)?;
        if file.version
            != model::hash(&json!([
                file.src,
                from["dev"],
                from["ino"],
                from["size"],
                from["mtime_ns"]
            ]))
        {
            return Err(rejected());
        }
        let evidence = store::read_file_evidence(db, &id, index)?;
        let to = evidence.copy.as_ref().map(|p| &p.identity).unwrap_or(&from);
        if !identity_matches_cross_boot(to, &identity) {
            continue;
        }
        if evidence.copy.as_ref().is_some_and(|p| p.digest.is_none()) {
            return Err(rejected());
        }
        if chain.is_empty() {
            files::inspect_reference_destination(&file, &evidence, &from)?;
        }
        chain.push(json!({"id":id,"file_index":index,"version":version,"move_evidence":evidence}));
        used_operation = id;
        endpoint = file.src.clone();
        identity = from;
        if origin_matches(origin, &endpoint, &identity) {
            if files::identity(&fs::metadata(source)?) != current {
                return Err(rejected());
            }
            let proof = json!({"vid":vid,"origin":origin,"source":source,"current_identity":current,"chain":chain});
            return Ok(
                json!({"verified":true,"metadata_only":true,"version":model::hash(&proof),"current_identity":current}),
            );
        }
    }
    Err(rejected())
}

#[cfg(test)]
mod perf_and_relocation_tests {
    use super::*;
    use crate::{
        files::{CopyProof, MoveEvidence},
        locks::ActiveLockRegistry,
        model::{AffectedStores, ExecutionIntent, FailurePolicy, Plan, Request},
        person_batch, processing_scheduler,
        store::Store,
    };
    use rusqlite::{Connection, params};
    use std::{path::PathBuf, time::Instant};

    struct PerfFixture {
        root: PathBuf,
        config: Config,
        store: Store,
        proc_db: Connection,
        move_0_body: Value,
        move_9_body: Value,
    }

    impl Drop for PerfFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn make_move_plan(op_id: &str, vid: &str, src: &str, dst: &str, from_id: &Value) -> Plan {
        let size = from_id["size"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(16);
        let file_version = model::hash(&json!([
            src,
            from_id["dev"],
            from_id["ino"],
            from_id["size"],
            from_id["mtime_ns"]
        ]));
        Plan {
            id: op_id.to_owned(),
            request: Request {
                id: op_id.to_owned(),
                action: "archive".into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: None,
            },
            version: format!("ver-{op_id}"),
            action: "archive".into(),
            person: "Alice".into(),
            target_person: String::new(),
            files: vec![FileMove {
                vids: vec![vid.to_owned()],
                src: src.to_owned(),
                dst: dst.to_owned(),
                size,
                version: file_version,
            }],
            total_bytes: size,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        }
    }

    fn make_batch_plan(op_id: &str, child_id: &str) -> Plan {
        let child = Plan {
            id: child_id.to_owned(),
            request: Request {
                id: child_id.to_owned(),
                action: "delete-person".into(),
                person: "Bob".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: None,
            },
            version: format!("ver-{child_id}"),
            action: "delete-person".into(),
            person: "Bob".into(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        Plan {
            id: op_id.to_owned(),
            request: Request {
                id: op_id.to_owned(),
                action: "person-batch".into(),
                person: String::new(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: Some(json!({"action": "delete", "people": ["Bob"]})),
            },
            version: format!("ver-{op_id}"),
            action: "person-batch".into(),
            person: String::new(),
            target_person: String::new(),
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
                    jobs: false,
                    ledger: false,
                },
                data: json!({"plans": [child]}),
                result: json!({}),
            }),
        }
    }

    fn setup_perf_fixture(padding_bytes: usize) -> PerfFixture {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-reloc-perf-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        let alice_dir = media.join("pikpak/creators/Alice");
        let unsorted_dir = media.join("pikpak/unsorted");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&alice_dir).unwrap();
        fs::create_dir_all(&unsorted_dir).unwrap();
        fs::create_dir_all(media.join("pikpak/channels")).unwrap();

        let move_0_dst = alice_dir.join("move-0.mp4");
        fs::write(&move_0_dst, b"fixture-video-move-0").unwrap();
        let move_0_src = unsorted_dir.join("move-0-orig.mp4");
        let move_0_id = files::identity(&fs::metadata(&move_0_dst).unwrap());
        let parent_id = files::identity(&fs::metadata(&alice_dir).unwrap());

        let move_9_dst = alice_dir.join("move-9.mp4");
        fs::write(&move_9_dst, b"fixture-video-move-9").unwrap();
        let move_9_src = unsorted_dir.join("move-9-orig.mp4");
        let move_9_id = files::identity(&fs::metadata(&move_9_dst).unwrap());

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };

        let mut store = Store::start(&config).unwrap();
        let pad = "x".repeat(padding_bytes);
        let pr_plan = json!({"action": "processing-result", "files": [], "pad": pad}).to_string();
        {
            let tx = store.db.transaction().unwrap();
            let mut stmt = tx
                .prepare("INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,'h',?2,'complete','complete')")
                .unwrap();
            for i in 0..5000 {
                stmt.execute(params![format!("op-pr-{i}"), &pr_plan]).unwrap();
            }
            drop(stmt);

            // Seed 5 pre-migration completed move ops (for 9->10 backfill testing).
            for i in 0..5 {
                let (src, dst, from_id) = if i == 0 {
                    (
                        move_0_src.to_string_lossy().into_owned(),
                        move_0_dst.to_string_lossy().into_owned(),
                        move_0_id.clone(),
                    )
                } else {
                    (
                        unsorted_dir.join(format!("move-{i}-orig.mp4")).to_string_lossy().into_owned(),
                        alice_dir.join(format!("move-{i}.mp4")).to_string_lossy().into_owned(),
                        json!({"dev": "51", "ino": format!("{}", 1000 + i), "size": "16", "mtime_ns": "1"}),
                    )
                };
                let plan = make_move_plan(
                    &format!("op-move-{i}"),
                    &format!("vid-move-{i}"),
                    &src,
                    &dst,
                    &from_id,
                );
                let ev = json!({
                    "files": [{
                        "source_identity": from_id,
                        "move_evidence": MoveEvidence {
                            source_parent: parent_id.clone(),
                            destination_parent: parent_id.clone(),
                            copy: None,
                            restored: None,
                        }
                    }]
                });
                tx.execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,evidence,result) VALUES(?1,?2,?3,'complete','complete',?4,'{\"ok\":true}')",
                    params![
                        plan.id,
                        model::hash(&plan.request),
                        serde_json::to_string(&plan).unwrap(),
                        serde_json::to_string(&ev).unwrap(),
                    ],
                )
                .unwrap();
            }

            // Seed 5 person-batch ops, including one active batch_running row.
            for i in 0..5 {
                let plan = make_batch_plan(&format!("batch-{i}"), &format!("child-{i}"));
                let (status, result) = if i == 4 {
                    ("batch_running", json!({"ok": false, "recovery_needed": true}))
                } else {
                    ("complete", json!({"ok": true}))
                };
                tx.execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES(?1,?2,?3,?4,?4,?5)",
                    params![
                        plan.id,
                        model::hash(&plan.request),
                        serde_json::to_string(&plan).unwrap(),
                        status,
                        serde_json::to_string(&result).unwrap(),
                    ],
                )
                .unwrap();
            }
            tx.execute_batch("PRAGMA user_version = 9;").unwrap();
            tx.commit().unwrap();
        }
        drop(store);

        // Reopen via Store::start so migration/backfill runs when supported.
        store = Store::start(&config).unwrap();

        // Seed 5 live-completed move ops via Store::preview -> admit -> complete.
        for i in 5..10 {
            let (src, dst, from_id) = if i == 9 {
                (
                    move_9_src.to_string_lossy().into_owned(),
                    move_9_dst.to_string_lossy().into_owned(),
                    move_9_id.clone(),
                )
            } else {
                (
                    unsorted_dir.join(format!("move-{i}-orig.mp4")).to_string_lossy().into_owned(),
                    alice_dir.join(format!("move-{i}.mp4")).to_string_lossy().into_owned(),
                    json!({"dev": "51", "ino": format!("{}", 1000 + i), "size": "16", "mtime_ns": "1"}),
                )
            };
            let plan = make_move_plan(
                &format!("op-move-{i}"),
                &format!("vid-move-{i}"),
                &src,
                &dst,
                &from_id,
            );
            let ev = json!({
                "files": [{
                    "source_identity": from_id,
                    "move_evidence": MoveEvidence {
                        source_parent: parent_id.clone(),
                        destination_parent: parent_id.clone(),
                        copy: None,
                        restored: None,
                    }
                }]
            });
            store.save_preview(&plan, None, crate::store::DEFAULT_PREVIEW_TTL_SECS).unwrap();
            store.admit(&plan, ev).unwrap();
            store.complete(&plan, &json!({"ok": true})).unwrap();
        }

        // Seed processing.db with _face_admin_processing_results before a second open_or_init.
        let pconn = processing_scheduler::open_or_init(&config).unwrap();
        pconn
            .execute_batch("CREATE TABLE IF NOT EXISTS _face_admin_processing_results(id TEXT PRIMARY KEY, signature TEXT NOT NULL, result TEXT NOT NULL)")
            .unwrap();
        {
            let tx = pconn.unchecked_transaction().unwrap();
            let mut stmt = tx
                .prepare("INSERT INTO _face_admin_processing_results VALUES(?1,'sig',?2)")
                .unwrap();
            for i in 0..500 {
                let vid = if i == 499 {
                    "vid-move-9".to_owned()
                } else {
                    format!("vid-pr-{i}")
                };
                let body = json!({"ok": true, "accepted": true, "vid": vid}).to_string();
                stmt.execute(params![format!("res-{i}"), body]).unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }
        drop(pconn);
        let proc_db = processing_scheduler::open_or_init(&config).unwrap();

        let make_body = |vid: &str, src: &Path, dst: &Path, id: &Value| {
            json!({
                "vid": vid,
                "source": dst.to_string_lossy(),
                "origin": {
                    "path": src.to_string_lossy(),
                    "dev": id["dev"],
                    "ino": id["ino"],
                    "size": id["size"],
                    "mtime_ns": id["mtime_ns"],
                },
                "current_identity": id,
            })
        };

        PerfFixture {
            root,
            config,
            store,
            proc_db,
            move_0_body: make_body("vid-move-0", &move_0_src, &move_0_dst, &move_0_id),
            move_9_body: make_body("vid-move-9", &move_9_src, &move_9_dst, &move_9_id),
        }
    }

    fn explain_plan(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params, |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn explain_query_plans_use_indexed_search_and_wal_limit() {
        let f = setup_perf_fixture(512);
        f.store.db.execute_batch("ANALYZE;").unwrap();
        f.proc_db.execute_batch("ANALYZE;").unwrap();

        let mut failures = Vec::new();
        let wal_limit: i64 = f
            .store
            .db
            .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
            .unwrap();
        if wal_limit != 33_554_432 {
            failures.push(format!(
                "expected PRAGMA journal_size_limit=33554432 (32 MiB), got {wal_limit}"
            ));
        }

        let verify_eqp = explain_plan(&f.store.db, VERIFY_ORIGIN_SQL, &[&"vid-move-9"]);
        if !verify_eqp.iter().any(|l| l.contains("SEARCH"))
            || verify_eqp
                .iter()
                .any(|l| l.contains("SCAN o") || l.contains("SCAN operations") || l.contains("TEMP B-TREE"))
        {
            failures.push(format!(
                "verify_origin EXPLAIN QUERY PLAN must use SEARCH without SCAN/TEMP B-TREE: {verify_eqp:?}"
            ));
        }

        let reject_eqp = explain_plan(&f.store.db, person_batch::REJECT_CHILD_SQL, &[&"child-4"]);
        if !reject_eqp.iter().any(|l| l.contains("SEARCH"))
            || reject_eqp
                .iter()
                .any(|l| l.contains("SCAN o") || l.contains("SCAN operations"))
        {
            failures.push(format!(
                "reject_child EXPLAIN QUERY PLAN must use SEARCH without SCAN: {reject_eqp:?}"
            ));
        }

        let recover_eqp = explain_plan(&f.store.db, person_batch::RECOVER_SQL, &[]);
        if !recover_eqp.iter().any(|l| l.contains("SEARCH"))
            || recover_eqp.iter().any(|l| l.contains("SCAN operations"))
        {
            failures.push(format!(
                "person_batch::recover EXPLAIN QUERY PLAN must use SEARCH without SCAN: {recover_eqp:?}"
            ));
        }

        let seed_eqp = explain_plan(&f.store.db, crate::locks::SEED_PERSON_BATCH_SQL, &[]);
        if !seed_eqp.iter().any(|l| l.contains("SEARCH"))
            || seed_eqp
                .iter()
                .any(|l| l.contains("SCAN operations") || l.contains("TEMP B-TREE"))
        {
            failures.push(format!(
                "locks::seed_from_store EXPLAIN QUERY PLAN must use SEARCH without SCAN/TEMP B-TREE: {seed_eqp:?}"
            ));
        }

        let proc_eqp = explain_plan(&f.proc_db, PROC_RESULTS_BY_VID_SQL, &[&"vid-move-9"]);
        if !proc_eqp.iter().any(|l| l.contains("SEARCH"))
            || proc_eqp
                .iter()
                .any(|l| l.contains("SCAN _face_admin_processing_results"))
        {
            failures.push(format!(
                "_face_admin_processing_results lookup EXPLAIN QUERY PLAN must use SEARCH: {proc_eqp:?}"
            ));
        }

        assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));

        // Runtime execution checks against all modified queries.
        assert!(person_batch::reject_child(&f.store, "child-4").is_err());
        assert!(person_batch::reject_child(&f.store, "child-missing").is_ok());
        let registry = ActiveLockRegistry::new();
        assert_eq!(registry.seed_from_store(&f.store).unwrap(), 1);
        assert_eq!(
            verify_origin(&f.config, &f.store.db, &f.move_0_body).unwrap()["verified"],
            true
        );
        assert_eq!(
            verify_origin(&f.config, &f.store.db, &f.move_9_body).unwrap()["verified"],
            true
        );
    }

    #[test]
    fn verify_origin_tolerates_nfsv4_st_dev_shift_while_rejecting_tampering() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-reloc-nfs-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        let alice_dir = media.join("pikpak/creators/Alice");
        let unsorted_dir = media.join("pikpak/unsorted");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&alice_dir).unwrap();
        fs::create_dir_all(&unsorted_dir).unwrap();
        fs::create_dir_all(media.join("pikpak/channels")).unwrap();

        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };

        let dst = alice_dir.join("nfs-moved.mp4");
        fs::write(&dst, b"nfs-relocated-video-bytes").unwrap();
        let actual = files::identity(&fs::metadata(&dst).unwrap());
        let parent_actual = files::identity(&fs::metadata(&alice_dir).unwrap());
        let actual_dev = actual["dev"].as_str().unwrap();
        let shifted_dev = if actual_dev == "52" { "51" } else { "52" };
        let older_dev = if actual_dev == "49" || shifted_dev == "49" {
            "50"
        } else {
            "49"
        };

        let mut moved_identity = actual.clone();
        moved_identity["dev"] = json!(shifted_dev);
        let mut parent_moved = parent_actual.clone();
        parent_moved["dev"] = json!(shifted_dev);

        let orig_src = unsorted_dir.join("nfs-orig.mp4");
        let vid = "vid-nfs-shift";
        let mut store = Store::start(&config).unwrap();

        let plan = make_move_plan(
            "op-nfs-rename",
            vid,
            &orig_src.to_string_lossy(),
            &dst.to_string_lossy(),
            &moved_identity,
        );
        let ev = json!({
            "files": [{
                "source_identity": moved_identity,
                "move_evidence": MoveEvidence {
                    source_parent: parent_moved.clone(),
                    destination_parent: parent_moved.clone(),
                    copy: None,
                    restored: None,
                }
            }]
        });
        store.save_preview(&plan, None, crate::store::DEFAULT_PREVIEW_TTL_SECS).unwrap();
        store.admit(&plan, ev).unwrap();
        store.complete(&plan, &json!({"ok": true})).unwrap();

        // 1. Single reboot after move (origin.dev == shifted_dev, current disk == actual_dev).
        let single_reboot_body = json!({
            "vid": vid,
            "source": dst.to_string_lossy(),
            "origin": {
                "path": orig_src.to_string_lossy(),
                "dev": shifted_dev,
                "ino": actual["ino"],
                "size": actual["size"],
                "mtime_ns": actual["mtime_ns"],
            },
            "current_identity": actual,
        });
        assert_eq!(
            verify_origin(&config, &store.db, &single_reboot_body).unwrap()["verified"],
            true
        );

        // 2. Double reboot (origin.dev == older_dev, move from.dev == shifted_dev, current disk == actual_dev).
        let double_reboot_body = json!({
            "vid": vid,
            "source": dst.to_string_lossy(),
            "origin": {
                "path": orig_src.to_string_lossy(),
                "dev": older_dev,
                "ino": actual["ino"],
                "size": actual["size"],
                "mtime_ns": actual["mtime_ns"],
            },
            "current_identity": actual,
        });
        assert_eq!(
            verify_origin(&config, &store.db, &double_reboot_body).unwrap()["verified"],
            true
        );

        // 3. Copy-proof move across NFSv4 reboot must also verify when (ino, size, mtime_ns) and digest match.
        let dst_copy = alice_dir.join("nfs-copied.mp4");
        fs::write(&dst_copy, b"nfs-copied-video-bytes").unwrap();
        let copy_actual = files::identity(&fs::metadata(&dst_copy).unwrap());
        let mut copy_moved_id = copy_actual.clone();
        copy_moved_id["dev"] = json!(shifted_dev);
        let mut copy_from_id = copy_moved_id.clone();
        copy_from_id["ino"] = json!("777777");
        let copy_plan = make_move_plan(
            "op-nfs-copy",
            "vid-nfs-copy",
            &orig_src.to_string_lossy(),
            &dst_copy.to_string_lossy(),
            &copy_from_id,
        );
        let copy_ev = json!({
            "files": [{
                "source_identity": copy_from_id,
                "move_evidence": MoveEvidence {
                    source_parent: parent_moved.clone(),
                    destination_parent: parent_moved,
                    copy: Some(CopyProof {
                        temp: ".tmp-copy".into(),
                        identity: copy_moved_id,
                        digest: Some("a".repeat(64)),
                    }),
                    restored: None,
                }
            }]
        });
        store.save_preview(&copy_plan, None, crate::store::DEFAULT_PREVIEW_TTL_SECS).unwrap();
        store.admit(&copy_plan, copy_ev).unwrap();
        store.complete(&copy_plan, &json!({"ok": true})).unwrap();
        let copy_body = json!({
            "vid": "vid-nfs-copy",
            "source": dst_copy.to_string_lossy(),
            "origin": {
                "path": orig_src.to_string_lossy(),
                "dev": older_dev,
                "ino": "777777",
                "size": copy_actual["size"],
                "mtime_ns": copy_actual["mtime_ns"],
            },
            "current_identity": copy_actual,
        });
        assert_eq!(
            verify_origin(&config, &store.db, &copy_body).unwrap()["verified"],
            true
        );

        // 4. Reject mismatched ino, size, or mtime_ns in origin.
        for (field, bad_val) in [("ino", "99999999"), ("size", "1"), ("mtime_ns", "1")] {
            let mut tampered = single_reboot_body.clone();
            tampered["origin"][field] = json!(bad_val);
            assert!(
                verify_origin(&config, &store.db, &tampered).is_err(),
                "expected rejection when origin.{field} is tampered"
            );
        }

        // 5. Reject replaced destination file on disk with identical bytes/size/mtime (new inode).
        let replacement = alice_dir.join("nfs-moved.mp4.replacement");
        fs::write(&replacement, b"nfs-relocated-video-bytes").unwrap();
        let meta_old = fs::metadata(&dst).unwrap();
        let f_rep = fs::File::open(&replacement).unwrap();
        f_rep
            .set_times(
                fs::FileTimes::new()
                    .set_accessed(meta_old.accessed().unwrap())
                    .set_modified(meta_old.modified().unwrap()),
            )
            .unwrap();
        drop(f_rep);
        fs::rename(&replacement, &dst).unwrap();
        let new_actual = files::identity(&fs::metadata(&dst).unwrap());
        let mut replaced_body = single_reboot_body;
        replaced_body["current_identity"] = new_actual;
        assert!(verify_origin(&config, &store.db, &replaced_body).is_err());

        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore]
    fn benchmark_5000_row_fixture_latency() {
        let f = setup_perf_fixture(16_000);
        let db_bytes = fs::metadata(f.config.state_db()).unwrap().len();

        let measure = |label: &str, f_run: &dyn Fn() -> bool| {
            assert!(f_run(), "{label} warmup failed");
            let mut samples_ms = Vec::with_capacity(5);
            let mut errors = 0usize;
            for _ in 0..5 {
                let start = Instant::now();
                if !f_run() {
                    errors += 1;
                }
                samples_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            let mut sorted = samples_ms.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = sorted[2];
            let min = sorted[0];
            let max = sorted[4];
            println!(
                "BENCH {label}: median={median:.3} ms range={min:.3}..{max:.3} ms runs=5 errors={errors} samples={samples_ms:.3?} db_mib={:.2}",
                db_bytes as f64 / (1024.0 * 1024.0)
            );
            assert_eq!(errors, 0, "{label} had {errors} unexpected errors");
        };

        measure("verify_origin_hit", &|| {
            verify_origin(&f.config, &f.store.db, &f.move_9_body)
                .is_ok_and(|v| v["verified"] == true)
        });
        measure("reject_child_miss", &|| {
            person_batch::reject_child(&f.store, "nonexistent-child").is_ok()
        });
        measure("reject_child_hit", &|| {
            person_batch::reject_child(&f.store, "child-4").is_err()
        });
    }
}
