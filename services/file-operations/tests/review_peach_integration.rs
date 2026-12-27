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
    fs::write(src.with_extension("srt"),b"subtitle").unwrap();
    fs::write(src.parent().unwrap().join("shared.png"),b"shared").unwrap();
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
    assert_eq!(res["companions"]["moved"],2);
    assert_eq!(fs::read(PathBuf::from(&dst).with_extension("srt")).unwrap(),b"subtitle");
    assert_eq!(fs::read(PathBuf::from(&dst).parent().unwrap().join("shared.png")).unwrap(),b"shared");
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

#[test]
fn direct_execute_peach_handoff_is_atomic_idempotent_and_rejects_non_direct_actions() {
    let fx = TestFixture::new("direct-peach");
    let existing = fx.config.jav().join("Telegram-未整理/MIKR-055-C.mp4");
    fs::write(&existing, b"existing-mikr055").unwrap();
    let src = fx.add_review_task(
        "My Telegram/From-Tg",
        "MIKR_055.mp4",
        "vid-direct-peach",
        b"direct-peach-bytes",
        json!([{"text": "IPPA", "score": 0.99}]),
        json!({
            "detected": true,
            "code": "MIKR-055",
            "subtitle_hint": "C",
            "markers": ["IPPA"],
            "sources": ["watermark"]
        }),
        Some(701),
    );

    let mut engine = Engine::new(fx.config.clone()).unwrap();
    let page = review_sessions::execute(&mut engine, "review-page", json!({"view": "jav"})).unwrap();
    let session = page["session"].as_str().unwrap().to_owned();
    let task = &page["rows"].as_array().unwrap()[0];

    let op_id = uuid::Uuid::new_v4().to_string();
    let req = handoff_request(
        op_id.clone(),
        &session,
        "face:42a06843f70491ea",
        &[task],
        "Telegram-未整理",
        json!({"vid-direct-peach": {"code": "mikr-055", "suffix": "-C"}}),
    );
    let res = engine.execute_direct(req.clone()).unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["handoff"], "peach");
    assert_eq!(res["staged"], false);
    assert!(!src.exists());
    assert!(!fx.config.base.join("staging-origins.json").exists());
    let expected_dst = fx.config.jav().join("Telegram-未整理/MIKR-055-C (2).mp4");
    assert_eq!(fs::read(&expected_dst).unwrap(), b"direct-peach-bytes");

    let peach = Connection::open(&fx.config.ledger).unwrap();
    let (asset_path, asset_code): (String, Option<String>) = peach
        .query_row("SELECT path, code FROM asset WHERE id=701", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(asset_path, metadata::win(&fx.config, &expected_dst.to_string_lossy()));
    assert_eq!(asset_code.as_deref(), Some("MIKR-055"));

    // Idempotent replay succeeds with identical result.
    assert_eq!(engine.execute_direct(req).unwrap(), res);

    // Non-direct actions must be rejected by execute_direct.
    let non_direct = Request {
        id: uuid::Uuid::new_v4().to_string(),
        action: "delete-files".into(),
        person: "Alice".into(),
        files: vec![],
        filename: String::new(),
        target_person: None,
        target_folder: None,
        payload: None,
    };
    let err = engine.execute_direct(non_direct).unwrap_err();
    assert_eq!(err.status, 400);
}

#[test]
fn http_direct_execute_post_202_claims_owner_queues_and_persists_rejected_on_conflict() {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn http_req(addr: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let payload = body.map(|b| serde_json::to_vec(b).unwrap()).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        if !payload.is_empty() {
            stream.write_all(&payload).unwrap();
        }
        stream.flush().unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap();
        let mut body_bytes = &raw[split + 4..];
        let decoded = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            let mut out = Vec::new();
            while let Some(pos) = body_bytes.windows(2).position(|w| w == b"\r\n") {
                let hex = std::str::from_utf8(&body_bytes[..pos])
                    .unwrap()
                    .split(';')
                    .next()
                    .unwrap()
                    .trim();
                let len = usize::from_str_radix(hex, 16).unwrap_or(0);
                body_bytes = &body_bytes[pos + 2..];
                if len == 0 {
                    break;
                }
                out.extend_from_slice(&body_bytes[..len]);
                body_bytes = &body_bytes[len + 2..];
            }
            out
        } else {
            body_bytes.to_vec()
        };
        (status, serde_json::from_slice(&decoded).unwrap_or(Value::Null))
    }

    let root = fs::canonicalize("/tmp")
        .unwrap()
        .join(format!("face-admin-person-fileops-peach-http-{}", uuid::Uuid::new_v4()));
    let base = root.join("base");
    let media = root.join("media");
    let ledger = root.join("ledger.db");
    fs::create_dir_all(base.join("processing")).unwrap();
    fs::create_dir_all(media.join("pikpak/My Telegram")).unwrap();
    fs::create_dir_all(media.join("pikpak/creators")).unwrap();
    fs::create_dir_all(media.join("jav/Telegram-未整理")).unwrap();
    fs::write(root.join(".fileops-fixture"), "person file operations").unwrap();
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
        .execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql"))
        .unwrap();
    drop(peach);
    let fx = TestFixture {
        root: root.clone(),
        config: Config {
            base,
            media,
            ledger,
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: Some(root),
            parity_root: None,
        },
    };
    drop(processing_scheduler::open_or_init(&fx.config).unwrap());
    let _src1 = fx.add_review_task(
        "My Telegram/From-Tg",
        "h1.mp4",
        "vid-h1",
        b"h1-bytes",
        json!([]),
        json!({"detected": true, "code": "IPZZ-111", "subtitle_hint": ""}),
        Some(801),
    );
    let _src2 = fx.add_review_task(
        "My Telegram/From-Tg",
        "h2.mp4",
        "vid-h2",
        b"h2-bytes",
        json!([]),
        json!({"detected": true, "code": "IPZZ-222", "subtitle_hint": ""}),
        Some(802),
    );
    let _src3 = fx.add_review_task(
        "My Telegram/From-Tg",
        "h3.mp4",
        "vid-h3",
        b"h3-bytes",
        json!([]),
        json!({"detected": true, "code": "IPZZ-333", "subtitle_hint": ""}),
        Some(803),
    );

    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let bin = env!("CARGO_BIN_EXE_face-file-operations");
    let child = Command::new(bin)
        .env("FACES_BASE", &fx.config.base)
        .env("MEDIA2_ROOT", &fx.config.media)
        .env("PEACH_LEDGER_PATH", &fx.config.ledger)
        .env("FILE_OPERATIONS_BIND", addr.to_string())
        .env("FILE_OPERATIONS_FIXTURE_ROOT", &fx.root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _guard = ChildGuard(child);

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let (ps, page) = http_req(addr, "POST", "/v1/archive", Some(&json!({"command": "review-page", "body": {"view": "jav"}})));
    assert_eq!(ps, 200);
    let session = page["session"].as_str().unwrap().to_owned();
    let rows = page["rows"].as_array().unwrap();
    let r1 = rows.iter().find(|r| r["vid"] == "vid-h1").unwrap().clone();
    let r2 = rows.iter().find(|r| r["vid"] == "vid-h2").unwrap().clone();
    let r3 = rows.iter().find(|r| r["vid"] == "vid-h3").unwrap().clone();

    let dedicated = _src1.with_extension("jpg");
    fs::write(&dedicated,b"image").unwrap();
    // Pause Op1 (review-delete vid-h1) right after admission.
    fs::write(
        fx.root.join("rust-fault.json"),
        json!({"phase": "admitted", "mode": "pause", "milliseconds": 600}).to_string(),
    )
    .unwrap();
    let op1 = uuid::Uuid::new_v4().to_string();
    let op1_req = json!({
        "mode": "execute",
        "request": {
            "id": op1,
            "action": "review-delete",
            "person": "",
            "files": [],
            "filename": "",
            "payload": {
                "vids": ["vid-h1"],
                "review_session": session,
                "review_tokens": {"vid-h1": r1["review_token"]},
                "fingerprints": {"vid-h1": {"path": r1["path"], "size": r1["size"], "mtime_ns": r1["mtime_ns"]}}
            }
        }
    });
    let t1 = std::thread::spawn(move || http_req(addr, "POST", "/v1/person-files", Some(&op1_req)));
    let reached = fx.root.join("rust-fault-reached.json");
    let wait_start = Instant::now();
    while !reached.exists() {
        assert!(wait_start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = fs::remove_file(fx.root.join("rust-fault.json"));
    let _ = fs::remove_file(&reached);

    // Disjoint Op2 (review-peach-handoff vid-h2) with wait_ms=10 -> HTTP 202 + routing owner claimed immediately.
    let op2 = uuid::Uuid::new_v4().to_string();
    let (s2, res2) = http_req(
        addr,
        "POST",
        "/v1/person-files",
        Some(&json!({
            "mode": "execute",
            "wait_ms": 10,
            "request": {
                "id": op2,
                "action": "review-peach-handoff",
                "person": "",
                "files": [],
                "filename": "",
                "payload": {
                    "vids": ["vid-h2"],
                    "review_session": session,
                    "review_tokens": {"vid-h2": r2["review_token"]},
                    "fingerprints": {"vid-h2": {"path": r2["path"], "size": r2["size"], "mtime_ns": r2["mtime_ns"]}},
                    "target_folder": "Telegram-未整理",
                    "items": {"vid-h2": {"code": "IPZZ-222", "suffix": ""}}
                }
            }
        })),
    );
    assert_eq!(s2, 202, "expected 202 for queued direct execute: {res2}");
    assert!(
        fx.config.base.join(format!("file-operation-routing/{op2}.json")).is_file(),
        "routing owner must be claimed before HTTP 202"
    );

    let (s1, res1) = t1.join().unwrap();
    assert!(dedicated.is_file(), "review-delete must not cascade");
    assert_eq!(s1, 200, "Op1 review-delete execute failed: {res1}");
    let poll_start = Instant::now();
    loop {
        let (st_code, st) = http_req(addr, "GET", &format!("/v1/person-files?id={op2}"), None);
        assert_eq!(st_code, 200);
        if st["status"] == "complete" {
            break;
        }
        assert!(poll_start.elapsed() < Duration::from_secs(5), "Op2 did not complete: {st}");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(fx.config.jav().join("Telegram-未整理/IPZZ-222.mp4").is_file());

    // Conflicting Op4 (review-peach-handoff vid-h1 after Op1 staged it) behind paused Op3 -> 202 then terminal rejected.
    fs::write(
        fx.root.join("rust-fault.json"),
        json!({"phase": "admitted", "mode": "pause", "milliseconds": 600}).to_string(),
    )
    .unwrap();
    let op3 = uuid::Uuid::new_v4().to_string();
    let op3_req = json!({
        "mode": "execute",
        "request": {
            "id": op3,
            "action": "review-delete",
            "person": "",
            "files": [],
            "filename": "",
            "payload": {
                "vids": ["vid-h3"],
                "review_session": session,
                "review_tokens": {"vid-h3": r3["review_token"]},
                "fingerprints": {"vid-h3": {"path": r3["path"], "size": r3["size"], "mtime_ns": r3["mtime_ns"]}}
            }
        }
    });
    let t3 = std::thread::spawn(move || http_req(addr, "POST", "/v1/person-files", Some(&op3_req)));
    let wait_start3 = Instant::now();
    while !reached.exists() {
        assert!(wait_start3.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = fs::remove_file(fx.root.join("rust-fault.json"));
    let _ = fs::remove_file(&reached);

    let op4 = uuid::Uuid::new_v4().to_string();
    let (s4, res4) = http_req(
        addr,
        "POST",
        "/v1/person-files",
        Some(&json!({
            "mode": "execute",
            "wait_ms": 10,
            "request": {
                "id": op4,
                "action": "review-peach-handoff",
                "person": "",
                "files": [],
                "filename": "",
                "payload": {
                    "vids": ["vid-h1"],
                    "review_session": session,
                    "review_tokens": {"vid-h1": r1["review_token"]},
                    "fingerprints": {"vid-h1": {"path": r1["path"], "size": r1["size"], "mtime_ns": r1["mtime_ns"]}},
                    "target_folder": "Telegram-未整理",
                    "items": {"vid-h1": {"code": "IPZZ-111", "suffix": ""}}
                }
            }
        })),
    );
    assert_eq!(s4, 202, "expected 202 for queued Op4: {res4}");
    let (s3, _) = t3.join().unwrap();
    assert_eq!(s3, 200);

    let poll_start4 = Instant::now();
    let mut final_st4 = Value::Null;
    while poll_start4.elapsed() < Duration::from_secs(5) {
        let (st_code, st) = http_req(addr, "GET", &format!("/v1/person-files?id={op4}"), None);
        assert_eq!(st_code, 200);
        if st["status"] != "queued" && st["status"] != "running" {
            final_st4 = st;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(final_st4["status"], "rejected", "Op4 must persist rejected: {final_st4}");
    assert_eq!(final_st4["io_state"], "idle");
    assert_eq!(final_st4["operation_error"]["http_status"], 409);
    assert_eq!(final_st4["operation_error"]["code"], "source_changed");
    assert_eq!(final_st4["operation_error"]["retryable"], false);
}
