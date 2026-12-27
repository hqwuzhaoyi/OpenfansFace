use crate::{
    config::Config,
    db,
    files::{identity, sync_parent},
    model::{Error, OperationError, Plan, Result, hash},
};
use rusqlite::{Connection, OptionalExtension, params};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    path::Path,
};

pub const DEFAULT_PREVIEW_TTL_SECS: i64 = 30 * 60;
pub const SCHEMA_VERSION: i64 = 11;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PreviewRecord {
    pub id: String,
    pub action: String,
    pub request_hash: String,
    pub plan: Plan,
    pub preconditions: Option<Value>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Enqueued { promoted_from_preview: bool },
    AlreadyInFlight { status: String },
    AlreadyTerminal { status: String },
}

pub struct Store {
    pub db: Connection,
    _ownership: File,
    ledger_path: std::path::PathBuf,
}
impl Store {
    pub fn start(config: &Config) -> Result<Self> {
        fs::create_dir_all(config.state_dir())?;
        let path = config.state_dir().join("executor.lock");
        let ownership = crate::control::open_executor(&path)?;
        flock(&ownership, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::new(503, "writer_busy", "另一个 Rust 执行器正在使用此状态目录"))?;
        crate::control::verify_path(&ownership, &path)?;
        let mut conn = Connection::open(config.state_db())?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let schema: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if schema > SCHEMA_VERSION {
            return Err(Error::new(
                503,
                "schema_version",
                "操作日志由更新版本创建，拒绝降级写入",
            ));
        }
        let is_fresh_db: bool = schema == 0
            && conn
                .query_row("SELECT count(*) = 0 FROM sqlite_master", [], |r| r.get(0))
                .unwrap_or(false);
        if is_fresh_db {
            conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        }
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA journal_size_limit=33554432;
          CREATE TABLE IF NOT EXISTS operations (
            id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, plan TEXT NOT NULL,
            status TEXT NOT NULL, phase TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0,
            evidence TEXT, result TEXT, error TEXT, error_detail TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
          );
          CREATE TABLE IF NOT EXISTS companion_proofs(dst TEXT PRIMARY KEY,src TEXT NOT NULL,op TEXT NOT NULL,version TEXT);
          CREATE INDEX IF NOT EXISTS companion_proof_source ON companion_proofs(op,src);
          CREATE TABLE IF NOT EXISTS companion_renames(op TEXT,src TEXT,dst TEXT,move_id TEXT,digest TEXT,PRIMARY KEY(op,src));
          CREATE TABLE IF NOT EXISTS companion_children(parent TEXT,child TEXT,src TEXT,verified INTEGER NOT NULL,PRIMARY KEY(parent,src));
          CREATE TABLE IF NOT EXISTS companion_legacy(dir TEXT PRIMARY KEY);
          CREATE TABLE IF NOT EXISTS companion_pending(id TEXT PRIMARY KEY);
          CREATE TABLE IF NOT EXISTS companion_videos(src TEXT PRIMARY KEY,dir TEXT NOT NULL,dst TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS companion_dir ON companion_videos(dir);
          CREATE TABLE IF NOT EXISTS companion_owned(src TEXT PRIMARY KEY,dst TEXT NOT NULL,version TEXT NOT NULL,owners TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS authority (singleton INTEGER PRIMARY KEY CHECK(singleton=1), identity TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS gates (id TEXT PRIMARY KEY, evidence TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS fences (id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, version TEXT);
          CREATE TABLE IF NOT EXISTS steps (
            operation_id TEXT NOT NULL REFERENCES operations(id), revision INTEGER NOT NULL,
            phase TEXT NOT NULL, evidence TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY(operation_id,revision)
          );
          CREATE TABLE IF NOT EXISTS review_sessions(id TEXT PRIMARY KEY, expires INTEGER NOT NULL, snapshot TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS review_deliveries(token TEXT PRIMARY KEY, session TEXT NOT NULL, vid TEXT NOT NULL, evidence TEXT NOT NULL, FOREIGN KEY(session) REFERENCES review_sessions(id) ON DELETE CASCADE);
          CREATE TABLE IF NOT EXISTS operation_file_moves (
            vid TEXT NOT NULL, operation_id TEXT NOT NULL, op_rowid INTEGER NOT NULL, file_index INTEGER NOT NULL,
            PRIMARY KEY(vid, operation_id, file_index)
          );
          CREATE INDEX IF NOT EXISTS review_delivery_session ON review_deliveries(session,vid);
          CREATE INDEX IF NOT EXISTS idx_operations_status ON operations(status,created_at,id);
          CREATE INDEX IF NOT EXISTS idx_operations_complete_action ON operations(json_extract(plan,'$.action')) WHERE status='complete';
          CREATE INDEX IF NOT EXISTS idx_operations_complete_review_session ON operations(json_extract(plan,'$.request.payload.review_session')) WHERE status='complete';
          CREATE INDEX IF NOT EXISTS idx_operations_archive_action ON operations(created_at DESC) WHERE json_extract(plan,'$.action') IN ('archive','auto-archive');
          CREATE INDEX IF NOT EXISTS idx_operations_person_batch ON operations(json_extract(plan,'$.action'), created_at, id) WHERE json_extract(plan,'$.action')='person-batch';
          CREATE INDEX IF NOT EXISTS idx_operations_archive_all ON operations(created_at DESC) WHERE json_extract(plan,'$.action') IN ('review-confirm-archive','archive','auto-archive','archive-unarchive');
          CREATE TABLE IF NOT EXISTS archive_outbox (
            op_id TEXT PRIMARY KEY,
            action TEXT NOT NULL,
            saga_state TEXT NOT NULL,
            request_hash TEXT NOT NULL,
            payload TEXT NOT NULL,
            result TEXT,
            error TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
          );
          CREATE INDEX IF NOT EXISTS idx_archive_outbox_state ON archive_outbox(saga_state, updated_at);
          CREATE INDEX IF NOT EXISTS idx_op_file_moves_vid ON operation_file_moves(vid, op_rowid DESC, file_index);")?;
        // NULL requires on-demand verification against the original move during undo.
        if !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('companion_proofs') WHERE name='version')",
            [], |row| row.get::<_, bool>(0),
        )? {
            conn.execute("ALTER TABLE companion_proofs ADD COLUMN version TEXT", [])?;
        }
        if schema < 10 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR IGNORE INTO operation_file_moves(vid, operation_id, op_rowid, file_index)
                 SELECT v.value, m.id, m.op_rowid, CAST(f.key AS INTEGER)
                 FROM (
                     SELECT id, rowid AS op_rowid, plan
                     FROM operations
                     WHERE status = 'complete'
                       AND json_type(plan, '$.files') = 'array'
                       AND json_array_length(plan, '$.files') > 0
                 ) m
                 JOIN json_each(m.plan, '$.files') f
                 JOIN json_each(f.value, '$.vids') v
                 WHERE json_type(f.value, '$.vids') = 'array'
                   AND v.type = 'text'",
                [],
            )?;
            tx.execute_batch("PRAGMA user_version=10;")?;
            tx.commit()?;
        }
        if schema < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS previews (
                   id TEXT PRIMARY KEY,
                   action TEXT NOT NULL,
                   request_hash TEXT NOT NULL,
                   plan TEXT NOT NULL,
                   preconditions TEXT,
                   created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                   expires_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_previews_expires ON previews(expires_at);",
            )?;
            let has_error_detail: bool = {
                let mut stmt = tx.prepare("PRAGMA table_info(operations)")?;
                let mut rows = stmt.query([])?;
                let mut found = false;
                while let Some(row) = rows.next()? {
                    if row.get::<_, String>(1).ok().as_deref() == Some("error_detail") {
                        found = true;
                        break;
                    }
                }
                found
            };
            if !has_error_detail {
                tx.execute("ALTER TABLE operations ADD COLUMN error_detail TEXT", [])?;
            }
            tx.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))?;
            tx.commit()?;
        }
        let has_stat1: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sqlite_stat1')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        let has_action_stat = has_stat1
            && conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_stat1 WHERE idx='idx_operations_complete_action')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
        let has_archive_stat = has_stat1
            && conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_stat1 WHERE idx='idx_operations_archive_action')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
        if schema < 10 || !has_action_stat || !has_archive_stat {
            let _ = conn.execute_batch("ANALYZE operations; ANALYZE operation_file_moves;");
        }
        if schema < SCHEMA_VERSION {
            let _ = conn.execute_batch("ANALYZE previews;");
        }
        let _ = conn.execute(
            "DELETE FROM review_sessions WHERE expires <= unixepoch()",
            [],
        );
        let _ = conn.execute(
            "DELETE FROM review_sessions WHERE id NOT IN (SELECT id FROM review_sessions ORDER BY expires DESC, rowid DESC LIMIT ?1)",
            [crate::review_sessions::MAX_ACTIVE_SESSIONS],
        );
        let _ = conn.execute(
            "DELETE FROM previews WHERE expires_at <= unixepoch()",
            [],
        );
        let _ = crate::review_sessions::cleanup_sidecar(config);
        // Legacy Unit-5 preview rows still in `operations` expire after 2h until Unit 5 drops them.
        let _ = conn.execute(
            "DELETE FROM operations WHERE status='not_started' AND created_at < datetime('now','-2 hours') AND NOT EXISTS(SELECT 1 FROM steps WHERE operation_id=operations.id) AND NOT EXISTS(SELECT 1 FROM gates WHERE id=operations.id)",
            [],
        );
        let stat = identity(&ownership.metadata()?);
        let identity = serde_json::to_string(&json!({"dev":stat["dev"],"ino":stat["ino"]}))?;
        conn.execute("INSERT OR IGNORE INTO authority VALUES(1,?)", [&identity])?;
        let original: String = conn.query_row(
            "SELECT identity FROM authority WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        if original != identity {
            return Err(Error::new(
                503,
                "writer_authority_changed",
                "执行权威锁文件已被替换，拒绝恢复写入",
            ));
        }
        sync_parent(&config.state_db())?;
        // Queued operations never acquired an admitted write gate, so restart sweeps them to
        // terminal Rejected (retryable: true) with zero filesystem/metadata side effects.
        let interrupted_op_error = OperationError {
            http_status: 503,
            code: "interrupted_before_start".into(),
            message: "执行器重启，排队操作尚未开始执行，请重试".into(),
            path: None,
            vid: None,
            conflicting_op_id: None,
            retryable: true,
        };
        let interrupted_err = interrupted_op_error.to_error();
        conn.execute(
            "UPDATE operations SET status='rejected',phase='rejected',error=?1,error_detail=?2,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1,updated_at=CURRENT_TIMESTAMP WHERE status='queued'",
            params![
                serde_json::to_string(&interrupted_err)?,
                serde_json::to_string(&interrupted_op_error)?
            ],
        )?;
        conn.execute(
            "UPDATE archive_outbox SET saga_state='rejected',error=?1,updated_at=CURRENT_TIMESTAMP WHERE saga_state='queued'",
            params![serde_json::to_string(&interrupted_op_error)?],
        )?;
        // Reconciliation runs only after the process-lifetime lock has been acquired.
        let error = serde_json::to_string(&Error::new(
            503,
            "recovery_required",
            "执行器重启，未完成操作需要核对恢复",
        ))?;
        conn.execute("UPDATE operations SET status='recovery_needed',error=?,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1 WHERE status IN ('accepted','running')",[&error])?;
        conn.execute("UPDATE archive_outbox SET error=?1,updated_at=CURRENT_TIMESTAMP WHERE saga_state IN ('planned','moved','ledgered')",[&error])?;
        Ok(Self {
            db: conn,
            _ownership: ownership,
            ledger_path: config.ledger.clone(),
        })
    }
    pub fn open_preview(config: &Config) -> Result<Self> {
        let path = config.state_dir().join("executor.lock");
        let ownership = crate::control::open_executor(&path)?;
        let conn = db::open(&config.state_db())?;
        Ok(Self {
            db: conn,
            _ownership: ownership,
            ledger_path: config.ledger.clone(),
        })
    }
    pub fn remember_gate(&self, id: &str, evidence: &Value) -> Result<()> {
        self.db.execute("INSERT INTO gates(id,evidence) VALUES(?,?) ON CONFLICT(id) DO UPDATE SET evidence=excluded.evidence",params![id,serde_json::to_string(evidence)?])?;
        Ok(())
    }
    pub fn gate_evidence(&self, id: &str) -> Result<Option<Value>> {
        let raw: Option<String> = self
            .db
            .query_row("SELECT evidence FROM gates WHERE id=?", [id], |r| r.get(0))
            .optional()?;
        Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?)
    }
    pub fn evidence(&self, id: &str) -> Result<Option<Value>> {
        let raw: Option<String> =
            self.db
                .query_row("SELECT evidence FROM operations WHERE id=?", [id], |r| {
                    r.get(0)
                })?;
        Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?)
    }
    pub fn latest_file_step(&self, id: &str, index: usize) -> Result<Option<Value>> {
        let raw:Option<String>=self.db.query_row("SELECT evidence FROM steps WHERE operation_id=? AND json_extract(evidence,'$.file_index')=? ORDER BY revision DESC LIMIT 1",params![id,index as i64],|r|r.get(0)).optional()?;
        Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub fn latest_step(&self, id: &str, phase: &str) -> Result<Option<Value>> {
        read_latest_step(&self.db, id, phase)
    }
    pub fn file_evidence(&self, id: &str, index: usize) -> Result<crate::files::MoveEvidence> {
        read_file_evidence(&self.db, id, index)
    }

    pub fn directory_evidence(
        &self,
        id: &str,
        path: &str,
    ) -> Result<Option<crate::files::DirectoryProof>> {
        let raw:Option<String>=self.db.query_row("SELECT evidence FROM steps WHERE operation_id=? AND json_extract(evidence,'$.directory.path')=? ORDER BY revision DESC LIMIT 1",params![id,path],|r|r.get(0)).optional()?;
        raw.map(|s| {
            let v: Value = serde_json::from_str(&s)?;
            Ok(serde_json::from_value(v["directory"].clone())?)
        })
        .transpose()
    }
    pub fn failures(&self, id: &str) -> Result<Vec<Value>> {
        let mut query=self.db.prepare("SELECT evidence FROM steps WHERE operation_id=? AND phase='file_failed' ORDER BY revision")?;
        let raw = query
            .query_map([id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        raw.into_iter()
            .map(|s| Ok(serde_json::from_str(&s)?))
            .collect()
    }
    pub fn recovery_ids(&self) -> Result<Vec<String>> {
        let mut query = self.db.prepare("SELECT id FROM operations WHERE status IN ('accepted','running','recovery_needed','rolling_back') ORDER BY created_at,id")?;
        Ok(query
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }
    pub fn fenced(&self, id: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)",
            [id],
            |r| r.get(0),
        )?)
    }
    pub fn fence(&mut self, request: &crate::model::Request, version: Option<&str>) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT request_hash,version FROM fences WHERE id=?",
                [&request.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((signature, stored_version)) = existing
            && (signature != hash(request) || stored_version.as_deref() != version)
        {
            return Err(Error::conflict("已停止受理的编号不能更换范围"));
        }
        tx.execute(
            "INSERT OR IGNORE INTO fences(id,request_hash,version) VALUES(?,?,?)",
            params![request.id, hash(request), version],
        )?;
        tx.execute("UPDATE operations SET status='cancelled',phase='cancelled',revision=revision+1 WHERE id=? AND status IN ('not_started','queued')", [&request.id])?;
        tx.execute("UPDATE archive_outbox SET saga_state='cancelled',updated_at=CURRENT_TIMESTAMP WHERE op_id=? AND saga_state IN ('queued','planned')", [&request.id])?;
        tx.commit()?;
        Ok(())
    }
    pub fn rolled_back(&mut self, id: &str, cause: &Error) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let err_json = serde_json::to_string(cause)?;
        tx.execute(
            "UPDATE operations SET status='rolled_back',phase='rolled_back',error=?,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            params![&err_json, id],
        )?;
        tx.execute(
            "UPDATE archive_outbox SET saga_state='rolled_back',error=?1,updated_at=CURRENT_TIMESTAMP WHERE op_id=?2",
            params![&err_json, id],
        )?;
        compact_terminal_blobs(&tx, id)?;
        tx.commit()?;
        Ok(())
    }
    pub fn blocked(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE status IN ('recovery_needed','rolling_back'))",
            [],
            |r| r.get(0),
        )?)
    }
    pub fn get(&self, id: &str) -> Result<Option<Record>> {
        record(&self.db, id)
    }
    pub fn get_preview(&self, id: &str) -> Result<Option<PreviewRecord>> {
        get_preview_conn(&self.db, id)
    }
    pub fn get_preview_any(&self, id: &str) -> Result<Option<PreviewRecord>> {
        get_preview_raw(&self.db, id, false)
    }
    pub fn save_preview(
        &self,
        plan: &Plan,
        preconditions: Option<&Value>,
        ttl_secs: i64,
    ) -> Result<()> {
        let req_hash = hash(&plan.request);
        let plan_raw = serde_json::to_string(plan)?;
        let precond_raw = preconditions.map(serde_json::to_string).transpose()?;
        self.db.execute(
            "INSERT INTO previews(id,action,request_hash,plan,preconditions,created_at,expires_at)
             VALUES(?1,?2,?3,?4,?5,unixepoch(),unixepoch()+?6)
             ON CONFLICT(id) DO UPDATE SET action=excluded.action,request_hash=excluded.request_hash,plan=excluded.plan,preconditions=excluded.preconditions,expires_at=excluded.expires_at",
            params![plan.id, plan.action, req_hash, plan_raw, precond_raw, ttl_secs.max(1)],
        )?;
        Ok(())
    }
    pub fn delete_preview(&self, id: &str) -> Result<()> {
        self.db.execute("DELETE FROM previews WHERE id=?", [id])?;
        Ok(())
    }
    #[allow(dead_code)]
    pub fn cleanup_expired_previews(&self) -> Result<usize> {
        Ok(self.db.execute("DELETE FROM previews WHERE expires_at <= unixepoch()", [])?)
    }
    pub fn enqueue_idempotent(
        &mut self,
        id: &str,
        request_hash: &str,
        placeholder_plan: &Plan,
    ) -> Result<EnqueueOutcome> {
        enqueue_idempotent_conn(&mut self.db, id, request_hash, placeholder_plan)
    }
    pub fn reject(&mut self, id: &str, op_error: &OperationError) -> Result<bool> {
        let legacy = op_error.to_error();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE operations SET status='rejected',phase='rejected',error=?1,error_detail=?2,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1,updated_at=CURRENT_TIMESTAMP WHERE id=?3 AND (status IN ('queued','not_started') OR (status='running' AND phase='planning' AND evidence IS NULL))",
            params![
                serde_json::to_string(&legacy)?,
                serde_json::to_string(op_error)?,
                id
            ],
        )?;
        if changed == 1 {
            tx.execute("DELETE FROM previews WHERE id=?", [id])?;
            tx.execute(
                "UPDATE archive_outbox SET saga_state='rejected',error=?1,updated_at=CURRENT_TIMESTAMP WHERE op_id=?2",
                params![serde_json::to_string(op_error)?, id],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }
    pub fn claim_queued_for_execution(&mut self, id: &str) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)", [id], |r| {
            r.get::<_, bool>(0)
        })? {
            return Err(Error::new(
                409,
                "cancelled",
                "此操作已停止受理，迟到提交被拒绝",
            ));
        }
        let existing_status: Option<String> = tx
            .query_row("SELECT status FROM operations WHERE id=?", [id], |r| r.get(0))
            .optional()?;
        match existing_status.as_deref() {
            Some("cancelled") => {
                return Err(Error::new(
                    409,
                    "cancelled",
                    "此操作已停止受理，迟到提交被拒绝",
                ));
            }
            Some("not_started" | "queued") => {
                let changed = tx.execute(
                    "UPDATE operations SET status='running',phase='planning',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=?1 AND status IN ('not_started','queued')",
                    [id],
                )?;
                if changed != 1 {
                    return Err(Error::conflict("操作状态已变化，拒绝重复受理"));
                }
                tx.execute(
                    "UPDATE archive_outbox SET saga_state='planning',updated_at=CURRENT_TIMESTAMP WHERE op_id=?1 AND saga_state='queued'",
                    [id],
                )?;
            }
            None => {}
            Some(_) => {
                return Err(Error::conflict("操作状态已变化，拒绝重复受理"));
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn set_saga_state(&mut self, id: &str, saga_state: &str) -> Result<()> {
        self.db.execute(
            "UPDATE archive_outbox SET saga_state=?1,updated_at=CURRENT_TIMESTAMP WHERE op_id=?2",
            params![saga_state, id],
        )?;
        Ok(())
    }
    pub fn step(&mut self, id: &str, status: &str, phase: &str, evidence: Value) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("UPDATE operations SET status=?1,phase=?2,updated_at=CURRENT_TIMESTAMP WHERE id=?3 AND status!=?1",params![status,phase,id])?;
        tx.execute("INSERT INTO steps(operation_id,revision,phase,evidence) VALUES(?1,COALESCE((SELECT MAX(revision) FROM steps WHERE operation_id=?1),(SELECT revision FROM operations WHERE id=?1))+1,?2,?3)",params![id,phase,serde_json::to_string(&evidence)?])?;
        tx.commit()?;
        Ok(())
    }
    pub fn admit(&mut self, plan: &Plan, evidence: Value) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)", [&plan.id], |r| {
            r.get::<_, bool>(0)
        })? {
            return Err(Error::new(
                409,
                "cancelled",
                "此操作已停止受理，迟到提交被拒绝",
            ));
        }
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT status,phase,evidence FROM operations WHERE id=?",
                [&plan.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let req_hash = hash(&plan.request);
        let plan_raw = serde_json::to_string(plan)?;
        let evidence_raw = serde_json::to_string(&evidence)?;
        match existing.as_ref().map(|(s, p, e)| (s.as_str(), p.as_str(), e.is_none())) {
            None => {
                tx.execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,revision,evidence) VALUES(?1,?2,?3,'accepted','accepted',1,?4)",
                    params![plan.id, req_hash, plan_raw, evidence_raw],
                )?;
            }
            Some(("cancelled", _, _)) => {
                return Err(Error::new(
                    409,
                    "cancelled",
                    "此操作已停止受理，迟到提交被拒绝",
                ));
            }
            Some(("not_started" | "queued", _, _))
            | Some(("running", "planning", true)) => {
                let changed = tx.execute(
                    "UPDATE operations SET request_hash=?1,plan=?2,status='accepted',phase='accepted',revision=revision+1,evidence=?3,updated_at=CURRENT_TIMESTAMP WHERE id=?4 AND (status IN ('not_started','queued') OR (status='running' AND phase='planning' AND evidence IS NULL))",
                    params![req_hash, plan_raw, evidence_raw, plan.id],
                )?;
                if changed != 1 {
                    return Err(Error::conflict("操作状态已变化，拒绝重复受理"));
                }
            }
            Some(_) => {
                return Err(Error::conflict("操作状态已变化，拒绝重复受理"));
            }
        }
        if is_archive_saga_action(&plan.action) {
            let payload_raw = serde_json::to_string(
                plan.request.payload.as_ref().unwrap_or(&Value::Null),
            )?;
            tx.execute(
                "INSERT INTO archive_outbox(op_id,action,saga_state,request_hash,payload) VALUES(?1,?2,'planned',?3,?4)
                 ON CONFLICT(op_id) DO UPDATE SET action=excluded.action,saga_state='planned',request_hash=excluded.request_hash,payload=excluded.payload,updated_at=CURRENT_TIMESTAMP",
                params![plan.id, plan.action, req_hash, payload_raw],
            )?;
        }
        tx.execute("DELETE FROM previews WHERE id=?", [&plan.id])?;
        tx.commit()?;
        Ok(())
    }
    pub fn complete(&mut self, plan: &Plan, result: &Value) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result_raw = serde_json::to_string(result)?;
        tx.execute(
            "UPDATE operations SET status='complete',phase='complete',error=NULL,result=?,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            params![&result_raw, plan.id],
        )?;
        if is_archive_saga_action(&plan.action) {
            let req_hash = hash(&plan.request);
            let payload_raw = serde_json::to_string(
                plan.request.payload.as_ref().unwrap_or(&Value::Null),
            )?;
            tx.execute(
                "INSERT INTO archive_outbox(op_id,action,saga_state,request_hash,payload,result,error) VALUES(?1,?2,'done',?3,?4,?5,NULL)
                 ON CONFLICT(op_id) DO UPDATE SET saga_state='done',result=excluded.result,error=NULL,updated_at=CURRENT_TIMESTAMP",
                params![plan.id, plan.action, req_hash, payload_raw, &result_raw],
            )?;
        }
        crate::companions::record(&tx, plan, result, &self.ledger_path)?;
        index_completed_file_moves(&tx, plan)?;
        compact_terminal_blobs(&tx, &plan.id)?;
        tx.commit()?;
        Ok(())
    }
    pub fn fail(&mut self, id: &str, error: &Error, recovery: bool) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let err_json = serde_json::to_string(error)?;
        let status_str = if recovery { "recovery_needed" } else { "failed" };
        tx.execute("UPDATE operations SET status=?,error=?,revision=MAX(revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=operations.id),0))+1,updated_at=CURRENT_TIMESTAMP WHERE id=?",params![status_str,&err_json,id])?;
        tx.execute(
            "UPDATE archive_outbox SET saga_state=?1,error=?2,updated_at=CURRENT_TIMESTAMP WHERE op_id=?3",
            params![status_str, &err_json, id],
        )?;
        tx.commit()?;
        Ok(())
    }
}
fn index_completed_file_moves(tx: &rusqlite::Transaction, plan: &Plan) -> Result<()> {
    if plan.files.is_empty() {
        return Ok(());
    }
    let already_indexed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM operation_file_moves WHERE operation_id=?1)",
        [&plan.id],
        |r| r.get(0),
    )?;
    if already_indexed {
        return Ok(());
    }
    let Some(op_rowid): Option<i64> = tx
        .query_row(
            "SELECT MAX(rowid, COALESCE((SELECT MAX(op_rowid) + 1 FROM operation_file_moves), 0)) FROM operations WHERE id=?1",
            [&plan.id],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let mut stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO operation_file_moves(vid, operation_id, op_rowid, file_index) VALUES(?1, ?2, ?3, ?4)",
    )?;
    for (file_index, file) in plan.files.iter().enumerate() {
        for vid in &file.vids {
            stmt.execute(params![vid, &plan.id, op_rowid, file_index as i64])?;
        }
    }
    Ok(())
}
/// Strip heavy rollback/snapshot mirrors after terminal completion while preserving
/// file move provenance (`files`, `source_identity`, `gate`) and commit scope indexes.
fn compact_terminal_blobs(tx: &rusqlite::Transaction, id: &str) -> Result<()> {
    let ev: Option<Option<String>> = tx
        .query_row("SELECT evidence FROM operations WHERE id=?", [id], |r| r.get(0))
        .optional()?;
    if let Some(Some(raw)) = ev
        && let Ok(mut value) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = value.as_object_mut()
    {
        let mut changed = false;
        for key in ["domain", "metadata", "ledger", "before", "after"] {
            if obj.remove(key).is_some() {
                changed = true;
            }
        }
        if changed {
            obj.insert("compacted".into(), json!(true));
            tx.execute(
                "UPDATE operations SET evidence=? WHERE id=?",
                params![serde_json::to_string(&value)?, id],
            )?;
        }
    }
    let plan_raw: Option<String> = tx
        .query_row("SELECT plan FROM operations WHERE id=?", [id], |r| r.get(0))
        .optional()?;
    if let Some(raw) = plan_raw
        && let Ok(mut plan) = serde_json::from_str::<Value>(&raw)
        && let Some(docs) = plan
            .get_mut("execution")
            .and_then(|e| e.get_mut("data"))
            .and_then(|d| d.get_mut("documents"))
            .and_then(Value::as_array_mut)
    {
        let mut changed = false;
        for doc in docs.iter_mut() {
            if doc
                .as_object()
                .is_some_and(|o| o.contains_key("before") || o.contains_key("after"))
            {
                *doc = json!({
                    "name": doc.get("name").cloned().unwrap_or(Value::Null),
                    "before_hash": doc.get("before").filter(|v| !v.is_null()).map(hash),
                    "after_hash": doc.get("after").filter(|v| !v.is_null()).map(hash),
                    "compacted": true,
                });
                changed = true;
            }
        }
        if changed {
            tx.execute(
                "UPDATE operations SET plan=? WHERE id=?",
                params![serde_json::to_string(&plan)?, id],
            )?;
        }
    }
    let scope_rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT revision, evidence FROM steps WHERE operation_id=? AND phase='commit_scope'",
        )?;
        let rows = stmt
            .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for (rev, raw) in scope_rows {
        if let Ok(mut value) = serde_json::from_str::<Value>(&raw)
            && let Some(obj) = value.as_object_mut()
            && obj.remove("domain").is_some()
        {
            obj.insert("compacted".into(), json!(true));
            tx.execute(
                "UPDATE steps SET evidence=? WHERE operation_id=? AND revision=?",
                params![serde_json::to_string(&value)?, id, rev],
            )?;
        }
    }
    let json_rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT revision, evidence FROM steps WHERE operation_id=? AND phase='json_replace_intent'",
        )?;
        let rows = stmt
            .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for (rev, raw) in json_rows {
        if let Ok(value) = serde_json::from_str::<Value>(&raw)
            && value
                .as_object()
                .is_some_and(|o| o.contains_key("before") || o.contains_key("after"))
        {
            let compact = json!({
                "name": value.get("name").cloned().unwrap_or(Value::Null),
                "before_hash": value.get("before").map(hash),
                "after_hash": value.get("after").map(hash),
                "compacted": true,
            });
            tx.execute(
                "UPDATE steps SET evidence=? WHERE operation_id=? AND revision=?",
                params![serde_json::to_string(&compact)?, id, rev],
            )?;
        }
    }
    Ok(())
}
pub struct Record {
    pub plan: Plan,
    pub request_hash: String,
    pub status: String,
    pub phase: String,
    pub revision: i64,
    pub result: Option<Value>,
    pub error: Option<Error>,
    pub error_detail: Option<OperationError>,
}
pub(crate) fn record(db: &Connection, id: &str) -> Result<Option<Record>> {
    type StoredRecord = (
        String,
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row:Option<StoredRecord>=db.query_row("SELECT o.plan,o.request_hash,o.status,COALESCE((SELECT s.phase FROM steps s WHERE s.operation_id=o.id AND s.revision>o.revision ORDER BY s.revision DESC LIMIT 1),o.phase),MAX(o.revision,COALESCE((SELECT MAX(s.revision) FROM steps s WHERE s.operation_id=o.id),0)),o.result,o.error,o.error_detail FROM operations o WHERE o.id=?",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))).optional()?;
    row.map(
        |(plan, request_hash, status, phase, revision, result, error, error_detail)| {
            Ok(Record {
                plan: serde_json::from_str(&plan)?,
                request_hash,
                status,
                phase,
                revision,
                result: result.map(|s| serde_json::from_str(&s)).transpose()?,
                error: error.map(|s| serde_json::from_str(&s)).transpose()?,
                error_detail: error_detail.map(|s| serde_json::from_str(&s)).transpose()?,
            })
        },
    )
    .transpose()
}
fn is_in_flight_status(status: &str) -> bool {
    matches!(
        status,
        "queued" | "accepted" | "running" | "rolling_back" | "batch_running" | "recovery_needed"
    )
}
#[allow(dead_code)]
pub fn enqueue_idempotent(
    state_db: &Path,
    id: &str,
    request_hash: &str,
    placeholder_plan: &Plan,
) -> Result<EnqueueOutcome> {
    let mut conn = db::open(state_db)?;
    enqueue_idempotent_conn(&mut conn, id, request_hash, placeholder_plan)
}
fn enqueue_idempotent_conn(
    conn: &mut Connection,
    id: &str,
    request_hash: &str,
    placeholder_plan: &Plan,
) -> Result<EnqueueOutcome> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)", [id], |r| {
        r.get::<_, bool>(0)
    })? {
        return Err(Error::new(
            409,
            "cancelled",
            "此操作已停止受理，迟到提交被拒绝",
        ));
    }
    if let Some(existing) = record(&tx, id)? {
        if existing.request_hash != request_hash {
            return Err(Error::conflict("同一操作编号不能更换请求"));
        }
        if existing.status == "not_started" {
            tx.execute(
                "UPDATE operations SET status='queued',phase='queued',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='not_started'",
                [id],
            )?;
            tx.commit()?;
            return Ok(EnqueueOutcome::Enqueued {
                promoted_from_preview: true,
            });
        }
        let outcome = if is_in_flight_status(&existing.status) {
            EnqueueOutcome::AlreadyInFlight {
                status: existing.status,
            }
        } else {
            EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }
        };
        return Ok(outcome);
    }
    tx.execute(
        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?,?,?,'queued','queued')",
        params![id, request_hash, serde_json::to_string(placeholder_plan)?],
    )?;
    tx.commit()?;
    Ok(EnqueueOutcome::Enqueued {
        promoted_from_preview: false,
    })
}
pub fn save_archive_preview(
    config: &Config,
    version: &str,
    row_versions: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    if config.parity_root.is_some() || !config.state_db().exists() || version.is_empty() {
        return Ok(());
    }
    let Ok(conn) = db::open(&config.state_db()) else {
        return Ok(());
    };
    let _ = conn.execute(
        "DELETE FROM previews WHERE action='archive-preview' AND expires_at <= unixepoch()",
        [],
    );
    let _ = conn.execute(
        "INSERT INTO previews(id,action,request_hash,plan,preconditions,created_at,expires_at)
         VALUES(?1,'archive-preview',?2,'{}',?3,unixepoch(),unixepoch()+?4)
         ON CONFLICT(id) DO UPDATE SET preconditions=excluded.preconditions,expires_at=excluded.expires_at",
        params![
            format!("archive-preview:{version}"),
            version,
            serde_json::to_string(row_versions)?,
            DEFAULT_PREVIEW_TTL_SECS,
        ],
    );
    Ok(())
}

pub fn load_archive_preview(
    config: &Config,
    version: &str,
) -> Result<Option<std::collections::BTreeMap<String, String>>> {
    if version.is_empty() || !config.state_db().exists() {
        return Ok(None);
    }
    let conn = db::open_readonly(&config.state_db())?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT preconditions FROM previews WHERE id=?1 AND action='archive-preview' AND expires_at > unixepoch()",
            [format!("archive-preview:{version}")],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
        .transpose()
}

pub fn get_preview_conn(db: &Connection, id: &str) -> Result<Option<PreviewRecord>> {
    get_preview_raw(db, id, true)
}

fn get_preview_raw(
    db: &Connection,
    id: &str,
    enforce_ttl: bool,
) -> Result<Option<PreviewRecord>> {
    type Row = (String, String, String, String, Option<String>, i64, i64);
    let sql = if enforce_ttl {
        "SELECT id,action,request_hash,plan,preconditions,created_at,expires_at FROM previews WHERE id=? AND expires_at > unixepoch()"
    } else {
        "SELECT id,action,request_hash,plan,preconditions,created_at,expires_at FROM previews WHERE id=?"
    };
    let row: Option<Row> = db
        .query_row(sql, [id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .optional()?;
    row.map(
        |(id, action, request_hash, plan_raw, pre_raw, created_at, expires_at)| {
            Ok(PreviewRecord {
                id,
                action,
                request_hash,
                plan: serde_json::from_str(&plan_raw)?,
                preconditions: pre_raw.map(|s| serde_json::from_str(&s)).transpose()?,
                created_at,
                expires_at,
            })
        },
    )
    .transpose()
}

pub fn enqueue_previewed_apply(
    state_db: &Path,
    id: &str,
    request_hash: &str,
    expected_version: &str,
) -> Result<Option<EnqueueOutcome>> {
    let mut conn = db::open(state_db)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)", [id], |r| {
        r.get::<_, bool>(0)
    })? {
        return Err(Error::new(
            409,
            "cancelled",
            "此操作已停止受理，迟到提交被拒绝",
        ));
    }
    if let Some(existing) = record(&tx, id)? {
        if existing.request_hash != request_hash || existing.plan.version != expected_version {
            return Err(Error::conflict("操作请求或预览版本与原意图不一致"));
        }
        if existing.result.is_some() || existing.error.is_some() || existing.error_detail.is_some() {
            return Ok(Some(EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }));
        }
        if existing.status == "not_started" {
            tx.execute(
                "UPDATE operations SET status='queued',phase='queued',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='not_started'",
                [id],
            )?;
            tx.commit()?;
            return Ok(Some(EnqueueOutcome::Enqueued {
                promoted_from_preview: true,
            }));
        }
        return Ok(Some(if is_in_flight_status(&existing.status) {
            EnqueueOutcome::AlreadyInFlight {
                status: existing.status,
            }
        } else {
            EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }
        }));
    }
    let Some(preview) = get_preview_conn(&tx, id)? else {
        return Ok(None);
    };
    if preview.request_hash != request_hash || preview.plan.version != expected_version {
        return Err(Error::conflict("操作请求或预览版本与原意图不一致"));
    }
    tx.execute(
        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,?2,?3,'queued','queued')",
        params![id, request_hash, serde_json::to_string(&preview.plan)?],
    )?;
    tx.execute(
        "UPDATE previews SET expires_at=MAX(expires_at,unixepoch()+3600) WHERE id=?1",
        [id],
    )?;
    tx.commit()?;
    Ok(Some(EnqueueOutcome::Enqueued {
        promoted_from_preview: false,
    }))
}
pub fn enqueue_idempotent_archive(
    state_db: &Path,
    id: &str,
    action: &str,
    normalized_body: &Value,
    placeholder_plan: &Plan,
) -> Result<EnqueueOutcome> {
    let mut conn = db::open(state_db)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)", [id], |r| {
        r.get::<_, bool>(0)
    })? {
        return Err(Error::new(
            409,
            "cancelled",
            "此操作已停止受理，迟到提交被拒绝",
        ));
    }
    if let Some(existing) = record(&tx, id)? {
        let mut previous = existing.plan.request.payload.clone().unwrap_or(Value::Null);
        if let Some(obj) = previous.as_object_mut() {
            obj.remove("operation_id");
            obj.remove("id");
            obj.remove("at");
            if action == "auto-archive" {
                obj.remove("async");
            }
        }
        if existing.plan.action != action || previous != *normalized_body {
            return Err(Error::conflict("同一操作编号不能更换范围或人工决定"));
        }
        if existing.status == "not_started" {
            tx.execute(
                "UPDATE operations SET status='queued',phase='queued',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='not_started'",
                [id],
            )?;
            tx.commit()?;
            return Ok(EnqueueOutcome::Enqueued {
                promoted_from_preview: true,
            });
        }
        return Ok(if is_in_flight_status(&existing.status) {
            EnqueueOutcome::AlreadyInFlight {
                status: existing.status,
            }
        } else {
            EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }
        });
    }
    tx.execute(
        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?,?,?,'queued','queued')",
        params![
            id,
            hash(&placeholder_plan.request),
            serde_json::to_string(placeholder_plan)?
        ],
    )?;
    if is_archive_saga_action(action) {
        tx.execute(
            "INSERT INTO archive_outbox(op_id,action,saga_state,request_hash,payload) VALUES(?1,?2,'queued',?3,?4)
             ON CONFLICT(op_id) DO UPDATE SET saga_state='queued',updated_at=CURRENT_TIMESTAMP",
            params![
                id,
                action,
                hash(&placeholder_plan.request),
                serde_json::to_string(normalized_body)?,
            ],
        )?;
    }
    tx.commit()?;
    Ok(EnqueueOutcome::Enqueued {
        promoted_from_preview: false,
    })
}
pub fn is_archive_saga_action(action: &str) -> bool {
    matches!(
        action,
        "review-confirm-archive" | "archive" | "auto-archive" | "archive-unarchive"
    )
}
pub fn saga_state(db: &Connection, id: &str) -> Result<Option<String>> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='archive_outbox')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT saga_state FROM archive_outbox WHERE op_id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}
pub fn cancel_queued_archive(state_db: &Path, id: &str) -> Result<Value> {
    crate::model::validate_id(id)?;
    let mut conn = db::open(state_db)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let Some(existing) = record(&tx, id)? else {
        let fenced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)",
            [id],
            |r| r.get(0),
        )?;
        if fenced {
            return Ok(json!({
                "ok": true,
                "id": id,
                "cancelled": true,
                "status": "cancelled",
                "saga_state": "cancelled",
            }));
        }
        return Err(Error::new(404, "not_found", "找不到操作记录"));
    };
    if existing.plan.action != "review-confirm-archive" {
        return Err(Error::conflict("编号属于其他操作，不支持取消排队"));
    }
    let saga = saga_state(&tx, id)?.unwrap_or_else(|| existing.status.clone());
    if matches!(existing.status.as_str(), "not_started" | "queued") {
        let version = (!existing.plan.version.is_empty()).then_some(existing.plan.version.as_str());
        tx.execute(
            "INSERT OR IGNORE INTO fences(id,request_hash,version) VALUES(?,?,?)",
            params![id, existing.request_hash, version],
        )?;
        tx.execute(
            "UPDATE operations SET status='cancelled',phase='cancelled',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status IN ('not_started','queued')",
            [id],
        )?;
        tx.execute(
            "UPDATE archive_outbox SET saga_state='cancelled',updated_at=CURRENT_TIMESTAMP WHERE op_id=? AND saga_state IN ('queued','planned')",
            [id],
        )?;
        tx.commit()?;
        return Ok(json!({
            "ok": true,
            "id": id,
            "cancelled": true,
            "status": "cancelled",
            "saga_state": "cancelled",
            "action": existing.plan.action,
        }));
    }
    if existing.status == "cancelled" {
        return Ok(json!({
            "ok": true,
            "id": id,
            "cancelled": true,
            "status": "cancelled",
            "saga_state": "cancelled",
            "action": existing.plan.action,
        }));
    }
    let message = if existing.status == "complete" {
        "归档已完成，可调用撤回归档"
    } else if matches!(existing.status.as_str(), "accepted" | "running") {
        "归档进行中，完成后可撤回"
    } else {
        "当前状态不支持取消排队"
    };
    Ok(json!({
        "ok": false,
        "id": id,
        "cancelled": false,
        "status": existing.status,
        "saga_state": saga,
        "action": existing.plan.action,
        "can_unarchive": existing.status == "complete",
        "message": message,
    }))
}
pub fn enqueue_idempotent_batch(
    state_db: &Path,
    id: &str,
    expected_version: &str,
) -> Result<Option<EnqueueOutcome>> {
    let mut conn = db::open(state_db)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(existing) = record(&tx, id)? {
        if existing.plan.action != "person-batch" {
            return Err(Error::conflict("操作编号不属于人物批次"));
        }
        if existing.plan.version != expected_version {
            return Err(Error::conflict("预览已失效，请重新预览"));
        }
        if existing.result.is_some() || existing.error.is_some() || existing.error_detail.is_some() {
            return Ok(Some(EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }));
        }
        if existing.status == "not_started" {
            tx.execute(
                "UPDATE operations SET status='queued',phase='queued',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='not_started'",
                [id],
            )?;
            tx.commit()?;
            return Ok(Some(EnqueueOutcome::Enqueued {
                promoted_from_preview: true,
            }));
        }
        return Ok(Some(if is_in_flight_status(&existing.status) {
            EnqueueOutcome::AlreadyInFlight {
                status: existing.status,
            }
        } else {
            EnqueueOutcome::AlreadyTerminal {
                status: existing.status,
            }
        }));
    }
    let Some(preview) = get_preview_conn(&tx, id)? else {
        return Ok(None);
    };
    if preview.plan.action != "person-batch" {
        return Err(Error::conflict("操作编号不属于人物批次"));
    }
    if preview.plan.version != expected_version {
        return Err(Error::conflict("预览已失效，请重新预览"));
    }
    tx.execute(
        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,?2,?3,'queued','queued')",
        params![
            id,
            preview.request_hash,
            serde_json::to_string(&preview.plan)?
        ],
    )?;
    tx.execute(
        "UPDATE previews SET expires_at=MAX(expires_at,unixepoch()+3600) WHERE id=?1",
        [id],
    )?;
    tx.commit()?;
    Ok(Some(EnqueueOutcome::Enqueued {
        promoted_from_preview: false,
    }))
}
pub fn revert_failed_enqueue(
    state_db: &Path,
    id: &str,
    promoted_from_preview: bool,
) -> Result<()> {
    let mut conn = db::open(state_db)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if promoted_from_preview {
        tx.execute(
            "UPDATE operations SET status='not_started',phase='preview',revision=revision+1,updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='queued'",
            [id],
        )?;
    } else {
        tx.execute(
            "DELETE FROM operations WHERE id=? AND status='queued' AND NOT EXISTS(SELECT 1 FROM steps WHERE operation_id=operations.id) AND NOT EXISTS(SELECT 1 FROM gates WHERE id=operations.id)",
            [id],
        )?;
        tx.execute(
            "DELETE FROM archive_outbox WHERE op_id=? AND saga_state='queued'",
            [id],
        )?;
    }
    tx.commit()?;
    Ok(())
}
pub fn status(path: &Path, id: &str) -> Result<Value> {
    let db = db::open_readonly(path)?;
    let record = match record(&db, id)? {
        Some(record) => record,
        None => {
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM fences WHERE id=?)",
                [id],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(
                    json!({"id":id,"status":"cancelled","phase":"cancelled","revision":0,"completed":0,"total":0,"failed":0}),
                );
            }
            let Some(preview) = get_preview_conn(&db, id)? else {
                return Err(Error::new(404, "not_found", "找不到操作记录"));
            };
            Record {
                plan: preview.plan,
                request_hash: preview.request_hash,
                status: "not_started".into(),
                phase: "preview".into(),
                revision: 0,
                result: None,
                error: None,
                error_detail: None,
            }
        }
    };
    let total = record.plan.files.len();
    if crate::staging_delete::action(&record.plan.action) {
        return crate::staging_delete::status(&db, &record);
    }
    let done:i64=db.query_row("SELECT COUNT(DISTINCT COALESCE(json_extract(evidence,'$.file_index'),0)) FROM steps WHERE operation_id=? AND phase='source_removed'",[id],|r|r.get(0))?;
    let failures: i64 = db.query_row(
        "SELECT COUNT(*) FROM steps WHERE operation_id=? AND phase='file_failed'",
        [id],
        |r| r.get(0),
    )?;
    let current:Option<String>=db.query_row("SELECT json_extract(evidence,'$.src') FROM steps WHERE operation_id=? AND json_type(evidence,'$.file_index')='integer' ORDER BY revision DESC LIMIT 1",[id],|r|r.get(0)).optional()?.flatten();
    let mut result = json!({"id":id,"status":record.status,"phase":record.phase,"saga_state":saga_state(&db, id)?,"revision":record.revision,"io_state":if ["complete","rolled_back","failed","cancelled","not_started","rejected"].contains(&record.status.as_str()){"idle"}else if record.status=="queued"{"queued"}else if record.status=="recovery_needed"{"unknown"}else{"running"},"current_file":current.or_else(||record.plan.files.first().map(|f|f.src.clone())),"completed":if record.status=="rolled_back"{0}else{done},"total":total,"failed":if record.error.is_some()||record.error_detail.is_some(){failures.max(1)}else{failures}});
    let mut latest = std::collections::HashMap::<usize, (String, Value)>::new();
    let mut query=db.prepare("SELECT phase,evidence FROM steps WHERE operation_id=? AND (json_type(evidence,'$.file_index')='integer' OR phase IN ('destination_publish_intent','destination_published','source_remove_intent','source_removed')) ORDER BY revision")?;
    for row in query.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (phase, raw) = row?;
        let evidence: Value = serde_json::from_str(&raw)?;
        let index = evidence["file_index"].as_u64().unwrap_or(0) as usize;
        latest.insert(index, (phase, evidence));
    }
    let items:Vec<Value>=record.plan.files.iter().enumerate().map(|(index,file)|{
        let step=latest.get(&index);let phase=step.map(|s|s.0.as_str()).unwrap_or("not_started");
        let state=if phase=="file_failed"{"failed"}else if record.status=="complete"{"complete"}else if record.status=="rolled_back"{"rolled_back"}else if record.status=="rejected"{"rejected"}else if record.status=="recovery_needed" && step.is_some(){"recovery_needed"}else if phase=="source_removed"{"moved_pending_commit"}else if step.is_some(){"moving"}else if record.status=="queued"{"queued"}else{"not_started"};
        let mut item=json!({"file_index":index,"src":file.src,"dst":file.dst,"vids":file.vids,"status":state,"phase":phase});
        if let Some((_,evidence))=step && let Some(error)=evidence.get("error"){item["error"]=error.clone();}
        item
    }).collect();
    result["files"] = json!(items);
    result["processed"] = json!(done);
    result["committed"] = json!(if record.status == "complete" { done } else { 0 });
    if let Some(value) = record.result {
        result["result"] = value;
    }
    let detail = record
        .error_detail
        .clone()
        .or_else(|| record.error.as_ref().map(OperationError::from_error));
    if let Some(value) = record.error {
        result["error"] = json!(value.error);
        result["failure"] = json!(value);
    } else if let Some(ref op_err) = detail {
        result["error"] = json!(op_err.message);
    }
    if let Some(op_err) = detail {
        result["operation_error"] = json!(op_err);
    }
    Ok(result)
}

pub fn read_latest_step(db: &Connection, id: &str, phase: &str) -> Result<Option<Value>> {
    let raw:Option<String>=db.query_row("SELECT evidence FROM steps WHERE operation_id=? AND phase=? ORDER BY revision DESC LIMIT 1",params![id,phase],|r|r.get(0)).optional()?;
    Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
}

pub fn read_file_evidence(
    db: &Connection,
    id: &str,
    index: usize,
) -> Result<crate::files::MoveEvidence> {
    // Project only the movement proof, never full domain/face snapshot evidence.
    let raw:Option<String>=db.query_row("SELECT json_extract(evidence,'$.move_evidence') FROM steps WHERE operation_id=? AND json_extract(evidence,'$.file_index')=? AND json_type(evidence,'$.move_evidence')='object' ORDER BY revision DESC LIMIT 1",params![id,index as i64],|r|r.get(0)).optional()?;
    if let Some(raw) = raw {
        return Ok(serde_json::from_str(&raw)?);
    }
    let raw: Option<String> = db.query_row(
        "SELECT json_extract(evidence,'$.files[' || ?2 || '].move_evidence') FROM operations WHERE id=?1", params![id,index as i64], |r| r.get(0))?;
    Ok(raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

pub fn read_committed_file(db: &Connection, id: &str, index: usize) -> Result<bool> {
    let raw: Option<Option<String>> = db.query_row(
        "SELECT json_extract(evidence,'$.successful_file_indexes') FROM steps WHERE operation_id=? AND phase='commit_scope' ORDER BY revision DESC LIMIT 1", [id], |r| r.get(0)).optional()?;
    match raw {
        None => Ok(true), // Legacy single-file operations have no subset step.
        Some(Some(raw)) => Ok(serde_json::from_str::<Vec<usize>>(&raw)?.contains(&index)),
        Some(None) => Err(Error::conflict("持久化提交范围无效")),
    }
}

#[cfg(test)]
mod perf_index_tests {
    use super::*;

    #[test]
    fn operations_partial_indexes_cover_review_queries_and_prune_expired_sessions() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-idx-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let store = Store::start(&config).unwrap();
        for i in 0..100 {
            store
                .db
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,'h','{\"action\":\"processing-result\"}','complete','complete')",
                    [format!("op-pr-{i}")],
                )
                .unwrap();
        }
        store
            .db
            .execute(
                "INSERT INTO review_sessions VALUES('expired', 1, '{}'), ('active', unixepoch() + 3600, '{}')",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO review_deliveries VALUES('t-exp', 'expired', 'v1', '{}'), ('t-act', 'active', 'v1', '{}')",
                [],
            )
            .unwrap();
        drop(store);
        let reopened = Store::start(&config).unwrap();
        let action_plan: Vec<String> = reopened
            .db
            .prepare("EXPLAIN QUERY PLAN SELECT id,plan FROM operations WHERE status='complete' AND json_extract(plan,'$.action') IN ('queue-confirm','queue-undo') ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            action_plan
                .iter()
                .any(|line| line.contains("idx_operations_complete_action")),
            "expected idx_operations_complete_action in {action_plan:?}"
        );
        let session_plan: Vec<String> = reopened
            .db
            .prepare("EXPLAIN QUERY PLAN SELECT plan FROM operations WHERE status='complete' AND json_extract(plan,'$.request.payload.review_session')='s1' ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            session_plan
                .iter()
                .any(|line| line.contains("idx_operations_complete_review_session")),
            "expected idx_operations_complete_review_session in {session_plan:?}"
        );
        let sessions: i64 = reopened
            .db
            .query_row("SELECT COUNT(*) FROM review_sessions", [], |r| r.get(0))
            .unwrap();
        let deliveries: i64 = reopened
            .db
            .query_row("SELECT COUNT(*) FROM review_deliveries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sessions, 1);
        assert_eq!(deliveries, 1);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn store_step_and_admit_succeed_under_concurrent_writer() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-lock-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let mut store = Store::start(&config).unwrap();
        let plan = Plan {
            id: "op-concurrent-step".into(),
            request: crate::model::Request {
                id: "op-concurrent-step".into(),
                action: "delete-files".into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: None,
            },
            version: "v1".into(),
            action: "delete-files".into(),
            person: "Alice".into(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store.admit(&plan, json!({"ok": true})).unwrap();
        store
            .step(
                &plan.id,
                "running",
                "destination_publish_intent",
                json!({"file_index": 0}),
            )
            .unwrap();

        let state_db = config.state_db();
        let writer = std::thread::spawn(move || {
            for i in 0..20 {
                let mut conn = db::open(&state_db).unwrap();
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                tx.execute(
                    "INSERT OR REPLACE INTO review_sessions VALUES(?, unixepoch() + 3600, '{}')",
                    [format!("s-{i}")],
                )
                .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(2));
                tx.commit().unwrap();
            }
        });

        for i in 0..30 {
            store
                .step(
                    &plan.id,
                    "running",
                    "source_removed",
                    json!({"file_index": i}),
                )
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        writer.join().unwrap();
        let step_count: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM steps WHERE operation_id=?",
                [&plan.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(step_count, 31);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn complete_compacts_recovery_blobs_while_preserving_relocation_and_commit_scope() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-compact-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let mut store = Store::start(&config).unwrap();
        let plan = Plan {
            id: "op-compact".into(),
            request: crate::model::Request {
                id: "op-compact".into(),
                action: "move-files".into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: None,
            },
            version: "v1".into(),
            action: "move-files".into(),
            person: "Alice".into(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        store
            .admit(
                &plan,
                json!({
                    "schema": 2,
                    "gate": {"marker": {"token": "g1"}},
                    "files": [{"source_identity": {"dev": "1", "ino": "2", "size": "10", "mtime_ns": "3"}}],
                    "domain": {"metadata": {"documents": ["huge"]}},
                    "metadata": {"big": true},
                    "ledger": {"assets": [1, 2, 3]}
                }),
            )
            .unwrap();
        store
            .step(
                &plan.id,
                "running",
                "commit_scope",
                json!({"successful_file_indexes": [0], "domain": {"huge": "blob"}}),
            )
            .unwrap();
        store
            .step(
                &plan.id,
                "running",
                "json_replace_intent",
                json!({"name": "report.json", "before": "{\"a\":1}", "after": "{\"a\":2}"}),
            )
            .unwrap();
        store.complete(&plan, &json!({"ok": true})).unwrap();

        let ev: String = store
            .db
            .query_row(
                "SELECT evidence FROM operations WHERE id=?",
                [&plan.id],
                |r| r.get(0),
            )
            .unwrap();
        let ev: Value = serde_json::from_str(&ev).unwrap();
        assert!(ev.get("domain").is_none());
        assert!(ev.get("metadata").is_none());
        assert!(ev.get("ledger").is_none());
        assert_eq!(ev["files"][0]["source_identity"]["ino"], "2");
        assert_eq!(ev["gate"]["marker"]["token"], "g1");
        assert_eq!(ev["compacted"], true);

        assert_eq!(read_committed_file(&store.db, &plan.id, 0).unwrap(), true);
        let scope = store.latest_step(&plan.id, "commit_scope").unwrap().unwrap();
        assert!(scope.get("domain").is_none());

        let jri = store
            .latest_step(&plan.id, "json_replace_intent")
            .unwrap()
            .unwrap();
        assert!(jri.get("before").is_none());
        assert!(jri.get("after").is_none());
        assert_eq!(jri["name"], "report.json");
        assert!(jri["before_hash"].is_string());
        assert!(jri["after_hash"].is_string());

        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archive_progress_uses_partial_index_under_skewed_distribution() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-archive-idx-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let store = Store::start(&config).unwrap();
        for i in 0..250 {
            store
                .db
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,created_at) VALUES(?1,'h','{\"action\":\"processing-result\"}','complete','complete','2026-11-22 00:00:00')",
                    [format!("pr-{i}")],
                )
                .unwrap();
        }
        store
            .db
            .execute(
                "INSERT INTO operations(id,request_hash,plan,status,phase,created_at) VALUES('arch-old','h','{\"action\":\"archive\"}','complete','complete','2026-11-22 01:00:00')",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO operations(id,request_hash,plan,status,phase,created_at) VALUES('arch-new','h','{\"action\":\"auto-archive\"}','running','file_moving','2026-11-22 02:00:00')",
                [],
            )
            .unwrap();
        store.db.execute_batch("ANALYZE;").unwrap();
        let query = "SELECT id FROM operations INDEXED BY idx_operations_archive_action WHERE json_extract(plan,'$.action') IN ('archive','auto-archive') ORDER BY created_at DESC,rowid DESC LIMIT 1";
        let eqp: Vec<String> = store
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            eqp.iter()
                .any(|line| line.contains("idx_operations_archive_action")),
            "expected idx_operations_archive_action in {eqp:?}"
        );
        let latest: String = store.db.query_row(query, [], |r| r.get(0)).unwrap();
        assert_eq!(latest, "arch-new");
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn complete_and_rollback_compact_plan_documents_while_preserving_receipt_fields() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-plan-compact-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let mut store = Store::start(&config).unwrap();
        let make_plan = |id: &str, action: &str| Plan {
            id: id.into(),
            request: crate::model::Request {
                id: id.into(),
                action: action.into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: Some(json!({"vids": ["v1"]})),
            },
            version: format!("ver-{id}"),
            action: action.into(),
            person: "Alice".into(),
            target_person: String::new(),
            files: vec![crate::model::FileMove {
                src: "/tmp/a.mp4".into(),
                dst: "/tmp/b.mp4".into(),
                size: 42,
                vids: vec!["v1".into()],
                version: "fv1".into(),
            }],
            total_bytes: 42,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: Some(crate::model::ExecutionIntent {
                scopes: vec![],
                failure_policy: crate::model::FailurePolicy::Rollback,
                stores: crate::model::AffectedStores {
                    faces: false,
                    jobs: true,
                    ledger: false,
                },
                data: json!({
                    "documents": [
                        {"name": "watermarks/results.json", "before": "{\"huge\":1}", "after": "{\"huge\":2}"},
                        {"name": "new-doc.json", "before": null, "after": "{\"created\":true}"}
                    ],
                    "rows": [{"vid": "v1", "name": "a.mp4"}],
                    "optional_rule": {"parent_id": id, "key": "k1"},
                    "optional_restore": {"parent_id": id, "vids": ["v1"]},
                    "job_updates": [{"vid": "v1", "deferred": 0}]
                }),
                result: json!({"ok": true}),
            }),
        };

        let p_complete = make_plan("op-plan-complete", "queue-confirm");
        store.admit(&p_complete, json!({"ok": true})).unwrap();
        store.complete(&p_complete, &json!({"ok": true})).unwrap();
        // Idempotent second complete() call must keep compacted hashes intact.
        store.complete(&p_complete, &json!({"ok": true})).unwrap();

        let rec = store.get(&p_complete.id).unwrap().unwrap();
        assert_eq!(rec.plan.version, "ver-op-plan-complete");
        assert_eq!(rec.plan.files.len(), 1);
        let exec_data = &rec.plan.execution.as_ref().unwrap().data;
        assert_eq!(exec_data["rows"][0]["vid"], "v1");
        assert_eq!(exec_data["optional_rule"]["key"], "k1");
        assert_eq!(exec_data["optional_restore"]["vids"][0], "v1");
        assert_eq!(exec_data["job_updates"][0]["vid"], "v1");
        let docs = exec_data["documents"].as_array().unwrap();
        assert_eq!(docs.len(), 2);
        assert!(docs[0].get("before").is_none() && docs[0].get("after").is_none());
        assert_eq!(docs[0]["name"], "watermarks/results.json");
        assert_eq!(docs[0]["before_hash"], json!(hash(&json!("{\"huge\":1}"))));
        assert_eq!(docs[0]["after_hash"], json!(hash(&json!("{\"huge\":2}"))));
        assert_eq!(docs[0]["compacted"], true);
        assert!(docs[1]["before_hash"].is_null());
        assert_eq!(docs[1]["after_hash"], json!(hash(&json!("{\"created\":true}"))));

        let p_rb = make_plan("op-plan-rb", "archive");
        store.admit(&p_rb, json!({"ok": true})).unwrap();
        store
            .rolled_back(&p_rb.id, &Error::conflict("rolled back test"))
            .unwrap();
        let rb_rec = store.get(&p_rb.id).unwrap().unwrap();
        let rb_docs = rb_rec.plan.execution.unwrap().data["documents"]
            .as_array()
            .unwrap()
            .clone();
        assert!(rb_docs[0].get("before").is_none());
        assert!(rb_docs[0].get("after").is_none());
        assert_eq!(rb_docs[0]["compacted"], true);

        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unit1_schema_v10_previews_enqueue_reject_and_startup_sweep() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-v10-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base,
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };

        // 1. Fresh DB enables PRAGMA auto_vacuum = 2 (INCREMENTAL), journal_size_limit, and user_version = SCHEMA_VERSION (11).
        let mut store = Store::start(&config).unwrap();
        let auto_vacuum: i64 = store
            .db
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        let version: i64 = store
            .db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        let wal_limit: i64 = store
            .db
            .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
            .unwrap();
        assert_eq!(auto_vacuum, 2);
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(wal_limit, 33_554_432);

        let make_plan = |id: &str, action: &str, version: &str| Plan {
            id: id.into(),
            request: crate::model::Request {
                id: id.into(),
                action: action.into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: None,
                target_folder: None,
                payload: None,
            },
            version: version.into(),
            action: action.into(),
            person: "Alice".into(),
            target_person: String::new(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };

        // 2. previews table save/get/delete/TTL expiry & zero writes to operations.
        let prev_plan = make_plan("prev-1", "merge-person", "v1");
        store
            .save_preview(&prev_plan, Some(&json!({"scope": "Alice"})), 60)
            .unwrap();
        assert!(store.get("prev-1").unwrap().is_none());
        let st_prev = status(&config.state_db(), "prev-1").unwrap();
        assert_eq!(st_prev["status"], "not_started");
        assert_eq!(st_prev["phase"], "preview");
        let loaded = store.get_preview("prev-1").unwrap().unwrap();
        assert_eq!(loaded.action, "merge-person");
        assert_eq!(loaded.preconditions, Some(json!({"scope": "Alice"})));

        // Promoting a preview via enqueue_previewed_apply inserts status='queued' in operations.
        assert_eq!(
            enqueue_previewed_apply(
                &config.state_db(),
                "prev-1",
                &hash(&prev_plan.request),
                "v1"
            )
            .unwrap(),
            Some(EnqueueOutcome::Enqueued {
                promoted_from_preview: false
            })
        );
        assert_eq!(store.get("prev-1").unwrap().unwrap().status, "queued");
        assert!(store.reject("prev-1", &OperationError::from_error(&Error::conflict("drift"))).unwrap());
        assert!(store.get_preview("prev-1").unwrap().is_none());

        let expired_plan = make_plan("prev-exp", "merge-person", "v1");
        store
            .db
            .execute(
                "INSERT INTO previews(id,action,request_hash,plan,created_at,expires_at) VALUES('prev-exp','merge-person','h',?,1,1)",
                [serde_json::to_string(&expired_plan).unwrap()],
            )
            .unwrap();
        assert!(store.get_preview("prev-exp").unwrap().is_none());
        assert_eq!(store.cleanup_expired_previews().unwrap(), 1);
        store.delete_preview("prev-1").unwrap();
        assert!(store.get_preview("prev-1").unwrap().is_none());

        // 3. enqueue_idempotent: insert, duplicate, promote from not_started, mismatch conflict.
        let q1 = make_plan("op-q1", "review-delete", "");
        let r_hash = hash(&q1.request);
        assert_eq!(
            enqueue_idempotent(&config.state_db(), "op-q1", &r_hash, &q1).unwrap(),
            EnqueueOutcome::Enqueued {
                promoted_from_preview: false
            }
        );
        assert_eq!(
            enqueue_idempotent(&config.state_db(), "op-q1", &r_hash, &q1).unwrap(),
            EnqueueOutcome::AlreadyInFlight {
                status: "queued".into()
            }
        );
        assert_eq!(
            enqueue_idempotent(&config.state_db(), "op-q1", "other-hash", &q1)
                .unwrap_err()
                .status,
            409
        );

        // 4. reject persists structured error_detail and refuses to overwrite running/complete rows.
        let op_err = OperationError::from_error(&Error::conflict("源文件已被移走").at("/tmp/a.mp4"))
            .with_vid(Some("vid-1".into()));
        assert!(store.reject("op-q1", &op_err).unwrap());
        let rec = store.get("op-q1").unwrap().unwrap();
        assert_eq!(rec.status, "rejected");
        assert_eq!(rec.error_detail, Some(op_err.clone()));
        let status_json = status(&config.state_db(), "op-q1").unwrap();
        assert_eq!(status_json["status"], "rejected");
        assert_eq!(status_json["io_state"], "idle");
        assert_eq!(status_json["operation_error"]["vid"], "vid-1");

        let running_plan = make_plan("op-running", "review-delete", "v1");
        store.admit(&running_plan, json!({"ok": true})).unwrap();
        assert!(!store.reject("op-running", &op_err).unwrap());

        // 5. Restart sweeps leftover queued rows -> rejected(interrupted_before_start, retryable=true).
        let q2 = make_plan("op-q2", "review-delete", "");
        let q2_hash = hash(&q2.request);
        enqueue_idempotent(&config.state_db(), "op-q2", &q2_hash, &q2).unwrap();
        drop(store);

        let reopened = Store::start(&config).unwrap();
        let rec2 = reopened.get("op-q2").unwrap().unwrap();
        assert_eq!(rec2.status, "rejected");
        let detail2 = rec2.error_detail.unwrap();
        assert_eq!(detail2.code, "interrupted_before_start");
        assert!(detail2.retryable);
        assert_eq!(reopened.get("op-running").unwrap().unwrap().status, "recovery_needed");
        drop(reopened);

        // 6. Simulate v9 DB upgrade -> v10 preserves rows and adds previews + error_detail.
        let v9_root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-v9-upgrade-{}", uuid::Uuid::new_v4()));
        let v9_cfg = Config {
            base: v9_root.join("base"),
            media: v9_root.join("media"),
            ledger: v9_root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        fs::create_dir_all(v9_cfg.state_dir()).unwrap();
        {
            let v9_conn = Connection::open(v9_cfg.state_db()).unwrap();
            v9_conn
                .execute_batch(
                    "CREATE TABLE operations (
                       id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, plan TEXT NOT NULL,
                       status TEXT NOT NULL, phase TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0,
                       evidence TEXT, result TEXT, error TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                     );
                     CREATE TABLE authority (singleton INTEGER PRIMARY KEY CHECK(singleton=1), identity TEXT NOT NULL);
                     CREATE TABLE gates (id TEXT PRIMARY KEY, evidence TEXT NOT NULL);
                     CREATE TABLE fences (id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, version TEXT);
                     CREATE TABLE steps (
                       operation_id TEXT NOT NULL REFERENCES operations(id), revision INTEGER NOT NULL,
                       phase TEXT NOT NULL, evidence TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       PRIMARY KEY(operation_id,revision)
                     );
                     CREATE TABLE review_sessions(id TEXT PRIMARY KEY, expires INTEGER NOT NULL, snapshot TEXT NOT NULL);
                     CREATE TABLE review_deliveries(token TEXT PRIMARY KEY, session TEXT NOT NULL, vid TEXT NOT NULL, evidence TEXT NOT NULL, FOREIGN KEY(session) REFERENCES review_sessions(id) ON DELETE CASCADE);
                     INSERT INTO operations(id,request_hash,plan,status,phase) VALUES('legacy-1','h','{\"action\":\"archive\"}','complete','complete');
                     PRAGMA user_version=9;",
                )
                .unwrap();
        }
        let upgraded = Store::start(&v9_cfg).unwrap();
        assert_eq!(
            upgraded
                .db
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let legacy_status: String = upgraded
            .db
            .query_row("SELECT status FROM operations WHERE id='legacy-1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(legacy_status, "complete");
        assert!(upgraded.cleanup_expired_previews().is_ok());
        drop(upgraded);
        fs::remove_dir_all(v9_root).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn test_config(root: &Path) -> Config {
        Config {
            base: root.join("base"),
            media: root.join("media"),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        }
    }

    fn explain_query_plan(
        conn: &Connection,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params, |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn has_operations_error_detail_column(conn: &Connection) -> bool {
        let mut stmt = conn.prepare("PRAGMA table_info(operations)").unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            if row.get::<_, String>(1).ok().as_deref() == Some("error_detail") {
                return true;
            }
        }
        false
    }

    #[test]
    fn upgrade_from_authentic_item87_v10_to_v11_preserves_rows_enables_previews_and_keeps_indexed_plans() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-v10-to-v11-{}", uuid::Uuid::new_v4()));
        let cfg = test_config(&root);
        fs::create_dir_all(cfg.state_dir()).unwrap();
        fs::create_dir_all(&cfg.media).unwrap();

        {
            let v10_conn = Connection::open(cfg.state_db()).unwrap();
            v10_conn
                .execute_batch(
                    "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                     CREATE TABLE operations (
                       id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, plan TEXT NOT NULL,
                       status TEXT NOT NULL, phase TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0,
                       evidence TEXT, result TEXT, error TEXT,
                       created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                     );
                     CREATE TABLE authority (singleton INTEGER PRIMARY KEY CHECK(singleton=1), identity TEXT NOT NULL);
                     CREATE TABLE gates (id TEXT PRIMARY KEY, evidence TEXT NOT NULL);
                     CREATE TABLE fences (id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, version TEXT);
                     CREATE TABLE steps (
                       operation_id TEXT NOT NULL REFERENCES operations(id), revision INTEGER NOT NULL,
                       phase TEXT NOT NULL, evidence TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       PRIMARY KEY(operation_id,revision)
                     );
                     CREATE TABLE review_sessions(id TEXT PRIMARY KEY, expires INTEGER NOT NULL, snapshot TEXT NOT NULL);
                     CREATE TABLE review_deliveries(token TEXT PRIMARY KEY, session TEXT NOT NULL, vid TEXT NOT NULL, evidence TEXT NOT NULL, FOREIGN KEY(session) REFERENCES review_sessions(id) ON DELETE CASCADE);
                     CREATE TABLE operation_file_moves (
                       vid TEXT NOT NULL, operation_id TEXT NOT NULL, op_rowid INTEGER NOT NULL, file_index INTEGER NOT NULL,
                       PRIMARY KEY(vid, operation_id, file_index)
                     );
                     CREATE INDEX review_delivery_session ON review_deliveries(session,vid);
                     CREATE INDEX idx_operations_status ON operations(status,created_at,id);
                     CREATE INDEX idx_operations_complete_action ON operations(json_extract(plan,'$.action')) WHERE status='complete';
                     CREATE INDEX idx_operations_complete_review_session ON operations(json_extract(plan,'$.request.payload.review_session')) WHERE status='complete';
                     CREATE INDEX idx_operations_archive_action ON operations(created_at DESC) WHERE json_extract(plan,'$.action') IN ('archive','auto-archive');
                     CREATE INDEX idx_operations_person_batch ON operations(json_extract(plan,'$.action'), created_at, id) WHERE json_extract(plan,'$.action')='person-batch';
                     CREATE INDEX idx_op_file_moves_vid ON operation_file_moves(vid, op_rowid DESC, file_index);",
                )
                .unwrap();

            for i in 0..200 {
                v10_conn
                    .execute(
                        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,'h','{\"action\":\"processing-result\",\"files\":[]}','complete','complete')",
                        [format!("op-pr-{i}")],
                    )
                    .unwrap();
            }
            let move_plan = json!({
                "id": "op-v10-move",
                "request": {"id": "op-v10-move", "action": "archive", "person": "Alice", "files": [], "filename": ""},
                "version": "ver-v10",
                "action": "archive",
                "person": "Alice",
                "target_person": "",
                "files": [{"vids": ["vid-v10"], "src": "/m/in.mp4", "dst": "/m/out.mp4", "size": 10, "version": "fv"}],
                "total_bytes": 10,
                "directories": [],
                "ledger_version": "",
                "metadata_version": ""
            });
            v10_conn
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES('op-v10-move','hm',?,'complete','complete','{\"ok\":true}')",
                    [move_plan.to_string()],
                )
                .unwrap();
            let move_rowid: i64 = v10_conn
                .query_row("SELECT rowid FROM operations WHERE id='op-v10-move'", [], |r| r.get(0))
                .unwrap();
            v10_conn
                .execute(
                    "INSERT INTO operation_file_moves(vid, operation_id, op_rowid, file_index) VALUES('vid-v10', 'op-v10-move', ?, 0)",
                    [move_rowid],
                )
                .unwrap();
            let batch_plan = json!({
                "id": "batch-v10",
                "request": {"id": "batch-v10", "action": "person-batch", "person": "", "files": [], "filename": ""},
                "version": "ver-b10",
                "action": "person-batch",
                "person": "",
                "target_person": "",
                "files": [],
                "total_bytes": 0,
                "directories": [],
                "ledger_version": "",
                "metadata_version": "",
                "execution": {
                    "scopes": [],
                    "failure_policy": "Rollback",
                    "stores": {"faces": false, "jobs": false, "ledger": false},
                    "data": {"plans": [{"id": "child-v10", "request": {"id": "child-v10", "action": "delete-person", "person": "Bob"}, "version": "vc10", "action": "delete-person", "person": "Bob", "target_person": "", "files": [], "total_bytes": 0, "directories": [], "ledger_version": "", "metadata_version": ""}]},
                    "result": {}
                }
            });
            v10_conn
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES('batch-v10','hb',?,'batch_running','batch_running','{\"ok\":false,\"recovery_needed\":true}')",
                    [batch_plan.to_string()],
                )
                .unwrap();
            v10_conn
                .execute_batch("ANALYZE; PRAGMA user_version=10;")
                .unwrap();
        }

        let mut upgraded = Store::start(&cfg).unwrap();
        assert_eq!(
            upgraded
                .db
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let wal_limit: i64 = upgraded
            .db
            .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
            .unwrap();
        assert_eq!(wal_limit, 33_554_432);

        let op_count: i64 = upgraded
            .db
            .query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(op_count, 202);
        let move_row: (String, String, i64) = upgraded
            .db
            .query_row(
                "SELECT vid, operation_id, file_index FROM operation_file_moves WHERE vid='vid-v10'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(move_row, ("vid-v10".into(), "op-v10-move".into(), 0));
        assert!(has_operations_error_detail_column(&upgraded.db));

        // Verify previews table & error_detail work after v10 -> v11 upgrade.
        let prev_plan = Plan {
            id: "prev-after-v10".into(),
            request: crate::model::Request {
                id: "prev-after-v10".into(),
                action: "move-files".into(),
                person: "Alice".into(),
                files: vec![],
                filename: String::new(),
                target_person: Some("Bob".into()),
                target_folder: None,
                payload: None,
            },
            version: "v-up".into(),
            action: "move-files".into(),
            person: "Alice".into(),
            target_person: "Bob".into(),
            files: vec![],
            total_bytes: 0,
            directories: vec![],
            ledger_version: String::new(),
            metadata_version: String::new(),
            execution: None,
        };
        upgraded
            .save_preview(&prev_plan, Some(&json!({"vids": ["vid-v10"]})), 60)
            .unwrap();
        assert!(upgraded.get_preview("prev-after-v10").unwrap().is_some());
        assert_eq!(
            enqueue_previewed_apply(
                &cfg.state_db(),
                "prev-after-v10",
                &hash(&prev_plan.request),
                "v-up"
            )
            .unwrap(),
            Some(EnqueueOutcome::Enqueued {
                promoted_from_preview: false
            })
        );
        let op_err = OperationError::from_error(&Error::conflict("drift")).with_vid(Some("vid-v10".into()));
        assert!(upgraded.reject("prev-after-v10", &op_err).unwrap());
        assert_eq!(
            upgraded.get("prev-after-v10").unwrap().unwrap().error_detail,
            Some(op_err)
        );

        let verify_eqp = explain_query_plan(
            &upgraded.db,
            crate::reference_relocation::VERIFY_ORIGIN_SQL,
            &[&"vid-v10"],
        );
        assert!(
            verify_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_op_file_moves_vid"))
                && !verify_eqp
                    .iter()
                    .any(|l| l.contains("SCAN o") || l.contains("SCAN operations") || l.contains("TEMP B-TREE")),
            "unexpected VERIFY_ORIGIN_SQL plan after v10->v11: {verify_eqp:?}"
        );

        let reject_eqp = explain_query_plan(
            &upgraded.db,
            crate::person_batch::REJECT_CHILD_SQL,
            &[&"child-v10"],
        );
        assert!(
            reject_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_operations_person_batch"))
                && !reject_eqp
                    .iter()
                    .any(|l| l.contains("SCAN o") || l.contains("SCAN operations")),
            "unexpected REJECT_CHILD_SQL plan after v10->v11: {reject_eqp:?}"
        );

        let recover_eqp = explain_query_plan(&upgraded.db, crate::person_batch::RECOVER_SQL, &[]);
        assert!(
            recover_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_operations_person_batch"))
                && !recover_eqp.iter().any(|l| l.contains("SCAN operations")),
            "unexpected RECOVER_SQL plan after v10->v11: {recover_eqp:?}"
        );

        let seed_eqp = explain_query_plan(&upgraded.db, crate::locks::SEED_PERSON_BATCH_SQL, &[]);
        assert!(
            seed_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_operations_person_batch"))
                && !seed_eqp
                    .iter()
                    .any(|l| l.contains("SCAN operations") || l.contains("TEMP B-TREE")),
            "unexpected SEED_PERSON_BATCH_SQL plan after v10->v11: {seed_eqp:?}"
        );

        assert!(crate::person_batch::reject_child(&upgraded, "child-v10").is_err());
        assert_eq!(
            crate::locks::ActiveLockRegistry::new()
                .seed_from_store(&upgraded)
                .unwrap(),
            1
        );

        // Verify downgrade refusal if schema > SCHEMA_VERSION (e.g. 12).
        drop(upgraded);
        {
            let future_conn = Connection::open(cfg.state_db()).unwrap();
            future_conn.execute_batch("PRAGMA user_version=12;").unwrap();
        }
        let err = match Store::start(&cfg) {
            Ok(_) => panic!("expected schema_version error on future schema=12"),
            Err(e) => e,
        };
        assert_eq!(err.status, 503);
        assert_eq!(err.code, "schema_version");
        {
            let check_conn = Connection::open(cfg.state_db()).unwrap();
            let ver: i64 = check_conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(ver, 12);
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn upgrade_from_legacy_v9_to_v10_to_v11_backfills_moves_and_enables_previews() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-v9-to-v11-{}", uuid::Uuid::new_v4()));
        let cfg = test_config(&root);
        fs::create_dir_all(cfg.state_dir()).unwrap();
        fs::create_dir_all(&cfg.media).unwrap();

        {
            let v9_conn = Connection::open(cfg.state_db()).unwrap();
            v9_conn
                .execute_batch(
                    "CREATE TABLE operations (
                       id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, plan TEXT NOT NULL,
                       status TEXT NOT NULL, phase TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0,
                       evidence TEXT, result TEXT, error TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                     );
                     CREATE TABLE authority (singleton INTEGER PRIMARY KEY CHECK(singleton=1), identity TEXT NOT NULL);
                     CREATE TABLE gates (id TEXT PRIMARY KEY, evidence TEXT NOT NULL);
                     CREATE TABLE fences (id TEXT PRIMARY KEY, request_hash TEXT NOT NULL, version TEXT);
                     CREATE TABLE steps (
                       operation_id TEXT NOT NULL REFERENCES operations(id), revision INTEGER NOT NULL,
                       phase TEXT NOT NULL, evidence TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                       PRIMARY KEY(operation_id,revision)
                     );
                     CREATE TABLE review_sessions(id TEXT PRIMARY KEY, expires INTEGER NOT NULL, snapshot TEXT NOT NULL);
                     CREATE TABLE review_deliveries(token TEXT PRIMARY KEY, session TEXT NOT NULL, vid TEXT NOT NULL, evidence TEXT NOT NULL, FOREIGN KEY(session) REFERENCES review_sessions(id) ON DELETE CASCADE);",
                )
                .unwrap();

            for i in 0..100 {
                v9_conn
                    .execute(
                        "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,'h','{\"action\":\"processing-result\",\"files\":[]}','complete','complete')",
                        [format!("op-v9-pr-{i}")],
                    )
                    .unwrap();
            }
            let move_plan = json!({
                "id": "op-v9-move",
                "request": {"id": "op-v9-move", "action": "archive", "person": "Alice", "files": [], "filename": ""},
                "version": "ver-v9",
                "action": "archive",
                "person": "Alice",
                "target_person": "",
                "files": [{"vids": ["vid-v9"], "src": "/m/in9.mp4", "dst": "/m/out9.mp4", "size": 20, "version": "fv9"}],
                "total_bytes": 20,
                "directories": [],
                "ledger_version": "",
                "metadata_version": ""
            });
            v9_conn
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES('op-v9-move','hm9',?,'complete','complete','{\"ok\":true}')",
                    [move_plan.to_string()],
                )
                .unwrap();
            let batch_plan = json!({
                "id": "batch-v9",
                "request": {"id": "batch-v9", "action": "person-batch", "person": "", "files": [], "filename": ""},
                "version": "ver-b9",
                "action": "person-batch",
                "person": "",
                "target_person": "",
                "files": [],
                "total_bytes": 0,
                "directories": [],
                "ledger_version": "",
                "metadata_version": "",
                "execution": {
                    "scopes": [],
                    "failure_policy": "Rollback",
                    "stores": {"faces": false, "jobs": false, "ledger": false},
                    "data": {"plans": [{"id": "child-v9", "request": {"id": "child-v9", "action": "delete-person", "person": "Bob"}, "version": "vc9", "action": "delete-person", "person": "Bob", "target_person": "", "files": [], "total_bytes": 0, "directories": [], "ledger_version": "", "metadata_version": ""}]},
                    "result": {}
                }
            });
            v9_conn
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase,result) VALUES('batch-v9','hb9',?,'complete','complete','{\"ok\":true}')",
                    [batch_plan.to_string()],
                )
                .unwrap();
            v9_conn.execute_batch("PRAGMA user_version=9;").unwrap();
        }

        let upgraded = Store::start(&cfg).unwrap();
        assert_eq!(
            upgraded
                .db
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let backfilled: (String, String, i64) = upgraded
            .db
            .query_row(
                "SELECT vid, operation_id, file_index FROM operation_file_moves WHERE vid='vid-v9'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(backfilled, ("vid-v9".into(), "op-v9-move".into(), 0));
        assert!(has_operations_error_detail_column(&upgraded.db));
        assert!(upgraded.cleanup_expired_previews().is_ok());

        let verify_eqp = explain_query_plan(
            &upgraded.db,
            crate::reference_relocation::VERIFY_ORIGIN_SQL,
            &[&"vid-v9"],
        );
        assert!(
            verify_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_op_file_moves_vid"))
                && !verify_eqp
                    .iter()
                    .any(|l| l.contains("SCAN o") || l.contains("SCAN operations") || l.contains("TEMP B-TREE")),
            "unexpected VERIFY_ORIGIN_SQL plan after v9->v10->v11: {verify_eqp:?}"
        );
        let reject_eqp = explain_query_plan(
            &upgraded.db,
            crate::person_batch::REJECT_CHILD_SQL,
            &[&"child-v9"],
        );
        assert!(
            reject_eqp.iter().any(|l| l.contains("SEARCH") && l.contains("idx_operations_person_batch"))
                && !reject_eqp
                    .iter()
                    .any(|l| l.contains("SCAN o") || l.contains("SCAN operations")),
            "unexpected REJECT_CHILD_SQL plan after v9->v10->v11: {reject_eqp:?}"
        );

        drop(upgraded);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fresh_db_initializes_at_v11_with_incremental_vacuum_and_wal_limit() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-fresh-v11-{}", uuid::Uuid::new_v4()));
        let cfg = test_config(&root);
        fs::create_dir_all(&cfg.base).unwrap();
        fs::create_dir_all(&cfg.media).unwrap();

        let store = Store::start(&cfg).unwrap();
        let version: i64 = store
            .db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        let auto_vacuum: i64 = store
            .db
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        let wal_limit: i64 = store
            .db
            .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(auto_vacuum, 2);
        assert_eq!(wal_limit, 33_554_432);

        for (kind, name) in [
            ("table", "previews"),
            ("table", "operation_file_moves"),
            ("index", "idx_previews_expires"),
            ("index", "idx_op_file_moves_vid"),
            ("index", "idx_operations_person_batch"),
        ] {
            let exists: bool = store
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2)",
                    params![kind, name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "expected {kind} {name} to exist on fresh v11 DB");
        }
        assert!(has_operations_error_detail_column(&store.db));

        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v11_direct_and_reviewed_file_moves_index_operation_file_moves_for_reference_relocation() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-store-v11-moves-{}", uuid::Uuid::new_v4()));
        let cfg = test_config(&root);
        let base = &cfg.base;
        let media = &cfg.media;

        fs::create_dir_all(base.join("processing")).unwrap();
        fs::create_dir_all(base.join("watermarks")).unwrap();
        fs::create_dir_all(base.join("external-profiles")).unwrap();
        fs::create_dir_all(media.join("pikpak/inbox")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Alice")).unwrap();
        fs::create_dir_all(media.join("pikpak/creators/Bob")).unwrap();
        fs::create_dir_all(media.join("pikpak/channels")).unwrap();

        let direct_src = media.join("pikpak/inbox/direct.mp4");
        let reviewed_src = media.join("pikpak/creators/Alice/reviewed.mp4");
        fs::write(&direct_src, b"direct-video-bytes").unwrap();
        fs::write(&reviewed_src, b"reviewed-video-bytes").unwrap();

        let direct_stat = fs::metadata(&direct_src).unwrap();
        let reviewed_stat = fs::metadata(&reviewed_src).unwrap();
        let direct_orig_id = identity(&direct_stat);
        let reviewed_orig_id = identity(&reviewed_stat);

        let faces = Connection::open(base.join("faces.db")).unwrap();
        faces
            .execute_batch(
                "CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT, collection TEXT);
                 CREATE TABLE faces (vid TEXT NOT NULL, emb BLOB, thumb TEXT);",
            )
            .unwrap();
        faces
            .execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES('vid-direct', ?, 'direct.mp4', ''), ('vid-reviewed', ?, 'reviewed.mp4', 'Alice')",
                params![
                    direct_src.to_string_lossy().as_ref(),
                    reviewed_src.to_string_lossy().as_ref(),
                ],
            )
            .unwrap();
        drop(faces);

        let peach = Connection::open(&cfg.ledger).unwrap();
        peach
            .execute_batch(include_str!("../../../tests/fixtures/peach-contract-schema.sql"))
            .unwrap();
        for (id, name, norm) in [(1i64, "Alice", "alice"), (2i64, "Bob", "bob")] {
            peach
                .execute(
                    "INSERT INTO entity(id,kind,canonical_name,normalized_name,metadata_json,created_at,updated_at)
                     VALUES(?,'creator',?,?,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                    params![id, name, norm],
                )
                .unwrap();
        }
        drop(peach);

        let pconn = crate::processing_scheduler::open_or_init(&cfg).unwrap();
        drop(pconn);

        for (rel, val) in [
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
            ("external-profiles/manual-links.json", json!({"version": 1, "source": "nv-pu-sa", "links": []})),
            ("external-profiles/reviewed-links.json", json!({"version": 1, "source": "nv-pu-sa", "links": []})),
            ("staging-origins.json", json!({})),
        ] {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, serde_json::to_string_pretty(&val).unwrap()).unwrap();
        }

        let mut engine = crate::engine::Engine::new(cfg.clone()).unwrap();

        // 1. DirectCommand move via queue-confirm -> archive-apply (execute_direct).
        let peach = rusqlite::Connection::open(&cfg.ledger).unwrap();
        peach.execute("INSERT INTO asset(location,path) VALUES('fixture',?)",
            [crate::metadata::win(&cfg, &direct_src.to_string_lossy())]).unwrap();
        let jobs = crate::processing_scheduler::open_or_init(&cfg).unwrap();
        jobs.execute(
            "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,batch_id,created_at,updated_at,data)
             VALUES(?,?,?, ?,?,'review','fixture',1,1,?)",
            rusqlite::params!["vid-direct", direct_src.to_string_lossy(), direct_src.file_name().unwrap().to_string_lossy(),
                direct_stat.len() as i64, crate::files::mtime_ns(&direct_stat), json!({"ready":true,"kind":"none"}).to_string()],
        ).unwrap();
        let page = crate::archive_api::execute(&mut engine, "review-page", json!({"vid":"vid-direct"})).unwrap();
        let row = page["rows"].as_array().unwrap().iter().find(|r| r["vid"] == "vid-direct").unwrap();
        let op_qc = uuid::Uuid::new_v4().to_string();
        crate::archive_api::execute(
            &mut engine,
            "queue-confirm",
            json!({
                "operation_id": op_qc,
                "vids": ["vid-direct"],
                "creator": "Alice",
                "source": "review",
                "review_session":page["session"], "review_tokens":{"vid-direct":row["review_token"]},
                "fingerprints": {
                    "vid-direct": {
                        "path": direct_src,
                        "size": direct_stat.len(),
                        "mtime_ns": crate::files::mtime_ns(&direct_stat)
                    }
                }
            }),
        )
        .unwrap();
        let arch_prev = crate::archive::preview(&cfg).unwrap();
        let op_direct = uuid::Uuid::new_v4().to_string();
        crate::archive_api::execute(
            &mut engine,
            "archive-apply",
            json!({
                "operation_id": op_direct,
                "vids": ["vid-direct"],
                "row_versions": {"vid-direct": arch_prev["row_versions"]["vid-direct"]}
            }),
        )
        .unwrap();

        let direct_dst = media.join("pikpak/creators/Alice/direct.mp4");
        assert!(direct_dst.is_file());
        let direct_idx_row: (String, i64) = engine
            .store
            .db
            .query_row(
                "SELECT operation_id, file_index FROM operation_file_moves WHERE vid='vid-direct'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(direct_idx_row, (op_direct.clone(), 0));
        let direct_current_id = identity(&fs::metadata(&direct_dst).unwrap());
        let direct_reloc = crate::reference_relocation::verify_origin(
            &cfg,
            &engine.store.db,
            &json!({
                "vid": "vid-direct",
                "source": direct_dst.to_string_lossy(),
                "origin": {
                    "path": direct_src.to_string_lossy(),
                    "dev": direct_orig_id["dev"],
                    "ino": direct_orig_id["ino"],
                    "size": direct_orig_id["size"],
                    "mtime_ns": direct_orig_id["mtime_ns"],
                },
                "current_identity": direct_current_id,
            }),
        )
        .unwrap();
        assert_eq!(direct_reloc["verified"], true);

        // 2. ReviewedCommand move via move-files preview -> apply.
        let op_reviewed = uuid::Uuid::new_v4().to_string();
        let move_req = crate::model::Request {
            id: op_reviewed.clone(),
            action: "move-files".into(),
            person: "Alice".into(),
            files: vec![crate::model::SelectedFile {
                vid: "vid-reviewed".into(),
                path: reviewed_src.to_string_lossy().into_owned(),
                version: crate::files::fingerprint(
                    &reviewed_src.to_string_lossy(),
                    &reviewed_stat,
                ),
            }],
            filename: String::new(),
            target_person: Some("Bob".into()),
            target_folder: None,
            payload: None,
        };
        let prev_val = engine.preview(move_req.clone()).unwrap();
        let prev_ver = prev_val["version"].as_str().unwrap().to_owned();
        engine.apply(move_req, prev_ver).unwrap();

        let reviewed_dst = media.join("pikpak/creators/Bob/reviewed.mp4");
        assert!(reviewed_dst.is_file());
        let reviewed_idx_row: (String, i64) = engine
            .store
            .db
            .query_row(
                "SELECT operation_id, file_index FROM operation_file_moves WHERE vid='vid-reviewed'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(reviewed_idx_row, (op_reviewed, 0));
        let reviewed_current_id = identity(&fs::metadata(&reviewed_dst).unwrap());
        let reviewed_reloc = crate::reference_relocation::verify_origin(
            &cfg,
            &engine.store.db,
            &json!({
                "vid": "vid-reviewed",
                "source": reviewed_dst.to_string_lossy(),
                "origin": {
                    "path": reviewed_src.to_string_lossy(),
                    "dev": reviewed_orig_id["dev"],
                    "ino": reviewed_orig_id["ino"],
                    "size": reviewed_orig_id["size"],
                    "mtime_ns": reviewed_orig_id["mtime_ns"],
                },
                "current_identity": reviewed_current_id,
            }),
        )
        .unwrap();
        assert_eq!(reviewed_reloc["verified"], true);

        // Under realistic complete-op cardinality + ANALYZE, SQLite must lead with idx_op_file_moves_vid.
        for i in 0..50 {
            engine
                .store
                .db
                .execute(
                    "INSERT INTO operations(id,request_hash,plan,status,phase) VALUES(?1,'h','{\"action\":\"processing-result\",\"files\":[]}','complete','complete')",
                    [format!("op-filler-{i}")],
                )
                .unwrap();
        }
        engine.store.db.execute_batch("ANALYZE;").unwrap();
        let verify_eqp = explain_query_plan(
            &engine.store.db,
            crate::reference_relocation::VERIFY_ORIGIN_SQL,
            &[&"vid-reviewed"],
        );
        assert!(
            verify_eqp
                .iter()
                .any(|l| l.contains("SEARCH m USING INDEX idx_op_file_moves_vid"))
                && !verify_eqp
                    .iter()
                    .any(|l| l.contains("SCAN o") || l.contains("SCAN operations") || l.contains("TEMP B-TREE")),
            "expected idx_op_file_moves_vid without SCAN/TEMP B-TREE in {verify_eqp:?}"
        );

        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }
}
