use face_file_operations::{Config, files, metadata, processing_scheduler};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct ZeroCollisionFixture {
    root: PathBuf,
    config: Config,
}

impl ZeroCollisionFixture {
    fn new(label: &str) -> Self {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-admin-person-fileops-zc-{label}-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        let ledger = root.join("ledger.db");

        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(base.join("external-profiles")).unwrap();
        fs::create_dir_all(media.join("pikpak/inbox")).unwrap();
        fs::create_dir_all(media.join("pikpak/My Telegram/From-Tg")).unwrap();
        for person in ["Alice", "Bob", "Carol"] {
            fs::create_dir_all(media.join("pikpak/creators").join(person)).unwrap();
        }
        fs::create_dir_all(media.join("jav/Telegram-未整理")).unwrap();
        // Exact marker content required by Config::from_env() for fixture fault injection.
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
            .execute_batch(include_str!(
                "../../../tests/fixtures/peach-contract-schema.sql"
            ))
            .unwrap();
        for (id, name, norm) in [
            (1i64, "Alice", "alice"),
            (2i64, "Bob", "bob"),
            (3i64, "Carol", "carol"),
        ] {
            peach
                .execute(
                    "INSERT INTO entity(id,kind,canonical_name,normalized_name,metadata_json,created_at,updated_at)
                     VALUES(?,'creator',?,?,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                    params![id, name, norm],
                )
                .unwrap();
        }
        drop(peach);

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: ledger.clone(),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: Some(root.clone()),
            parity_root: None,
        };
        let proc_conn = processing_scheduler::open_or_init(&config).unwrap();
        drop(proc_conn);

        Self::seed_base_jsons(&base);

        Self { root, config }
    }

    fn seed_base_jsons(base: &Path) {
        let defaults: &[(&str, Value)] = &[
            ("people-deleted.json", json!({})),
            ("report.json", json!({"stats": {}, "identities": []})),
            ("claims-detail.json", json!([])),
            ("clusters.json", json!([])),
            ("integration-queue.json", json!([])),
            ("archive-history.json", json!([])),
            ("people-manual.json", json!([])),
            ("template-overrides.json", json!({})),
            ("watermarks/mappings.json", json!({})),
            ("watermarks/results.json", json!({})),
            ("person-rejections.json", json!({})),
            ("video-path-overrides.json", json!({})),
            ("person-renames.json", json!({})),
            (
                "external-profiles/manual-links.json",
                json!({"version": 1, "source": "nv-pu-sa", "links": []}),
            ),
            (
                "external-profiles/reviewed-links.json",
                json!({"version": 1, "source": "nv-pu-sa", "links": []}),
            ),
            ("staging-origins.json", json!({})),
        ];
        for (rel, val) in defaults {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, serde_json::to_string_pretty(val).unwrap()).unwrap();
        }
    }

    fn add_peach_creator(&self, id: i64, name: &str) {
        let dir = self.config.creators().join(name);
        fs::create_dir_all(&dir).unwrap();
        let peach = Connection::open(&self.config.ledger).unwrap();
        peach
            .execute(
                "INSERT OR IGNORE INTO entity(id,kind,canonical_name,normalized_name,metadata_json,created_at,updated_at)
                 VALUES(?,'creator',?,?,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                params![id, name, name.to_lowercase()],
            )
            .unwrap();
    }

    fn add_person_video(
        &self,
        person: &str,
        filename: &str,
        vid: &str,
        bytes: &[u8],
        peach_asset_id: Option<i64>,
    ) -> PathBuf {
        let dir = self.config.creators().join(person);
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join(filename);
        fs::write(&file_path, bytes).unwrap();
        let stat = fs::metadata(&file_path).unwrap();
        let path_str = file_path.to_string_lossy().to_string();

        let faces = Connection::open(self.config.base.join("faces.db")).unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                params![vid, path_str, filename, dir.to_string_lossy().to_string()],
            )
            .unwrap();

        if let Some(aid) = peach_asset_id {
            let peach = Connection::open(&self.config.ledger).unwrap();
            let win_path = metadata::win(&self.config, &path_str);
            peach
                .execute(
                    "INSERT INTO asset(id,location,path,name,medium,size) VALUES(?,'local',?,?,'video',?)",
                    params![aid, win_path, filename, stat.len() as i64],
                )
                .unwrap();
        }
        file_path
    }

    fn add_jav_review_video(
        &self,
        rel_dir: &str,
        filename: &str,
        vid: &str,
        bytes: &[u8],
        code: &str,
        unknown_group: &str,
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
        let data = json!({
            "kind": "none",
            "suggested": Value::Null,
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
                "pipeline": "paddleocr-test-v5",
                "candidates": [{"text": "IPPA", "score": 0.99}],
                "jav": {
                    "detected": true,
                    "code": code,
                    "subtitle_hint": "",
                    "markers": ["IPPA"],
                    "sources": ["intro_ocr", "watermark"]
                }
            },
            "face": {
                "version": "v1",
                "reference_version": "r1",
                "matches": [],
                "thumbs": [],
                "unknown_group": unknown_group
            },
            "folder": [],
            "text_candidates": [],
            "candidates": []
        });
        proc_conn
            .execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,data,auto_opt_out)
                 VALUES(?,?,?,?,?,'review','text','batch-1',1000.0,1000.0,0,0,?,0)",
                params![vid, path_str, filename, size, mtime_ns, serde_json::to_string(&data).unwrap()],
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

    fn add_review_watermark_video(
        &self,
        rel_dir: &str,
        filename: &str,
        vid: &str,
        bytes: &[u8],
        handle_token: &str,
        peach_asset_id: Option<i64>,
    ) -> (PathBuf, Value) {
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
        let wm_key = format!(
            "{:x}",
            Sha256::digest(format!("OnlyFans\0{handle_token}").as_bytes())
        );
        let wm_text = format!("OnlyFans.com/{handle_token}");
        let candidate = json!({
            "key": wm_key,
            "kind": "account",
            "platform": "OnlyFans",
            "text": wm_text,
            "token": handle_token,
            "frames": 6,
            "score": 0.99
        });
        let data = json!({
            "kind": "suggested",
            "suggested": handle_token,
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
                "candidates": [candidate.clone()]
            },
            "face": {
                "version": "v1",
                "reference_version": "r1",
                "matches": [],
                "thumbs": []
            },
            "folder": [],
            "text_candidates": [{
                "name": handle_token,
                "source": "watermark",
                "confirmed": false,
                "key": wm_key,
                "detail": wm_text
            }],
            "candidates": [{
                "name": handle_token,
                "source": "watermark",
                "confirmed": false,
                "key": wm_key,
                "detail": wm_text
            }]
        });
        proc_conn
            .execute(
                "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,manual,deferred,data,auto_opt_out)
                 VALUES(?,?,?,?,?,'review','face','batch-1',1000.0,1000.0,0,0,?,0)",
                params![vid, path_str, filename, size, mtime_ns, serde_json::to_string(&data).unwrap()],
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
        (
            file_path,
            json!({
                "vid": vid,
                "path": path_str,
                "size": stat.len(),
                "mtime_ns": mtime_ns,
                "key": wm_key,
                "candidate": candidate
            }),
        )
    }

    fn set_fault(&self, fault: Value) {
        fs::write(
            self.root.join("rust-fault.json"),
            serde_json::to_string(&fault).unwrap(),
        )
        .unwrap();
    }

    fn clear_fault(&self) {
        let _ = fs::remove_file(self.root.join("rust-fault.json"));
        let _ = fs::remove_file(self.root.join("rust-fault-reached.json"));
    }

    fn wait_fault_reached(&self, timeout: Duration) {
        let reached = self.root.join("rust-fault-reached.json");
        let start = Instant::now();
        while !reached.exists() {
            assert!(
                start.elapsed() < timeout,
                "timed out waiting for fault checkpoint {}",
                reached.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ZeroCollisionFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct LiveServer {
    addr: SocketAddr,
    child: Child,
}

impl LiveServer {
    fn start(fx: &ZeroCollisionFixture, with_fixture_faults: bool) -> Self {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let bin = env!("CARGO_BIN_EXE_face-file-operations");
        let mut cmd = Command::new(bin);
        cmd.env("FACES_BASE", &fx.config.base)
            .env("MEDIA2_ROOT", &fx.config.media)
            .env("PEACH_LEDGER_PATH", &fx.config.ledger)
            .env("FILE_OPERATIONS_BIND", addr.to_string())
            .env("AUTO_ARCHIVE_DEBOUNCE_MS", "5000")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if with_fixture_faults {
            cmd.env("FILE_OPERATIONS_FIXTURE_ROOT", &fx.root);
        } else {
            cmd.env_remove("FILE_OPERATIONS_FIXTURE_ROOT");
        }
        let child = cmd.spawn().expect("spawn face-file-operations binary");
        let server = Self { addr, child };
        server.wait_ready(Duration::from_secs(10));
        server
    }

    fn wait_ready(&self, timeout: Duration) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Ok((status, _)) = try_http_json(self.addr, "GET", "/health", None)
                && status == 200
            {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("face-file-operations server at {} did not become healthy", self.addr);
    }

    fn get(&self, path: &str) -> (u16, Value) {
        http_json(self.addr, "GET", path, None)
    }

    fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        http_json(self.addr, "POST", path, Some(body))
    }

    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < timeout, "timed out waiting for server exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn try_http_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> std::io::Result<(u16, Value)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let payload = body.map(|b| serde_json::to_vec(b).unwrap()).unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !payload.is_empty() {
        stream.write_all(&payload)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed HTTP"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body_bytes = &raw[split + 4..];
    let decoded = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body_bytes)
    } else {
        body_bytes.to_vec()
    };
    let parsed = if decoded.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&decoded).unwrap_or_else(|e| {
            panic!(
                "invalid JSON response ({status}) from {method} {path}: {e}; raw={}",
                String::from_utf8_lossy(&decoded)
            )
        })
    };
    Ok((status, parsed))
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let len_hex = std::str::from_utf8(&input[..pos])
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .trim();
        let len = usize::from_str_radix(len_hex, 16).unwrap_or(0);
        input = &input[pos + 2..];
        if len == 0 {
            break;
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len + 2..];
    }
    out
}

fn http_json(addr: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    try_http_json(addr, method, path, body)
        .unwrap_or_else(|e| panic!("HTTP {method} {path} failed: {e}"))
}

fn review_page_row_by_vid(
    server: &LiveServer,
    view: Option<&str>,
    group: Option<&str>,
    vid: &str,
) -> (String, Value) {
    let mut body = json!({});
    if group.is_none() && view.is_none() {
        body["vid"] = json!(vid);
    }
    if let Some(v) = view {
        body["view"] = json!(v);
    }
    if let Some(g) = group {
        body["group"] = json!(g);
    }
    let (status, page) = server.post("/v1/archive", &json!({"command": "review-page", "body": body}));
    assert_eq!(status, 200, "review-page failed: {page}");
    let session = page["session"].as_str().unwrap().to_owned();
    let row = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["vid"] == vid)
        .unwrap_or_else(|| panic!("missing vid {vid} in review-page rows: {page}"))
        .clone();
    (session, row)
}

fn peach_handoff_envelope(
    mode: &str,
    op_id: &str,
    session: &str,
    tasks: &[&Value],
    code_items: Value,
    version: Option<String>,
    wait_ms: Option<u64>,
) -> Value {
    let vids: Vec<String> = tasks.iter().map(|t| t["vid"].as_str().unwrap().to_owned()).collect();
    let tokens: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| (t["vid"].as_str().unwrap().to_owned(), t["review_token"].clone()))
        .collect();
    let fps: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| {
            (
                t["vid"].as_str().unwrap().to_owned(),
                json!({"path": t["path"], "size": t["size"], "mtime_ns": t["mtime_ns"]}),
            )
        })
        .collect();
    let mut env = json!({
        "mode": mode,
        "request": {
            "id": op_id,
            "action": "review-peach-handoff",
            "person": "",
            "files": [],
            "filename": "",
            "payload": {
                "vids": vids,
                "review_session": session,
                "review_tokens": tokens,
                "review_group": {"key": "face:grp", "deferred": false},
                "fingerprints": fps,
                "target_folder": "Telegram-未整理",
                "items": code_items
            }
        }
    });
    if let Some(v) = version {
        env["version"] = json!(v);
    }
    if let Some(ms) = wait_ms {
        env["wait_ms"] = json!(ms);
    }
    env
}

fn review_delete_envelope(
    mode: &str,
    op_id: &str,
    session: &str,
    tasks: &[&Value],
    version: Option<String>,
    wait_ms: Option<u64>,
) -> Value {
    let vids: Vec<String> = tasks.iter().map(|t| t["vid"].as_str().unwrap().to_owned()).collect();
    let tokens: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| (t["vid"].as_str().unwrap().to_owned(), t["review_token"].clone()))
        .collect();
    let fps: serde_json::Map<String, Value> = tasks
        .iter()
        .map(|t| {
            (
                t["vid"].as_str().unwrap().to_owned(),
                json!({"path": t["path"], "size": t["size"], "mtime_ns": t["mtime_ns"]}),
            )
        })
        .collect();
    let mut env = json!({
        "mode": mode,
        "request": {
            "id": op_id,
            "action": "review-delete",
            "person": "",
            "files": [],
            "filename": "",
            "payload": {
                "vids": vids,
                "review_session": session,
                "review_tokens": tokens,
                "review_group": {"key": "face:grp", "deferred": false},
                "fingerprints": fps
            }
        }
    });
    if let Some(v) = version {
        env["version"] = json!(v);
    }
    if let Some(ms) = wait_ms {
        env["wait_ms"] = json!(ms);
    }
    env
}

#[test]
fn scenario_1_concurrent_peach_handoff_and_queue_confirm_zero_false_conflicts() {
    let fx = ZeroCollisionFixture::new("sc1");
    let mut qc_info = Vec::new();
    for i in 0..20 {
        let vid_jav = format!("vid-jav-{i}");
        let code = format!("MIKR-{:03}", i + 1);
        fx.add_jav_review_video(
            "My Telegram/From-Tg",
            &format!("jav-{i}.mp4"),
            &vid_jav,
            format!("jav-bytes-{i}").as_bytes(),
            &code,
            &format!("grp-jav-{i}"),
            Some(100 + i as i64),
        );
        let vid_qc = format!("vid-qc-{i}");
        let (_, meta) = fx.add_review_watermark_video(
            "My Telegram/From-Tg",
            &format!("qc-{i}.mp4"),
            &vid_qc,
            format!("qc-bytes-{i}").as_bytes(),
            "Alice",
            Some(200 + i as i64),
        );
        qc_info.push((vid_jav, code, vid_qc, meta));
    }

    let server = LiveServer::start(&fx, false);
    for (i, (vid_jav, code, vid_qc, meta)) in qc_info.into_iter().enumerate() {
        let (session, jav_row) = review_page_row_by_vid(
            &server,
            Some("jav"),
            Some(&format!("face:grp-jav-{i}")),
            &vid_jav,
        );
        let op_peach = uuid::Uuid::new_v4().to_string();
        let preview_env = peach_handoff_envelope(
            "preview",
            &op_peach,
            &session,
            &[&jav_row],
            json!({&vid_jav: {"code": code, "suffix": ""}}),
            None,
            None,
        );
        let (ps, plan) = server.post("/v1/person-files", &preview_env);
        assert_eq!(ps, 200, "iter {i} peach preview failed: {plan}");
        let version = plan["version"].as_str().unwrap().to_owned();

        // Concurrently confirm an unrelated video into integration-queue.json while peach preview is open.
        let op_qc = uuid::Uuid::new_v4().to_string();
        let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, &vid_qc);
        let (qcs, qc_res) = server.post(
            "/v1/archive",
            &json!({
                "command": "queue-confirm",
                "body": {
                    "operation_id": op_qc,
                    "review_session": qc_session,
                    "review_tokens": {&vid_qc: qc_row["review_token"]},
                    "vids": [&vid_qc],
                    "creator": "Alice",
                    "source": "review",
                    "fingerprints": {
                        &vid_qc: {
                            "path": meta["path"],
                            "size": meta["size"],
                            "mtime_ns": meta["mtime_ns"]
                        }
                    }
                }
            }),
        );
        assert_eq!(qcs, 200, "iter {i} queue-confirm failed: {qc_res}");

        let apply_env = peach_handoff_envelope(
            "apply",
            &op_peach,
            &session,
            &[&jav_row],
            json!({&vid_jav: {"code": code, "suffix": ""}}),
            Some(version),
            None,
        );
        let (as_, apply_res) = server.post("/v1/person-files", &apply_env);
        assert_eq!(
            as_, 200,
            "iter {i}: expected 0 false 409 conflicts on concurrent peach handoff + queue-confirm, got {as_}: {apply_res}"
        );
    }
}

#[test]
fn scenario_2_concurrent_review_delete_and_auto_archive_preserve_both_deltas() {
    let fx = ZeroCollisionFixture::new("sc2");
    fx.add_jav_review_video(
        "My Telegram/From-Tg",
        "del.mp4",
        "vid-del",
        b"delete-bytes",
        "SSIS-001",
        "grp-del",
        Some(301),
    );
    let (_, auto_meta) = fx.add_review_watermark_video(
        "inbox",
        "auto.mp4",
        "vid-auto",
        b"auto-bytes",
        "Alice",
        Some(302),
    );
    // Add explicit watermark mapping so auto-watermark-preview marks vid-auto eligible.
    fs::write(
        fx.config.base.join("watermarks/mappings.json"),
        serde_json::to_string_pretty(&json!({
            auto_meta["key"].as_str().unwrap(): {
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

    let server = LiveServer::start(&fx, false);
    let (session, del_row) = review_page_row_by_vid(&server, Some("jav"), None, "vid-del");
    let op_del = uuid::Uuid::new_v4().to_string();
    let (ps, del_plan) = server.post(
        "/v1/person-files",
        &review_delete_envelope("preview", &op_del, &session, &[&del_row], None, None),
    );
    assert_eq!(ps, 200, "delete preview failed: {del_plan}");
    let del_ver = del_plan["version"].as_str().unwrap().to_owned();
    let del_dst = del_plan["files"][0]["dst"].as_str().unwrap().to_owned();

    // Run auto-watermark-apply on vid-auto while review-delete(vid-del) preview is open.
    let (aws, aw_prev) = server.post(
        "/v1/archive",
        &json!({"command": "auto-watermark-preview", "body": {}}),
    );
    assert_eq!(aws, 200, "auto-watermark-preview failed: {aw_prev}");
    let op_auto = uuid::Uuid::new_v4().to_string();
    let (aas, aa_res) = server.post(
        "/v1/archive",
        &json!({
            "command": "auto-watermark-apply",
            "body": {
                "operation_id": op_auto,
                "version": aw_prev["version"],
                "items": [{
                    "vid": "vid-auto",
                    "person": "Alice",
                    "path": auto_meta["path"],
                    "size": auto_meta["size"],
                    "mtime_ns": auto_meta["mtime_ns"]
                }]
            }
        }),
    );
    assert_eq!(aas, 200, "auto-watermark-apply failed: {aa_res}");
    assert_eq!(aa_res["archived"], 1);

    let (ds, del_res) = server.post(
        "/v1/person-files",
        &review_delete_envelope(
            "apply",
            &op_del,
            &session,
            &[&del_row],
            Some(del_ver),
            None,
        ),
    );
    assert_eq!(
        ds, 200,
        "review-delete after concurrent auto-archive must succeed without false 409: {del_res}"
    );

    let origins: Value = serde_json::from_str(
        &fs::read_to_string(fx.config.base.join("staging-origins.json")).unwrap(),
    )
    .unwrap();
    assert!(
        origins.get(&del_dst).is_some(),
        "staging-origins.json must contain {del_dst}: {origins}"
    );
    let history: Value = serde_json::from_str(
        &fs::read_to_string(fx.config.base.join("archive-history.json")).unwrap(),
    )
    .unwrap();
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["vid"] == "vid-auto"),
        "archive-history.json must contain vid-auto: {history}"
    );
}

#[test]
fn scenario_3_concurrent_disjoint_peach_handoff_groups() {
    let fx = ZeroCollisionFixture::new("sc3");
    for (vid, code, grp) in [
        ("vid-g1-a", "IPZZ-001", "grp-1"),
        ("vid-g1-b", "IPZZ-002", "grp-1"),
        ("vid-g2-a", "MIDV-001", "grp-2"),
        ("vid-g2-b", "MIDV-002", "grp-2"),
    ] {
        fx.add_jav_review_video(
            "My Telegram/From-Tg",
            &format!("{vid}.mp4"),
            vid,
            format!("bytes-{vid}").as_bytes(),
            code,
            grp,
            None,
        );
    }

    let server = LiveServer::start(&fx, false);
    let (s1, r1a) = review_page_row_by_vid(&server, Some("jav"), Some("face:grp-1"), "vid-g1-a");
    let (_, r1b) = review_page_row_by_vid(&server, Some("jav"), Some("face:grp-1"), "vid-g1-b");
    let (s2, r2a) = review_page_row_by_vid(&server, Some("jav"), Some("face:grp-2"), "vid-g2-a");
    let (_, r2b) = review_page_row_by_vid(&server, Some("jav"), Some("face:grp-2"), "vid-g2-b");

    let op1 = uuid::Uuid::new_v4().to_string();
    let op2 = uuid::Uuid::new_v4().to_string();
    let items1 = json!({"vid-g1-a": {"code": "IPZZ-001"}, "vid-g1-b": {"code": "IPZZ-002"}});
    let items2 = json!({"vid-g2-a": {"code": "MIDV-001"}, "vid-g2-b": {"code": "MIDV-002"}});

    let (p1s, p1) = server.post(
        "/v1/person-files",
        &peach_handoff_envelope("preview", &op1, &s1, &[&r1a, &r1b], items1.clone(), None, None),
    );
    assert_eq!(p1s, 200, "G1 preview failed: {p1}");
    let (p2s, p2) = server.post(
        "/v1/person-files",
        &peach_handoff_envelope("preview", &op2, &s2, &[&r2a, &r2b], items2.clone(), None, None),
    );
    assert_eq!(p2s, 200, "G2 preview failed: {p2}");

    let addr = server.addr;
    let v1 = p1["version"].as_str().unwrap().to_owned();
    let v2 = p2["version"].as_str().unwrap().to_owned();
    let t1 = thread::spawn(move || {
        http_json(
            addr,
            "POST",
            "/v1/person-files",
            Some(&peach_handoff_envelope("apply", &op1, &s1, &[&r1a, &r1b], items1, Some(v1), None)),
        )
    });
    let t2 = thread::spawn(move || {
        http_json(
            addr,
            "POST",
            "/v1/person-files",
            Some(&peach_handoff_envelope("apply", &op2, &s2, &[&r2a, &r2b], items2, Some(v2), None)),
        )
    });
    let (a1s, a1) = t1.join().unwrap();
    let (a2s, a2) = t2.join().unwrap();
    assert_eq!(a1s, 200, "G1 apply failed: {a1}");
    assert_eq!(a2s, 200, "G2 apply failed: {a2}");

    for code in ["IPZZ-001", "IPZZ-002", "MIDV-001", "MIDV-002"] {
        assert!(
            fx.config
                .jav()
                .join(format!("Telegram-未整理/{code}.mp4"))
                .is_file(),
            "missing handed-off file for {code}"
        );
    }
}

#[test]
fn scenario_4_person_merge_preview_vs_unrelated_and_related_queue_confirm() {
    let fx = ZeroCollisionFixture::new("sc4");
    fx.add_peach_creator(4, "Dave");
    fx.add_peach_creator(5, "Eve");
    fx.add_person_video("Alice", "a1.mp4", "vid-a1", b"alice-1", Some(401));
    fx.add_person_video("Bob", "b1.mp4", "vid-b1", b"bob-1", Some(402));
    fx.add_person_video("Dave", "d1.mp4", "vid-d1", b"dave-1", Some(403));
    fx.add_person_video("Eve", "e1.mp4", "vid-e1", b"eve-1", Some(404));

    let (_, other_meta) = fx.add_review_watermark_video(
        "inbox",
        "other.mp4",
        "vid-other",
        b"other-bytes",
        "Carol",
        Some(405),
    );
    let (_, wm_meta) = fx.add_review_watermark_video(
        "inbox",
        "wm-only.mp4",
        "vid-wm",
        b"wm-bytes",
        "Carol",
        Some(406),
    );
    let (_, new_dave_meta) = fx.add_review_watermark_video(
        "inbox",
        "for-dave.mp4",
        "vid-for-dave",
        b"for-dave-bytes",
        "Dave",
        Some(407),
    );

    let server = LiveServer::start(&fx, false);

    // Part A: merge(Alice -> Bob) preview held open while unrelated queue-confirm(Carol) and watermark-set commit.
    let op_merge_ok = uuid::Uuid::new_v4().to_string();
    let merge_req_ok = json!({
        "id": op_merge_ok,
        "action": "merge-person",
        "person": "Alice",
        "files": [],
        "filename": "",
        "target_person": "Bob"
    });
    let (ps, plan_ok) = server.post(
        "/v1/person-files",
        &json!({"mode": "preview", "request": merge_req_ok}),
    );
    assert_eq!(ps, 200, "merge(Alice -> Bob) preview failed: {plan_ok}");
    let ver_ok = plan_ok["version"].as_str().unwrap().to_owned();
    {
        let db = Connection::open(&fx.config.state_db()).unwrap();
        let ops_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM operations WHERE id=?",
                [&op_merge_ok],
                |r| r.get(0),
            )
            .unwrap();
        let prev_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM previews WHERE id=?",
                [&op_merge_ok],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ops_count, 0, "preview must not insert into operations");
        assert_eq!(prev_count, 1, "preview must store record in previews table");
    }

    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-other");
    let (qcs, qcr) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-other": qc_row["review_token"]},
                "vids": ["vid-other"],
                "creator": "Carol",
                "source": "review",
                "fingerprints": {
                    "vid-other": {
                        "path": other_meta["path"],
                        "size": other_meta["size"],
                        "mtime_ns": other_meta["mtime_ns"]
                    }
                }
            }
        }),
    );
    assert_eq!(qcs, 200, "unrelated queue-confirm failed: {qcr}");

    let (wms, wmr) = server.post(
        "/v1/metadata",
        &json!({
            "command": "watermark-set",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "key": wm_meta["key"],
                "kind": "source",
                "evidence_vid": "vid-wm",
                "candidate": wm_meta["candidate"]
            }
        }),
    );
    assert_eq!(wms, 200, "unrelated watermark-set failed: {wmr}");

    let (as_ok, merge_res_ok) = server.post(
        "/v1/person-files",
        &json!({"mode": "apply", "request": merge_req_ok, "version": ver_ok}),
    );
    assert_eq!(
        as_ok, 200,
        "merge(Alice -> Bob) must succeed after unrelated queue-confirm + watermark-set: {merge_res_ok}"
    );

    // Part B: merge(Dave -> Eve) preview held open while queue-confirm(vid-for-dave -> Dave) commits -> true conflict 409!
    let op_merge_conflict = uuid::Uuid::new_v4().to_string();
    let merge_req_conflict = json!({
        "id": op_merge_conflict,
        "action": "merge-person",
        "person": "Dave",
        "files": [],
        "filename": "",
        "target_person": "Eve"
    });
    let (ps2, plan_conflict) = server.post(
        "/v1/person-files",
        &json!({"mode": "preview", "request": merge_req_conflict}),
    );
    assert_eq!(ps2, 200, "merge(Dave -> Eve) preview failed: {plan_conflict}");
    let ver_conflict = plan_conflict["version"].as_str().unwrap().to_owned();

    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-for-dave");
    let (qcs2, qcr2) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-for-dave": qc_row["review_token"]},
                "vids": ["vid-for-dave"],
                "creator": "Dave",
                "source": "review",
                "fingerprints": {
                    "vid-for-dave": {
                        "path": new_dave_meta["path"],
                        "size": new_dave_meta["size"],
                        "mtime_ns": new_dave_meta["mtime_ns"]
                    }
                }
            }
        }),
    );
    assert_eq!(qcs2, 200, "Dave queue-confirm failed: {qcr2}");

    let (as_conflict, res_conflict) = server.post(
        "/v1/person-files",
        &json!({"mode": "apply", "request": merge_req_conflict, "version": ver_conflict}),
    );
    assert_eq!(
        as_conflict, 409,
        "merge(Dave -> Eve) must reject with 409 true conflict after queue-confirm(-> Dave): {res_conflict}"
    );
    assert_eq!(
        res_conflict["code"], "person_references_changed",
        "unexpected conflict code: {res_conflict}"
    );
}

#[test]
fn scenario_5_archive_preview_apply_while_unrelated_queue_confirm_commits() {
    let fx = ZeroCollisionFixture::new("sc5");
    let (_, m5) = fx.add_review_watermark_video("inbox", "v5.mp4", "vid-v5", b"bytes-v5", "Alice", Some(501));
    let (_, m6) = fx.add_review_watermark_video("inbox", "v6.mp4", "vid-v6", b"bytes-v6", "Bob", Some(502));

    let server = LiveServer::start(&fx, false);
    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-v5");
    let (s5, r5) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-v5": qc_row["review_token"]},
                "vids": ["vid-v5"],
                "creator": "Alice",
                "source": "review",
                "fingerprints": {"vid-v5": {"path": m5["path"], "size": m5["size"], "mtime_ns": m5["mtime_ns"]}}
            }
        }),
    );
    assert_eq!(s5, 200, "queue-confirm V5 failed: {r5}");

    let (ps, arch_prev) = server.post("/v1/archive", &json!({"command": "archive-preview", "body": {}}));
    assert_eq!(ps, 200, "archive-preview failed: {arch_prev}");
    let arch_ver = arch_prev["version"].as_str().unwrap().to_owned();

    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-v6");
    let (s6, r6) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-v6": qc_row["review_token"]},
                "vids": ["vid-v6"],
                "creator": "Bob",
                "source": "review",
                "fingerprints": {"vid-v6": {"path": m6["path"], "size": m6["size"], "mtime_ns": m6["mtime_ns"]}}
            }
        }),
    );
    assert_eq!(s6, 200, "queue-confirm V6 failed: {r6}");

    let (aas, arch_res) = server.post(
        "/v1/archive",
        &json!({
            "command": "archive-apply",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "version": arch_ver,
                "vids": ["vid-v5"]
            }
        }),
    );
    assert_eq!(
        aas, 200,
        "archive-apply([vid-v5]) must succeed when unrelated vid-v6 confirmed concurrently: {arch_res}"
    );
    assert!(fx.config.creators().join("Alice/v5.mp4").is_file());
    let queue: Value = serde_json::from_str(
        &fs::read_to_string(fx.config.base.join("integration-queue.json")).unwrap(),
    )
    .unwrap();
    let q_arr = queue.as_array().unwrap();
    assert_eq!(q_arr.len(), 1);
    assert_eq!(q_arr[0]["vid"], "vid-v6");
}

#[test]
fn scenario_6_same_target_race_post_202_persists_terminal_rejected_error() {
    let fx = ZeroCollisionFixture::new("sc6");
    fx.add_jav_review_video(
        "My Telegram/From-Tg",
        "race.mp4",
        "vid-race-1",
        b"race-video-bytes",
        "IPPA-001",
        "grp-race",
        Some(601),
    );

    let server = LiveServer::start(&fx, true);
    let (session, row) = review_page_row_by_vid(&server, Some("jav"), None, "vid-race-1");

    let op1 = uuid::Uuid::new_v4().to_string();
    let op2 = uuid::Uuid::new_v4().to_string();

    let (p1s, p1) = server.post(
        "/v1/person-files",
        &review_delete_envelope("preview", &op1, &session, &[&row], None, None),
    );
    assert_eq!(p1s, 200, "Op1 preview failed: {p1}");
    let v1 = p1["version"].as_str().unwrap().to_owned();

    let (p2s, p2) = server.post(
        "/v1/person-files",
        &peach_handoff_envelope(
            "preview",
            &op2,
            &session,
            &[&row],
            json!({"vid-race-1": {"code": "IPPA-001"}}),
            None,
            None,
        ),
    );
    assert_eq!(p2s, 200, "Op2 preview failed: {p2}");
    let v2 = p2["version"].as_str().unwrap().to_owned();

    fx.set_fault(json!({"phase": "admitted", "mode": "pause", "milliseconds": 600}));

    let addr = server.addr;
    let op1_apply = op1.clone();
    let row_clone = row.clone();
    let sess_clone = session.clone();
    let t1 = thread::spawn(move || {
        http_json(
            addr,
            "POST",
            "/v1/person-files",
            Some(&review_delete_envelope("apply", &op1_apply, &sess_clone, &[&row_clone], Some(v1), None)),
        )
    });

    fx.wait_fault_reached(Duration::from_secs(5));
    fx.clear_fault();

    let (s2, res2) = server.post(
        "/v1/person-files",
        &peach_handoff_envelope(
            "apply",
            &op2,
            &session,
            &[&row],
            json!({"vid-race-1": {"code": "IPPA-001"}}),
            Some(v2),
            Some(10),
        ),
    );
    assert_eq!(s2, 202, "Op2 must return HTTP 202 when queued behind Op1: {res2}");

    let (s1, res1) = t1.join().unwrap();
    assert_eq!(s1, 200, "Op1 must succeed: {res1}");
    assert_eq!(res1["ok"], true);

    let (st1s, st1) = server.get(&format!("/v1/person-files?id={op1}"));
    assert_eq!(st1s, 200);
    assert_eq!(st1["status"], "complete");

    let start = Instant::now();
    let mut final_st2 = Value::Null;
    while start.elapsed() < Duration::from_secs(5) {
        let (st2s, st2) = server.get(&format!("/v1/person-files?id={op2}"));
        assert_eq!(st2s, 200, "status poll failed: {st2}");
        let s = st2["status"].as_str().unwrap_or("");
        if s != "queued" && s != "running" {
            final_st2 = st2;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(
        final_st2["status"], "rejected",
        "Op2 must persist terminal status='rejected' (never stuck at not_started): {final_st2}"
    );
    assert_eq!(final_st2["io_state"], "idle");
    assert!(
        final_st2["error"].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty error on Op2 status: {final_st2}"
    );
    let op_err = &final_st2["operation_error"];
    assert_eq!(op_err["http_status"], 409, "expected 409 operation_error: {final_st2}");
    assert!(op_err["code"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(op_err["message"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(op_err["retryable"], false);

    let ops_db = Connection::open(fx.config.state_db()).unwrap();
    let (db_status, db_err, db_detail): (String, Option<String>, Option<String>) = ops_db
        .query_row(
            "SELECT status, error, error_detail FROM operations WHERE id=?",
            [&op2],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(db_status, "rejected");
    assert!(db_err.is_some());
    assert!(db_detail.is_some());
}

#[test]
fn scenario_7_archive_and_auto_archive_post_202_pre_admission_failure_returns_terminal_rejected() {
    let fx = ZeroCollisionFixture::new("sc7");
    let (_, meta_a) = fx.add_review_watermark_video("inbox", "arch-race.mp4", "vid-a", b"bytes-a", "Alice", Some(701));
    let (src_b, meta_b) = fx.add_review_watermark_video("inbox", "auto-race.mp4", "vid-b", b"bytes-b", "Alice", Some(702));
    fs::write(
        fx.config.base.join("watermarks/mappings.json"),
        serde_json::to_string_pretty(&json!({
            meta_b["key"].as_str().unwrap(): {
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

    let server = LiveServer::start(&fx, true);

    // 7A: archive-apply fails before engine.preview completes after HTTP 202.
    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-a");
    let (qcs, qcr) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-a": qc_row["review_token"]},
                "vids": ["vid-a"],
                "creator": "Alice",
                "source": "review",
                "fingerprints": {"vid-a": {"path": meta_a["path"], "size": meta_a["size"], "mtime_ns": meta_a["mtime_ns"]}}
            }
        }),
    );
    assert_eq!(qcs, 200, "queue-confirm vid-a failed: {qcr}");
    let (aps, ap) = server.post("/v1/archive", &json!({"command": "archive-preview", "body": {}}));
    assert_eq!(aps, 200, "archive-preview failed: {ap}");
    let arch_ver = ap["version"].as_str().unwrap().to_owned();

    let op1 = uuid::Uuid::new_v4().to_string();
    let op2 = uuid::Uuid::new_v4().to_string();
    fx.set_fault(json!({"phase": "admitted", "mode": "pause", "milliseconds": 600}));

    let addr = server.addr;
    let op1_c = op1.clone();
    let ver_c = arch_ver.clone();
    let t1 = thread::spawn(move || {
        http_json(
            addr,
            "POST",
            "/v1/archive",
            Some(&json!({
                "command": "archive-apply",
                "body": {"operation_id": op1_c, "version": ver_c, "vids": ["vid-a"]}
            })),
        )
    });

    fx.wait_fault_reached(Duration::from_secs(5));
    fx.clear_fault();

    let (s2, r2) = server.post(
        "/v1/archive",
        &json!({
            "command": "archive-apply",
            "wait_ms": 10,
            "body": {"operation_id": op2, "version": arch_ver, "vids": ["vid-a"]}
        }),
    );
    assert_eq!(s2, 202, "archive-apply Op2 must return HTTP 202: {r2}");
    assert_eq!(r2["id"], op2);

    let (s1, r1) = t1.join().unwrap();
    assert_eq!(s1, 200, "archive-apply Op1 must succeed: {r1}");

    let start = Instant::now();
    let mut final_prog_a = Value::Null;
    while start.elapsed() < Duration::from_secs(5) {
        let (ps, prog) = server.get(&format!("/v1/archive?id={op2}"));
        assert_eq!(ps, 200, "archive progress failed: {prog}");
        assert!(
            !prog["job"].is_null(),
            "archive progress must never return job:null for durable queued/rejected op2: {prog}"
        );
        let st = prog["job"]["status"].as_str().unwrap_or("");
        if st != "queued" && st != "running" {
            final_prog_a = prog;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        final_prog_a["job"]["status"], "rejected",
        "7A archive-apply Op2 must settle as terminal status='rejected': {final_prog_a}"
    );
    assert!(
        final_prog_a["job"]["error"].as_str().is_some_and(|s| !s.is_empty()),
        "7A must include error message: {final_prog_a}"
    );
    assert_eq!(final_prog_a["error"]["http_status"], 409, "7A structured error: {final_prog_a}");

    // 7B: auto-watermark-apply fails after engine.preview and before store.admit after HTTP 202.
    let (aws, awp) = server.post("/v1/archive", &json!({"command": "auto-watermark-preview", "body": {}}));
    assert_eq!(aws, 200, "auto-watermark-preview failed: {awp}");
    let op_auto = uuid::Uuid::new_v4().to_string();
    fx.set_fault(json!({"phase": "gate_acquired", "mode": "pause", "milliseconds": 500}));

    let (s_auto, r_auto) = server.post(
        "/v1/archive",
        &json!({
            "command": "auto-watermark-apply",
            "wait_ms": 10,
            "body": {
                "operation_id": op_auto,
                "version": awp["version"],
                "items": [{
                    "vid": "vid-b",
                    "person": "Alice",
                    "path": meta_b["path"],
                    "size": meta_b["size"],
                    "mtime_ns": meta_b["mtime_ns"]
                }]
            }
        }),
    );
    assert_eq!(s_auto, 202, "auto-watermark-apply must return HTTP 202: {r_auto}");
    assert_eq!(r_auto["id"], op_auto);

    fx.wait_fault_reached(Duration::from_secs(5));
    // Simulate concurrent same-target delete between preview/gate_acquired and revalidate/admit.
    fs::remove_file(&src_b).unwrap();
    fx.clear_fault();

    let start_b = Instant::now();
    let mut final_prog_b = Value::Null;
    while start_b.elapsed() < Duration::from_secs(5) {
        let (ps, prog) = server.get(&format!("/v1/archive?id={op_auto}"));
        assert_eq!(ps, 200, "auto-archive progress failed: {prog}");
        assert!(!prog["job"].is_null(), "7B progress must not return job:null: {prog}");
        let st = prog["job"]["status"].as_str().unwrap_or("");
        if st != "queued" && st != "running" {
            final_prog_b = prog;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        final_prog_b["job"]["status"], "rejected",
        "7B auto-archive must settle as terminal status='rejected' (never infinite running): {final_prog_b}"
    );
    assert!(
        final_prog_b["job"]["error"].as_str().is_some_and(|s| !s.is_empty()),
        "7B must include error message: {final_prog_b}"
    );
    assert!(
        final_prog_b["error"]["http_status"].as_u64().is_some(),
        "7B must include structured error payload: {final_prog_b}"
    );
}

#[test]
fn scenario_8_row_size_budget_under_5mb_report_and_archive_history() {
    let fx = ZeroCollisionFixture::new("sc8");
    // Seed ~5 MB report.json and ~5 MB archive-history.json.
    let pad = "x".repeat(512);
    let mut identities = Vec::new();
    for i in 0..8500 {
        identities.push(json!({"name": format!("Person-{i}"), "tpl_faces": 1, "pad": pad, "vids": []}));
    }
    fs::write(
        fx.config.base.join("report.json"),
        serde_json::to_string(&json!({"stats": {}, "identities": identities})).unwrap(),
    )
    .unwrap();
    let mut hist = Vec::new();
    for i in 0..8500 {
        hist.push(json!({"vid": format!("hist-vid-{i}"), "creator": "Alice", "undone": false, "pad": pad}));
    }
    fs::write(
        fx.config.base.join("archive-history.json"),
        serde_json::to_string(&hist).unwrap(),
    )
    .unwrap();

    fx.add_jav_review_video(
        "My Telegram/From-Tg",
        "budget.mp4",
        "vid-budget",
        b"budget-bytes",
        "MIKR-999",
        "grp-budget",
        Some(801),
    );

    let server = LiveServer::start(&fx, true);
    let (session, row) = review_page_row_by_vid(&server, Some("jav"), None, "vid-budget");
    let op_id = uuid::Uuid::new_v4().to_string();
    let (ps, plan) = server.post(
        "/v1/person-files",
        &review_delete_envelope("preview", &op_id, &session, &[&row], None, None),
    );
    assert_eq!(ps, 200, "preview failed: {plan}");
    let version = plan["version"].as_str().unwrap().to_owned();

    fx.set_fault(json!({"phase": "admitted", "mode": "pause", "milliseconds": 600}));
    let addr = server.addr;
    let op_c = op_id.clone();
    let t = thread::spawn(move || {
        http_json(
            addr,
            "POST",
            "/v1/person-files",
            Some(&review_delete_envelope("apply", &op_c, &session, &[&row], Some(version), None)),
        )
    });
    fx.wait_fault_reached(Duration::from_secs(30));
    let db = Connection::open(fx.config.state_db()).unwrap();
    let admitted_bytes: i64 = db
        .query_row(
            "SELECT LENGTH(plan) + LENGTH(COALESCE(evidence, '')) FROM operations WHERE id=?",
            [&op_id],
            |r| r.get(0),
        )
        .unwrap();
    fx.clear_fault();
    let (as_, res) = t.join().unwrap();
    assert_eq!(as_, 200, "apply failed: {res}");
    let complete_bytes: i64 = db
        .query_row(
            "SELECT LENGTH(plan) + LENGTH(COALESCE(evidence, '')) FROM operations WHERE id=?",
            [&op_id],
            |r| r.get(0),
        )
        .unwrap();
    eprintln!(
        "scenario_8 measured row bytes: admitted={admitted_bytes} complete={complete_bytes}"
    );
    assert!(
        admitted_bytes < 64 * 1024 && complete_bytes < 64 * 1024,
        "operations row exceeded 64 KB budget: admitted={admitted_bytes} complete={complete_bytes}"
    );
}

#[test]
fn scenario_9_crash_recovery_idempotency_preserves_unrelated_concurrent_records() {
    let fx = ZeroCollisionFixture::new("sc9");
    let (_, meta_a) = fx.add_review_watermark_video("inbox", "crash-a.mp4", "vid-crash-a", b"crash-bytes", "Alice", Some(901));
    let mut server = LiveServer::start(&fx, true);

    let (qc_session, qc_row) = review_page_row_by_vid(&server, None, None, "vid-crash-a");
    let (qcs, qcr) = server.post(
        "/v1/archive",
        &json!({
            "command": "queue-confirm",
            "body": {
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "review_session": qc_session,
                "review_tokens": {"vid-crash-a": qc_row["review_token"]},
                "vids": ["vid-crash-a"],
                "creator": "Alice",
                "source": "review",
                "fingerprints": {"vid-crash-a": {"path": meta_a["path"], "size": meta_a["size"], "mtime_ns": meta_a["mtime_ns"]}}
            }
        }),
    );
    assert_eq!(qcs, 200, "queue-confirm failed: {qcr}");
    let (ps, ap) = server.post("/v1/archive", &json!({"command": "archive-preview", "body": {}}));
    assert_eq!(ps, 200);
    let ver = ap["version"].as_str().unwrap().to_owned();

    let op1 = uuid::Uuid::new_v4().to_string();
    fx.set_fault(json!({"phase": "json_replace_intent:integration-queue.json", "mode": "exit"}));
    let addr = server.addr;
    let op1_c = op1.clone();
    let _ = thread::spawn(move || {
        let _ = try_http_json(
            addr,
            "POST",
            "/v1/archive",
            Some(&json!({
                "command": "archive-apply",
                "body": {"operation_id": op1_c, "version": ver, "vids": ["vid-crash-a"]}
            })),
        );
    });
    let exit_status = server.wait_exit(Duration::from_secs(10));
    assert!(!exit_status.success(), "expected simulated crash exit");
    drop(server);
    fx.clear_fault();

    // Concurrent unrelated edit to integration-queue.json while crashed before reconcile.
    let q_path = fx.config.base.join("integration-queue.json");
    let mut queue: Value = serde_json::from_str(&fs::read_to_string(&q_path).unwrap()).unwrap();
    queue
        .as_array_mut()
        .unwrap()
        .push(json!({"vid": "vid-unrelated-9", "creator": "Bob", "at": "2026-12-01T00:00:00Z"}));
    fs::write(&q_path, serde_json::to_string_pretty(&queue).unwrap()).unwrap();

    // Restart server (startup recovery reconciles op1).
    let recovered_server = LiveServer::start(&fx, true);
    let (gs, prog) = recovered_server.get(&format!("/v1/archive?id={op1}"));
    assert_eq!(gs, 200, "recovered archive progress failed: {prog}");
    assert_eq!(
        prog["job"]["status"], "complete",
        "crash recovery must converge op1 to complete despite unrelated concurrent queue edit: {prog}"
    );
    assert!(fx.config.creators().join("Alice/crash-a.mp4").is_file());
    let final_queue: Value = serde_json::from_str(&fs::read_to_string(&q_path).unwrap()).unwrap();
    let arr = final_queue.as_array().unwrap();
    assert!(
        !arr.iter().any(|r| r["vid"] == "vid-crash-a")
            && arr.iter().any(|r| r["vid"] == "vid-unrelated-9"),
        "recovery must remove vid-crash-a while preserving vid-unrelated-9: {final_queue}"
    );
}
