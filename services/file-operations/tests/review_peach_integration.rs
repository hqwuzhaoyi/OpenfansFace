use face_file_operations::{
    Config, Engine, files, jav, metadata,
    model::Request,
    processing_scheduler, review_sessions, shared_metadata,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

struct TestFixture {
    root: PathBuf,
    config: Config,
}

impl TestFixture {
    fn new(label: &str) -> Self {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-review-peach-{label}-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        let ledger = root.join("ledger.db");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak/My Telegram")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators")).unwrap();
        fs::create_dir_all(media.join("jav/Telegram-未整理")).unwrap();
        fs::write(root.join(".fileops-fixture"), "review-peach integration fixture").unwrap();

        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();
        drop(faces);

        let peach = Connection::open(&ledger).unwrap();
        peach
            .execute_batch(include_str!(
                "../../../tests/fixtures/peach-contract-schema.sql"
            ))
            .unwrap();
        drop(peach);

        let config = Config {
            base,
            media,
            ledger,
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: Some(root.clone()),
            parity_root: None,
        };
        let proc_conn = processing_scheduler::open_or_init(&config).unwrap();
        drop(proc_conn);

        Self { root, config }
    }

    fn add_review_task(
        &self,
        rel_dir: &str,
        filename: &str,
        vid: &str,
        bytes: &[u8],
        watermark_candidates: Value,
        watermark_jav: Value,
        peach_asset_id: Option<i64>,
    ) -> PathBuf {
        let dir = self.config.media.join("pikpak").join(rel_dir);
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join(filename);
        fs::write(&file_path, bytes).unwrap();
        let stat = fs::metadata(&file_path).unwrap();
        let path_str = file_path.to_string_lossy().to_string();
        let mtime_ns = files::mtime_ns(&stat);
        let size = stat.len() as i64;

        let faces = Connection::open(self.config.base.join("faces.db")).unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                params![vid, path_str, filename, dir.to_string_lossy().to_string()],
            )
            .unwrap();

        let proc_conn = processing_scheduler::open_or_init(&self.config).unwrap();
        let mut watermark = json!({
            "vid": vid,
            "path": path_str,
            "size": stat.len(),
            "mtime_ns": mtime_ns,
            "status": "done",
            "pipeline": "paddleocr-3.3.2-ppocrv5-mobile-watermark-v4",
            "candidates": watermark_candidates,
        });
        if !watermark_jav.is_null() {
            watermark["jav"] = watermark_jav;
        }
        let data = json!({
            "kind": "none",
            "suggested": Value::Null,
            "ready": true,
            "text_complete": true,
            "face_complete": true,
            "face_skipped": false,
            "watermark": watermark,
            "face": {
                "version": "v1",
                "reference_version": "r1",
                "matches": [],
                "thumbs": [],
                "unknown_group": "42a06843f70491ea",
            },
            "folder": [],
            "text_candidates": [],
            "candidates": [],
        });
        proc_conn
            .execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,data,auto_opt_out)
                 VALUES(?,?,?,?,?,'review','text','batch-1',1000.0,1000.0,0,0,?,0)",
                params![
                    vid,
                    path_str,
                    filename,
                    size,
                    mtime_ns,
                    serde_json::to_string(&data).unwrap()
                ],
            )
            .unwrap();

        if let Some(aid) = peach_asset_id {
            let peach = Connection::open(&self.config.ledger).unwrap();
            let win_path = metadata::win(&self.config, &path_str);
            peach
                .execute(
                    "INSERT INTO asset(id,location,path,name,medium,size) VALUES(?,'local',?,?,'video',?)",
                    params![aid, win_path, filename, size],
                )
                .unwrap();
        }
        file_path
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn handoff_request(
    id: String,
    session: &str,
    group_key: &str,
    tasks: &[&Value],
    target_folder: &str,
    items: Value,
) -> Request {
    let vids: Vec<String> = tasks
        .iter()
        .map(|t| t["vid"].as_str().unwrap().to_owned())
        .collect();
    let tokens: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| (t["vid"].as_str().unwrap().to_owned(), t["review_token"].clone()))
        .collect();
    let fingerprints: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| {
            (
                t["vid"].as_str().unwrap().to_owned(),
                json!({
                    "path": t["path"],
                    "size": t["size"],
                    "mtime_ns": t["mtime_ns"],
                }),
            )
        })
        .collect();
    Request {
        id,
        action: "review-peach-handoff".into(),
        person: String::new(),
        files: vec![],
        filename: String::new(),
        target_person: None,
        target_folder: None,
        payload: Some(json!({
            "vids": vids,
            "review_session": session,
            "review_tokens": tokens,
            "review_group": { "key": group_key, "deferred": false },
            "fingerprints": fingerprints,
            "target_folder": target_folder,
            "items": items,
        })),
    }
}

#[test]
fn peach_handoff_moves_file_updates_ledger_code_and_excludes_task() {
    let fx = TestFixture::new("handoff-main");
    let src = fx.add_review_task(
        "My Telegram/From-Tg",
        "From-Tg-AgADhxs.mp4",
        "vid-mikr018",
        b"mikr-018-video-bytes",
        json!([{"text": "IPPA", "score": 0.996}]),
        json!({
            "detected": true,
            "code": "MIKR-018",
            "subtitle_hint": "C",
            "markers": ["IPPA", "010054"],
            "sources": ["intro_ocr", "watermark"]
        }),
        Some(501),
    );
    // Also add a non-JAV video to verify view=jav filtering & counts
    let _other = fx.add_review_task(
        "My Telegram/From-Other",
        "creator-clip.mp4",
        "vid-other",
        b"creator-bytes",
        json!([{"text": "SOD", "score": 0.9}]),
        Value::Null,
        None,
    );

    let mut engine = Engine::new(fx.config.clone()).unwrap();
    let jav_page = review_sessions::execute(
        &mut engine,
        "review-page",
        json!({"view": "jav"}),
    )
    .unwrap();
    assert_eq!(jav_page["counts"]["all"], 2);
    assert_eq!(jav_page["counts"]["jav"], 1);
    let session = jav_page["session"].as_str().unwrap().to_owned();
    let rows = jav_page["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let task = &rows[0];
    assert_eq!(task["vid"], "vid-mikr018");
    assert_eq!(task["data"]["jav"]["code"], "MIKR-018");

    let op_id = uuid::Uuid::new_v4().to_string();
    let req = handoff_request(
        op_id,
        &session,
        "face:42a06843f70491ea",
        &[task],
        "Telegram-未整理",
        json!({"vid-mikr018": {"code": "mikr-018", "suffix": "-C"}}),
    );
    let plan_val = engine.preview(req.clone()).unwrap();
    let version = plan_val["version"].as_str().unwrap().to_owned();
    let dst = plan_val["files"][0]["dst"].as_str().unwrap().to_owned();
    assert!(dst.ends_with("/jav/Telegram-未整理/MIKR-018-C.mp4"));

    let res = engine.apply(req, version).unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["staged"], false);
    assert_eq!(res["handoff"], "peach");
    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"mikr-018-video-bytes");
    assert!(!fx.config.base.join("staging-origins.json").exists());

    let proc_conn = Connection::open(fx.config.base.join("processing/processing.db")).unwrap();
    let (stage, task_path): (String, String) = proc_conn
        .query_row("SELECT stage, path FROM tasks WHERE vid='vid-mikr018'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(stage, "excluded");
    assert_eq!(task_path, dst);

    let peach = Connection::open(&fx.config.ledger).unwrap();
    let (asset_path, asset_name, asset_code): (String, String, Option<String>) = peach
        .query_row("SELECT path, name, code FROM asset WHERE id=501", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(asset_path, metadata::win(&fx.config, &dst));
    assert_eq!(asset_name, "MIKR-018-C.mp4");
    assert_eq!(asset_code.as_deref(), Some("MIKR-018"));
    let creator_cnt: i64 = peach
        .query_row("SELECT COUNT(*) FROM entity WHERE kind='creator'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(creator_cnt, 0);

    let after_page = review_sessions::execute(
        &mut engine,
        "review-page",
        json!({"session": session, "view": "jav"}),
    )
    .unwrap();
    assert_eq!(after_page["rows"].as_array().unwrap().len(), 0);
    assert_eq!(after_page["counts"]["jav"], 0);
}

#[test]
fn peach_handoff_keeps_both_on_collision_and_lookup_reports_existing_performer() {
    let fx = TestFixture::new("collision-lookup");
    // Pre-existing file & Peach asset for MIKR-031 with performer 森日向子
    let existing_dir = fx.config.jav().join("森日向子");
    fs::create_dir_all(&existing_dir).unwrap();
    let existing_file = existing_dir.join("MIKR-031.mp4");
    fs::write(&existing_file, b"original-mikr031").unwrap();
    let occupied_dst = fx.config.jav().join("Telegram-未整理/MIKR-031-C.mp4");
    fs::write(&occupied_dst, b"already-in-landing").unwrap();

    {
        let peach = Connection::open(&fx.config.ledger).unwrap();
        peach
            .execute(
                "INSERT INTO asset(id,location,path,name,medium,size,code,studio) VALUES(41666,'local',?,?,'video',7639649234,'MIKR-031','MOODYZ')",
                params![metadata::win(&fx.config, &existing_file.to_string_lossy()), "MIKR-031.mp4"],
            )
            .unwrap();
        peach
            .execute(
                "INSERT INTO entity(id,kind,canonical_name,normalized_name,created_at,updated_at) VALUES(1,'performer','森日向子','森日向子','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        peach
            .execute(
                "INSERT INTO asset_entity(asset_id,entity_id,role,source,first_seen_at,last_seen_at) VALUES(41666,1,'performer','javdb','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
    }

    // Legacy v2 task (no watermark.jav, only IPPA marker + filename fallback)
    let _src = fx.add_review_task(
        "My Telegram/From-Tg",
        "MIKR_031_中文字幕.mp4",
        "vid-mikr031",
        b"new-mikr031-c",
        json!([{"text": "IPPA", "score": 0.996}]),
        Value::Null,
        None,
    );

    // Unorganized pikpak self-hit must be ignored by lookup_peach, while organized /jav/ hit returns numeric id & size.
    {
        let ledger = rusqlite::Connection::open(&fx.config.ledger).unwrap();
        ledger
            .execute(
                "INSERT INTO asset(id,location,path,name,medium,size,code) VALUES(17568,'local','R:\\media\\pikpak\\My Telegram\\From-Tg\\MARIN-076 marin76.mp4','MARIN-076 marin76.mp4','video',611568710,'MARIN-076')",
                [],
            )
            .unwrap();
    }

    let mut engine = Engine::new(fx.config.clone()).unwrap();
    let lookup = shared_metadata::execute(
        &mut engine,
        "review-peach-lookup",
        json!({"codes": ["mikr-031", "marin-076"]}),
    )
    .unwrap();
    assert_eq!(lookup["codes"]["MIKR-031"]["exists"], true);
    assert_eq!(lookup["codes"]["MIKR-031"]["assets"][0]["id"], json!(41666));
    assert_eq!(lookup["codes"]["MIKR-031"]["assets"][0]["size"], json!(7639649234i64));
    assert_eq!(lookup["codes"]["MARIN-076"]["exists"], false);
    assert_eq!(lookup["codes"]["MARIN-076"]["assets"], json!([]));
    assert_eq!(lookup["codes"]["MIKR-031"]["performers"], json!(["森日向子"]));
    assert_eq!(lookup["default_folder"], "Telegram-未整理");
    assert!(lookup["folders"].as_array().unwrap().contains(&json!("森日向子")));

    let page = review_sessions::execute(&mut engine, "review-page", json!({"view": "jav"})).unwrap();
    let session = page["session"].as_str().unwrap().to_owned();
    let task = &page["rows"].as_array().unwrap()[0];
    assert_eq!(task["data"]["jav"]["code"], "MIKR-031");
    assert_eq!(task["data"]["jav"]["subtitle_hint"], "C");

    let req = handoff_request(
        uuid::Uuid::new_v4().to_string(),
        &session,
        "face:42a06843f70491ea",
        &[task],
        "Telegram-未整理",
        json!({"vid-mikr031": {"code": "MIKR-031", "suffix": "-C"}}),
    );
    let plan_val = engine.preview(req.clone()).unwrap();
    let version = plan_val["version"].as_str().unwrap().to_owned();
    let dst = plan_val["files"][0]["dst"].as_str().unwrap().to_owned();
    assert!(dst.ends_with("/jav/Telegram-未整理/MIKR-031-C (2).mp4"));

    engine.apply(req, version).unwrap();
    assert_eq!(fs::read(&occupied_dst).unwrap(), b"already-in-landing");
    assert_eq!(fs::read(&dst).unwrap(), b"new-mikr031-c");
}

#[test]
fn peach_handoff_rejects_traversal_and_invalid_code() {
    let fx = TestFixture::new("security");
    let _src = fx.add_review_task(
        "My Telegram",
        "MIKR-018.mp4",
        "vid-sec",
        b"bytes",
        json!([]),
        Value::Null,
        None,
    );
    let mut engine = Engine::new(fx.config.clone()).unwrap();
    let page = review_sessions::execute(&mut engine, "review-page", json!({"view": "jav"})).unwrap();
    let session = page["session"].as_str().unwrap().to_owned();
    let task = &page["rows"].as_array().unwrap()[0];

    let bad_folder = handoff_request(
        uuid::Uuid::new_v4().to_string(),
        &session,
        "face:42a06843f70491ea",
        &[task],
        "../outside",
        json!({}),
    );
    assert_eq!(engine.preview(bad_folder).unwrap_err().status, 400);

    let bad_code = handoff_request(
        uuid::Uuid::new_v4().to_string(),
        &session,
        "face:42a06843f70491ea",
        &[task],
        "Telegram-未整理",
        json!({"vid-sec": {"code": "BAD/CODE"}}),
    );
    assert_eq!(engine.preview(bad_code).unwrap_err().status, 400);

    // Ensure jav module unit helpers agree
    assert!(jav::canonicalize_code("MIKR-018").is_ok());
}
