use face_file_operations::{
    Config, Engine, archive_api, auto_watermark, files, metadata, person_library, processing_result,
    processing_scheduler,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

struct ChannelFixture {
    root: PathBuf,
    config: Config,
}

impl ChannelFixture {
    fn new(label: &str) -> Self {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-channel-{label}-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        let ledger = root.join("ledger.db");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(media.join("pikpak/My Telegram")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators")).unwrap();
        fs::create_dir_all(media.join("pikpak/channels")).unwrap();
        fs::write(root.join(".fileops-fixture"), "channel integration fixture").unwrap();
        fs::write(
            base.join("person-renames.json"),
            json!({ "old": "MarioBase" }).to_string(),
        )
        .unwrap();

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

    fn engine(&self) -> Engine {
        Engine::new(self.config.clone()).unwrap()
    }

    fn add_review_video(
        &self,
        rel_dir: &str,
        filename: &str,
        vid: &str,
        bytes: &[u8],
        mark_key: &str,
        peach_asset_id: i64,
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
        let data = json!({
            "kind": "suggested",
            "suggested": "MarioBase",
            "suggested_kind": "channel",
            "ready": true,
            "text_complete": true,
            "face_complete": true,
            "face_skipped": false,
            "watermark": {
                "vid": vid,
                "path": path_str,
                "size": stat.len(),
                "mtime_ns": mtime_ns,
                "status": "done",
                "pipeline": "paddleocr-test-v2",
                "candidates": [{
                    "key": mark_key,
                    "text": "t.me/MarioBase",
                    "platform": "Telegram",
                    "kind": "account",
                    "token": "MarioBase",
                    "frames": 3,
                    "timestamp": 1.2
                }]
            },
            "face": {
                "version": "v1",
                "reference_version": "r1",
                "matches": [],
                "thumbs": []
            },
            "folder": [],
            "text_candidates": [],
            "candidates": [{
                "name": "MarioBase",
                "source": "watermark",
                "score": 0.96,
                "target_kind": "channel"
            }]
        });
        proc_conn
            .execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,data,auto_opt_out)
                 VALUES(?,?,?,?,?,'review','face','batch-1',1000.0,1000.0,0,0,?,0)",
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

        let peach = Connection::open(&self.config.ledger).unwrap();
        let win_path = metadata::win(&self.config, &path_str);
        peach
            .execute(
                "INSERT INTO asset(id,location,path,name,medium,size) VALUES(?,'local',?,?,'video',?)",
                params![peach_asset_id, win_path, filename, size],
            )
            .unwrap();
        file_path
    }
}

impl Drop for ChannelFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn channel_confirm_archive_unarchive_and_library_isolation() {
    let fx = ChannelFixture::new("e2e");
    let mark_key = "1".repeat(64);
    let src = fx.add_review_video(
        "My Telegram/MarioPack",
        "clip01.mp4",
        "vid-ch-1",
        b"mario-channel-video-1",
        &mark_key,
        101,
    );

    let mut engine = fx.engine();
    let page = archive_api::execute(&mut engine, "review-page", json!({"vid":"vid-ch-1"})).unwrap();
    assert_eq!(page["rows"][0]["vid"], "vid-ch-1");

    // 1. queue-confirm with target_kind="channel" silently ignores watermark_keys (manual-only channels)
    let confirm = archive_api::execute(
        &mut engine,
        "queue-confirm",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "creator": "MarioBase",
            "target_kind": "channel",
            "source": "review",
            "review_session": page["session"],
            "review_tokens": {"vid-ch-1": page["rows"][0]["review_token"]},
            "vids": ["vid-ch-1"],
            "watermark_keys": [&mark_key]
        }),
    )
    .expect("queue-confirm channel manually while ignoring watermark_keys");
    assert_eq!(confirm["ok"], true, "confirm={confirm}");
    assert_eq!(
        confirm["rule_warning"],
        Value::Null,
        "unexpected rule_warning: {confirm}"
    );

    let queue = read_json(&fx.config.base.join("integration-queue.json"));
    let row = &queue.as_array().unwrap()[0];
    assert_eq!(row["creator"].as_str(), Some("MarioBase"));
    assert_eq!(row["target_kind"].as_str(), Some("channel"));

    let channels_manual = read_json(&fx.config.base.join("channels-manual.json"));
    assert_eq!(channels_manual.as_array().unwrap().len(), 1);
    assert_eq!(channels_manual[0]["name"].as_str(), Some("MarioBase"));
    assert!(
        !fx.config.base.join("people-manual.json").exists(),
        "channels must never write people-manual.json"
    );
    assert!(
        !fx.config.base.join("watermarks/mappings.json").exists(),
        "manual channel confirmation must not write watermark rules"
    );

    // 2. Even with a legacy kind="channel" mapping in watermarks/mappings.json, a second video does NOT auto-group into channel:MarioBase
    fs::write(
        fx.config.base.join("watermarks/mappings.json"),
        json!({
            &mark_key: {
                "key": &mark_key,
                "kind": "channel",
                "creator": "MarioBase",
                "platform": "Telegram",
                "token": "MarioBase",
                "text": "t.me/MarioBase"
            }
        })
        .to_string(),
    )
    .unwrap();
    let second_key = "2".repeat(64);
    let _src2 = fx.add_review_video(
        "My Telegram/MarioPack",
        "clip02.mp4",
        "vid-ch-2",
        b"mario-channel-video-2",
        &second_key,
        102,
    );
    let channel_page =
        archive_api::execute(&mut engine, "review-page", json!({ "group": "channel:MarioBase" }))
            .expect("review-page channel:MarioBase");
    assert_ne!(
        channel_page["group"]["key"].as_str(),
        Some("channel:MarioBase"),
        "channel:MarioBase group must not exist: {channel_page}"
    );
    let page = archive_api::execute(&mut engine, "review-page", json!({ "group": "none" }))
        .expect("review-page none");
    assert_eq!(page["group"]["key"].as_str(), Some("none"), "page={page}");
    let tasks = page["rows"].as_array().unwrap();
    let second = tasks
        .iter()
        .find(|t| t["vid"].as_str() == Some("vid-ch-2"))
        .expect("vid-ch-2 should stay in none group");
    assert!(
        second["data"]["suggested_kind"].is_null(),
        "suggested_kind must be stripped: {second}"
    );

    // Assigned reference inputs must skip channel queue rows
    let ref_inputs = processing_result::assigned_reference_inputs(&fx.config).unwrap();
    assert!(ref_inputs.as_array().unwrap().is_empty());

    // 3. archive-apply moves into pikpak/channels/MarioBase/ and links Peach entity(kind='studio')
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    let preview_row = preview["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["vid"].as_str() == Some("vid-ch-1"))
        .unwrap();
    assert_eq!(preview_row["target_kind"].as_str(), Some("channel"));
    assert!(
        preview_row["dst"]
            .as_str()
            .unwrap()
            .contains("/pikpak/channels/MarioBase/")
    );
    let applied = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "vids": ["vid-ch-1"],
            "version": preview["version"]
        }),
    )
    .expect("archive-apply channel");
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["moved"].as_u64(), Some(1));
    assert!(!src.exists(), "source must be moved");
    let expected_dst = PathBuf::from(preview_row["dst"].as_str().unwrap());
    assert!(
        expected_dst.starts_with(fx.config.media.join("pikpak/channels/MarioBase")),
        "expected destination inside pikpak/channels/MarioBase: {}",
        expected_dst.display()
    );
    assert!(expected_dst.exists(), "must move to pikpak/channels/");

    let peach = Connection::open(&fx.config.ledger).unwrap();
    let entity_kind: String = peach
        .query_row(
            "SELECT kind FROM entity WHERE canonical_name='MarioBase'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(entity_kind, "studio");
    let role: String = peach
        .query_row(
            "SELECT ae.role FROM asset_entity ae JOIN entity e ON e.id = ae.entity_id WHERE ae.asset_id = 101 AND e.canonical_name = 'MarioBase'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(role, "studio");
    drop(peach);

    // pikpak/channels/ must be ignored by processing discovery
    let discovered = processing_scheduler::execute(
        &mut engine,
        "processing-discover",
        json!({}),
    )
    .unwrap();
    let new_vids = discovered["discovered"].as_u64().unwrap_or(0);
    assert_eq!(new_vids, 0, "pikpak/channels/ must not be rediscovered");

    // 4. person_library lists channels separately from creators
    let creators_only = person_library::list(&fx.config, None, false, "creator").unwrap();
    assert!(creators_only["names"].as_array().unwrap().is_empty());
    let channels_only = person_library::list(&fx.config, None, false, "channel").unwrap();
    assert_eq!(channels_only["names"], json!(["MarioBase"]));
    let channel_inv =
        person_library::list(&fx.config, Some("MarioBase"), false, "channel").unwrap();
    assert_eq!(channel_inv["files"].as_array().unwrap().len(), 1);

    // 5. archive-unarchive restores from pikpak/channels/MarioBase/ and removes studio link
    let unarchived = archive_api::execute(
        &mut engine,
        "archive-unarchive",
        json!({ "vid": "vid-ch-1" }),
    )
    .expect("archive-unarchive channel");
    assert_eq!(unarchived["vid"].as_str(), Some("vid-ch-1"));
    assert!(src.exists(), "source must be restored");
    assert!(!expected_dst.exists(), "channel archive file must be removed");

    let peach = Connection::open(&fx.config.ledger).unwrap();
    let remaining_links: i64 = peach
        .query_row(
            "SELECT COUNT(*) FROM asset_entity WHERE asset_id = 101 AND role = 'studio'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining_links, 0);
}

#[test]
fn processing_result_ignores_legacy_channel_watermark_mappings() {
    let key = "a".repeat(64);
    let mappings = json!({
        &key: {
            "kind": "channel",
            "creator": "MarioBase",
            "text": "t.me/MarioBase",
            "platform": "Telegram",
            "token": "MarioBase"
        }
    });
    let index = processing_result::handle_mapping_index(&mappings);
    let watermark = json!({
        "status": "done",
        "candidates": [{
            "key": "b".repeat(64),
            "text": "T.ME/MarioBase",
            "platform": "Telegram",
            "kind": "account",
            "token": "mariobase",
            "frames": 3,
            "timestamp": 2.0
        }]
    });
    let mut cands = vec![];
    cands.extend(processing_result::candidates_from_text_with_index(
        &watermark,
        &mappings,
        &index,
        &[],
        &json!({}),
    ));
    assert!(cands.is_empty(), "legacy channel mappings must emit no candidates: {cands:?}");

    let resolved = processing_result::resolve_candidates(&[json!({
        "name": "MarioBase",
        "source": "watermark",
        "score": 0.96,
        "target_kind": "channel",
        "confirmed": true
    })]);
    assert_eq!(resolved["kind"].as_str(), Some("none"));
    assert_eq!(resolved["suggested"], Value::Null);
    assert!(resolved["suggested_kind"].is_null());
    assert!(resolved["candidates"].as_array().unwrap().is_empty());
}

#[test]
fn auto_watermark_ignores_legacy_channel_mapping() {
    let fx = ChannelFixture::new("auto-wm-ignore-channel");
    let mark_key = "3".repeat(64);
    fs::create_dir_all(fx.config.channels().join("MarioBase")).unwrap();
    fs::write(
        fx.config.base.join("watermarks/worker.json"),
        json!({ "pipeline": "paddleocr-test-v2" }).to_string(),
    )
    .unwrap();
    fs::write(
        fx.config.base.join("watermarks/mappings.json"),
        json!({
            &mark_key: {
                "key": &mark_key,
                "kind": "channel",
                "creator": "MarioBase",
                "platform": "Telegram",
                "token": "MarioBase",
                "text": "t.me/MarioBase"
            }
        })
        .to_string(),
    )
    .unwrap();
    let _src = fx.add_review_video(
        "My Telegram/MarioPack",
        "clip03.mp4",
        "vid-ch-auto-1",
        b"mario-channel-video-3",
        &mark_key,
        103,
    );
    let ctx = auto_watermark::AutoMatchContext::load(&fx.config).unwrap();
    let proc_conn = processing_scheduler::open_or_init(&fx.config).unwrap();
    let task: Value = proc_conn
        .query_row(
            "SELECT vid, path, name, size, mtime_ns, stage, retry_stage, manual, deferred, auto_opt_out, data FROM tasks WHERE vid = ?",
            ["vid-ch-auto-1"],
            |r| {
                Ok(json!({
                    "vid": r.get::<_, String>(0)?,
                    "path": r.get::<_, String>(1)?,
                    "name": r.get::<_, String>(2)?,
                    "size": r.get::<_, i64>(3)?,
                    "mtime_ns": r.get::<_, String>(4)?,
                    "stage": r.get::<_, String>(5)?,
                    "retry_stage": r.get::<_, String>(6)?,
                    "manual": r.get::<_, i64>(7)?,
                    "deferred": r.get::<_, i64>(8)?,
                    "auto_opt_out": r.get::<_, i64>(9)?,
                    "data": r.get::<_, String>(10)?,
                }))
            },
        )
        .unwrap();
    let mut reserved = BTreeSet::new();
    let decision = auto_watermark::evaluate_auto_watermark_match(
        &fx.config,
        &ctx,
        &task,
        &mut reserved,
    )
    .unwrap();
    assert!(
        matches!(decision, auto_watermark::AutoMatchDecision::Skipped { .. }),
        "legacy channel mapping must never auto-match: {decision:?}"
    );
}

#[test]
fn channel_archive_apply_creates_missing_collection_root() {
    let fx = ChannelFixture::new("missing-channels");
    fs::remove_dir_all(fx.config.channels()).unwrap();
    assert!(!fx.config.channels().exists());
    let src = fx.add_review_video(
        "My Telegram/MarioPack",
        "clip-missing-root.mp4",
        "vid-ch-missing-root",
        b"mario-channel-missing-root",
        &"4".repeat(64),
        104,
    );
    let mut engine = fx.engine();
    let page = archive_api::execute(&mut engine, "review-page", json!({"vid":"vid-ch-missing-root"})).unwrap();
    assert_eq!(page["rows"][0]["vid"], "vid-ch-missing-root");
    archive_api::execute(
        &mut engine,
        "queue-confirm",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "creator": "MarioBase",
            "target_kind": "channel",
            "source": "review",
            "review_session": page["session"],
            "review_tokens": {"vid-ch-missing-root": page["rows"][0]["review_token"]},
            "vids": ["vid-ch-missing-root"]
        }),
    )
    .expect("queue-confirm channel");
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    let preview_row = preview["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["vid"].as_str() == Some("vid-ch-missing-root"))
        .expect("preview row");
    assert!(
        preview_row["dst"]
            .as_str()
            .unwrap()
            .contains("/pikpak/channels/MarioBase/")
    );
    let applied = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "vids": ["vid-ch-missing-root"],
            "version": preview["version"]
        }),
    )
    .expect("archive-apply creates the missing channels collection");
    assert_eq!(applied["moved"].as_u64(), Some(1), "{applied}");
    let dst = PathBuf::from(preview_row["dst"].as_str().unwrap());
    assert!(!src.exists(), "source must be moved");
    assert!(
        dst.exists(),
        "channel file must land under the new collection"
    );
    assert!(
        dst.starts_with(fx.config.channels().join("MarioBase")),
        "destination {}",
        dst.display()
    );
    assert!(fx.config.channels().is_dir());
}
