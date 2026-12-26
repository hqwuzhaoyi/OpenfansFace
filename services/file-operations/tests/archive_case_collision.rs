use face_file_operations::{
    Config, Engine, archive_api, archive_resolution, files,
    model::{FileMove, MoveScope, ScopeRoot},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

struct ArchiveCaseFixture {
    root: PathBuf,
    config: Config,
}

impl ArchiveCaseFixture {
    fn new(label: &str) -> Self {
        let root = fs::canonicalize("/tmp").unwrap().join(format!(
            "face-admin-archive-ci-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        let base = root.join("base");
        let media = root.join("media");
        let ledger = root.join("ledger.db");
        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(media.join("pikpak/inbox")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/rercardo999")).unwrap();
        fs::write(root.join(".fileops-fixture"), "archive case collision fixture").unwrap();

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
        peach
            .execute(
                "INSERT INTO entity(id,kind,canonical_name,normalized_name,metadata_json,created_at,updated_at)
                 VALUES(1,'creator','rercardo999','rercardo999','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [],
            )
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
        Self { root, config }
    }

    fn add_source(&self, rel_dir: &str, filename: &str, vid: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.config.media.join("pikpak").join(rel_dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(filename);
        fs::write(&path, bytes).unwrap();
        let faces = Connection::open(self.config.base.join("faces.db")).unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?1, ?2, ?3, ?4)",
                rusqlite::params![
                    vid,
                    path.to_string_lossy().to_string(),
                    filename,
                    dir.to_string_lossy().to_string()
                ],
            )
            .unwrap();
        self.index_asset(&path);
        path
    }

    fn index_asset(&self, path: &Path) {
        Connection::open(&self.config.ledger).unwrap().execute(
            "INSERT INTO asset(location,path) VALUES('fixture',?)",
            [face_file_operations::metadata::win(&self.config, &path.to_string_lossy())],
        ).unwrap();
    }

    fn write_queue(&self, items: Value) {
        fs::write(
            self.config.base.join("integration-queue.json"),
            serde_json::to_string_pretty(&items).unwrap(),
        )
        .unwrap();
    }

    fn creator_file(&self, creator: &str, filename: &str) -> PathBuf {
        let dir = self.config.creators().join(creator);
        fs::create_dir_all(&dir).unwrap();
        dir.join(filename)
    }

    fn engine(&self) -> Engine {
        Engine::new(self.config.clone()).unwrap()
    }
}

impl Drop for ArchiveCaseFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn find_row<'a>(preview: &'a Value, vid: &str) -> &'a Value {
    preview["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["vid"] == vid)
        .unwrap_or_else(|| panic!("row {vid} not found in preview: {preview}"))
}

#[test]
fn intra_batch_case_only_collision_detected_and_resolved_cleanly() {
    let fx = ArchiveCaseFixture::new("intra-batch");
    let src1 = fx.add_source("inbox/dir_a", "TG@jjzx08 (1).mp4", "vid-129", b"file-129-content-bytes");
    let src2 = fx.add_source("inbox/dir_b", "tg@JJZX08 (1).mp4", "vid-139", b"file-139-different-bytes");
    fx.write_queue(json!([
        {"vid": "vid-129", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"},
        {"vid": "vid-139", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"}
    ]));

    let mut engine = fx.engine();
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(preview["n"], 2);
    assert_eq!(preview["n_ok"], 1);
    let r1 = find_row(&preview, "vid-129");
    let r2 = find_row(&preview, "vid-139");
    assert_eq!(r1["status"], "ok");
    assert_eq!(r2["status"], "dupe-target");

    // Trying to archive both before resolving must be rejected.
    let err = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({
            "vids": ["vid-129", "vid-139"],
            "version": preview["version"]
        }),
    )
    .unwrap_err();
    assert_eq!(err.status, 409);

    // Resolve the second video via keep-both auto-rename.
    let resolved = archive_api::execute(
        &mut engine,
        "archive-resolve",
        json!({
            "vids": ["vid-139"],
            "version": preview["version"],
            "kind": "rename"
        }),
    )
    .unwrap();
    assert_eq!(resolved["ok"], true);

    let after_resolve = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(after_resolve["n_ok"], 2);
    let r1_after = find_row(&after_resolve, "vid-129");
    let r2_after = find_row(&after_resolve, "vid-139");
    assert_eq!(r1_after["status"], "ok");
    assert_eq!(r2_after["status"], "ok");
    assert_ne!(
        files::folded_path(Path::new(r1_after["dst"].as_str().unwrap())),
        files::folded_path(Path::new(r2_after["dst"].as_str().unwrap()))
    );

    // Execute archive for both files; both must move cleanly with zero recovery_needed.
    let applied = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({
            "vids": ["vid-129", "vid-139"],
            "version": after_resolve["version"]
        }),
    )
    .unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["moved"], 2);
    assert!(!src1.exists());
    assert!(!src2.exists());
    assert_eq!(
        fs::read(r1_after["dst"].as_str().unwrap()).unwrap(),
        b"file-129-content-bytes"
    );
    assert_eq!(
        fs::read(r2_after["dst"].as_str().unwrap()).unwrap(),
        b"file-139-different-bytes"
    );
}

#[test]
fn existing_destination_case_only_collision_detected_and_handled() {
    let fx = ArchiveCaseFixture::new("existing-disk");
    let existing = fx.creator_file("rercardo999", "TG@jjzx08 (1).mp4");
    fs::write(&existing, b"existing-16bytes").unwrap();
    fx.index_asset(&existing);

    let src_diff = fx.add_source(
        "inbox/dir_a",
        "tg@JJZX08 (1).mp4",
        "vid-diff",
        b"source-with-different-size-29",
    );
    let src_same = fx.add_source(
        "inbox/dir_b",
        "Tg@jjzx08 (1).MP4",
        "vid-same",
        b"same-size-16byte",
    );
    fx.write_queue(json!([
        {"vid": "vid-diff", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"},
        {"vid": "vid-same", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"}
    ]));

    // Direct execution pre-check (files::check_move) must reject case-only collision deterministically.
    let stat_diff = fs::metadata(&src_diff).unwrap();
    let check_err = files::check_move(
        &fx.config,
        &MoveScope {
            source: ScopeRoot::Unorganized,
            destination: ScopeRoot::Person("rercardo999".into()),
        },
        &FileMove {
            vids: vec!["vid-diff".into()],
            src: src_diff.to_string_lossy().to_string(),
            dst: fx
                .config
                .creators()
                .join("rercardo999/tg@JJZX08 (1).mp4")
                .to_string_lossy()
                .to_string(),
            size: stat_diff.len(),
            version: files::fingerprint(&src_diff.to_string_lossy(), &stat_diff),
        },
    )
    .unwrap_err();
    assert_eq!(check_err.status, 409);
    assert_eq!(check_err.code, "target_exists");

    let mut engine = fx.engine();
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(preview["n_ok"], 0);
    let r_diff = find_row(&preview, "vid-diff");
    let r_same = find_row(&preview, "vid-same");
    assert_eq!(r_diff["status"], "conflict");
    assert_eq!(r_diff["original_size"], 16);
    assert_eq!(r_diff["dst_size"], 16);
    assert!(r_diff["original_dst"]
        .as_str()
        .unwrap()
        .ends_with("TG@jjzx08 (1).mp4"));
    assert!(r_diff["dst"]
        .as_str()
        .unwrap()
        .ends_with("TG@jjzx08 (1).mp4"));

    assert_eq!(r_same["status"], "duplicate");
    assert_eq!(r_same["original_size"], 16);
    assert_eq!(r_same["dst_size"], 16);

    // Resolve vid-diff with keep-both rename, and vid-same with stage-duplicate.
    let r1 = archive_api::execute(
        &mut engine,
        "archive-resolve",
        json!({"vids": ["vid-diff"], "version": preview["version"], "kind": "rename"}),
    )
    .unwrap();
    let r2 = archive_api::execute(
        &mut engine,
        "archive-resolve",
        json!({"vids": ["vid-same"], "version": r1["version"], "kind": "stage-duplicate"}),
    )
    .unwrap();
    assert_eq!(r2["ok"], true);

    let after = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(after["n_ok"], 2);
    let r_diff_after = find_row(&after, "vid-diff");
    let r_same_after = find_row(&after, "vid-same");
    assert_eq!(r_diff_after["operation"], "archive");
    assert_eq!(r_same_after["operation"], "stage-duplicate");

    let applied = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({"vids": ["vid-diff", "vid-same"], "version": after["version"]}),
    )
    .unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["moved"], 2);
    assert_eq!(applied["staged"], 1);
    assert!(!src_diff.exists());
    assert!(!src_same.exists());
    assert_eq!(fs::read(&existing).unwrap(), b"existing-16bytes");
    assert_eq!(
        fs::read(r_diff_after["dst"].as_str().unwrap()).unwrap(),
        b"source-with-different-size-29"
    );
}

#[test]
fn keep_both_auto_rename_avoids_disk_and_batch_case_only_collisions() {
    let fx = ArchiveCaseFixture::new("keep-both-avoid");
    let orig_name = "tg@JJZX08 (1).mp4";
    let vid_conflict = "vid-keep-both";

    // Pre-occupy the original name AND the index-1 keep-both candidate on disk with DIFFERENT CASE.
    let existing_orig = fx.creator_file("rercardo999", "TG@jjzx08 (1).mp4");
    fs::write(&existing_orig, b"existing-orig").unwrap();

    let cand1_upper = archive_resolution::alternate_name_with_index(orig_name, vid_conflict, 1)
        .to_uppercase();
    let existing_cand1 = fx.creator_file("rercardo999", &cand1_upper);
    fs::write(&existing_cand1, b"existing-cand1").unwrap();

    // Occupy the index-2 keep-both candidate with ANOTHER video in the same batch (different case!).
    let cand2_upper = archive_resolution::alternate_name_with_index(orig_name, vid_conflict, 2)
        .to_uppercase();
    let expected_cand3 = archive_resolution::alternate_name_with_index(orig_name, vid_conflict, 3);

    let _src1 = fx.add_source("inbox/d1", orig_name, vid_conflict, b"conflict-src-bytes");
    let _src2 = fx.add_source("inbox/d2", &cand2_upper, "vid-batch-holder", b"batch-holder-bytes");
    fx.write_queue(json!([
        {"vid": vid_conflict, "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"},
        {"vid": "vid-batch-holder", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"}
    ]));

    let mut engine = fx.engine();
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    let row_conflict = find_row(&preview, vid_conflict);
    let row_holder = find_row(&preview, "vid-batch-holder");
    assert_eq!(row_conflict["status"], "conflict");
    assert_eq!(row_holder["status"], "ok");
    // suggested_name must skip index-1 (disk case-only collision) and index-2 (batch case-only collision).
    assert_eq!(row_conflict["suggested_name"], expected_cand3);

    // Resolving via keep-both must pick index-3 and produce a completely collision-free batch.
    let resolved = archive_api::execute(
        &mut engine,
        "archive-resolve",
        json!({"vids": [vid_conflict], "version": preview["version"], "kind": "rename"}),
    )
    .unwrap();
    assert_eq!(resolved["ok"], true);

    let after = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(after["n_ok"], 2);
    let row_after = find_row(&after, vid_conflict);
    assert_eq!(row_after["status"], "ok");
    assert!(row_after["dst"]
        .as_str()
        .unwrap()
        .ends_with(&expected_cand3));

    let applied = archive_api::execute(
        &mut engine,
        "archive-apply",
        json!({"vids": [vid_conflict, "vid-batch-holder"], "version": after["version"]}),
    )
    .unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["moved"], 2);
    assert_eq!(fs::read(&existing_orig).unwrap(), b"existing-orig");
    assert_eq!(fs::read(&existing_cand1).unwrap(), b"existing-cand1");
    assert_eq!(
        fs::read(row_after["dst"].as_str().unwrap()).unwrap(),
        b"conflict-src-bytes"
    );
    assert_eq!(
        fs::read(find_row(&after, "vid-batch-holder")["dst"].as_str().unwrap()).unwrap(),
        b"batch-holder-bytes"
    );
}

#[test]
fn custom_rename_rejects_case_only_collision_with_later_queue_item() {
    let fx = ArchiveCaseFixture::new("custom-rename-later");
    let existing = fx.creator_file("rercardo999", "ALPHA.mp4");
    fs::write(&existing, b"existing-alpha").unwrap();

    let _src1 = fx.add_source("inbox/d1", "alpha.mp4", "vid-1", b"src-alpha");
    let _src2 = fx.add_source("inbox/d2", "beta.mp4", "vid-2", b"src-beta");
    fx.write_queue(json!([
        {"vid": "vid-1", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"},
        {"vid": "vid-2", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"}
    ]));

    let mut engine = fx.engine();
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(find_row(&preview, "vid-1")["status"], "conflict");
    assert_eq!(find_row(&preview, "vid-2")["status"], "ok");

    let err = archive_api::execute(
        &mut engine,
        "archive-resolve",
        json!({
            "vids": ["vid-1"],
            "version": preview["version"],
            "kind": "rename",
            "name": "BETA.MP4"
        }),
    )
    .unwrap_err();
    assert_eq!(err.status, 409);
}

#[test]
fn intra_batch_case_only_creator_directory_collision_detected() {
    let fx = ArchiveCaseFixture::new("creator-case");
    let _src1 = fx.add_source("inbox/d1", "clip.mp4", "vid-a", b"clip-a");
    let _src2 = fx.add_source("inbox/d2", "CLIP.mp4", "vid-b", b"clip-b");
    fx.write_queue(json!([
        {"vid": "vid-a", "creator": "Rercardo999", "at": "2026-12-06T01:20:00Z"},
        {"vid": "vid-b", "creator": "rercardo999", "at": "2026-12-06T01:20:00Z"}
    ]));

    let mut engine = fx.engine();
    let preview = archive_api::execute(&mut engine, "archive-preview", json!({})).unwrap();
    assert_eq!(preview["n_ok"], 1);
    assert_eq!(find_row(&preview, "vid-a")["status"], "ok");
    assert_eq!(find_row(&preview, "vid-b")["status"], "dupe-target");
}
