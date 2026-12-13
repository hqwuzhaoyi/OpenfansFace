use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub type Result<T> = std::result::Result<T, Error>;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPhase {
    Admitted,
    Filesystem,
    Metadata,
    FacesDb,
    ProcessingDb,
    PeachLedger,
    Finalizing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationError {
    pub http_status: u16,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicting_op_id: Option<String>,
    pub retryable: bool,
}

#[allow(dead_code)]
impl OperationError {
    pub fn from_error(err: &Error) -> Self {
        let retryable = matches!(
            err.code.as_str(),
            "writer_busy"
                | "storage_unavailable"
                | "database_unavailable"
                | "interrupted_before_start"
                | "unavailable"
        );
        Self {
            http_status: err.status,
            code: err.code.clone(),
            message: err.error.clone(),
            path: err.path.clone(),
            vid: None,
            conflicting_op_id: None,
            retryable,
        }
    }

    pub fn with_vid(mut self, vid: Option<String>) -> Self {
        self.vid = vid;
        self
    }

    pub fn with_conflicting_op_id(mut self, conflicting_op_id: Option<String>) -> Self {
        self.conflicting_op_id = conflicting_op_id;
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn to_error(&self) -> Error {
        Error {
            code: self.code.clone(),
            error: self.message.clone(),
            status: self.http_status,
            path: self.path.clone(),
            step: None,
            mutation_outcome: None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OperationState {
    Queued { queued_at: String },
    Rejected { error: OperationError },
    Cancelled { at: String },
    Running { phase: ExecutionPhase, completed: u32, total: u32 },
    Complete { result: Value },
    RollingBack { error: OperationError },
    RolledBack { error: OperationError },
    Failed { error: OperationError },
    RecoveryNeeded { error: OperationError, phase: ExecutionPhase },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    pub code: String,
    pub error: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_outcome: Option<Box<str>>,
}
impl Error {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            error: message.into(),
            path: None,
            step: None,
            mutation_outcome: None,
        }
    }
    pub fn at(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
    pub fn during(mut self, step: impl Into<String>) -> Self {
        self.step = Some(step.into());
        self
    }
    pub fn ambiguous_mutation(mut self) -> Self {
        self.mutation_outcome = Some("unknown".into());
        self
    }
    pub fn mutation(e: std::io::Error) -> Self {
        let ambiguous = [
            rustix::io::Errno::IO,
            rustix::io::Errno::STALE,
            rustix::io::Errno::TIMEDOUT,
        ]
        .iter()
        .any(|errno| e.raw_os_error() == Some(errno.raw_os_error()));
        let error = Self::from(e);
        if ambiguous {
            error.ambiguous_mutation()
        } else {
            error
        }
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(409, "stale_preview", message)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        let (status, code) = match e.kind() {
            std::io::ErrorKind::PermissionDenied => (403, "permission_denied"),
            std::io::ErrorKind::AlreadyExists => (409, "target_exists"),
            std::io::ErrorKind::NotFound => (409, "source_changed"),
            _ => (503, "storage_unavailable"),
        };
        Self::new(status, code, format!("文件存储操作失败：{e}"))
    }
}
impl From<rustix::io::Errno> for Error {
    fn from(e: rustix::io::Errno) -> Self {
        if e == rustix::io::Errno::LOOP || e == rustix::io::Errno::NOTDIR {
            return Self::new(409, "unsafe_path", "路径包含符号链接或非目录组件");
        }
        std::io::Error::from_raw_os_error(e.raw_os_error()).into()
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(503, "database_unavailable", format!("数据库操作失败：{e}"))
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::new(400, "invalid_request", format!("数据格式无效：{e}"))
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            Json(self),
        )
            .into_response()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SelectedFile {
    pub vid: String,
    pub path: String,
    pub version: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: String,
    pub action: String,
    pub person: String,
    #[serde(default)]
    pub files: Vec<SelectedFile>,
    #[serde(default)]
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(alias = "new_name")]
    pub target_person: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub mode: String,
    #[serde(default)]
    pub confirmation: Option<String>,
    pub request: Request,
    pub version: Option<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMove {
    pub vids: Vec<String>,
    pub src: String,
    pub dst: String,
    pub size: u64,
    pub version: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub request: Request,
    pub version: String,
    pub action: String,
    pub person: String,
    pub target_person: String,
    pub files: Vec<FileMove>,
    pub total_bytes: u64,
    pub directories: Vec<String>,
    pub ledger_version: String,
    pub metadata_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionIntent>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ScopeRoot {
    Person(String),
    Channel(String),
    Unorganized,
    Staging,
    Jav,
}
pub fn target_kind_str(value: &Value) -> &'static str {
    if value.as_str() == Some("channel") {
        "channel"
    } else {
        "creator"
    }
}
pub fn is_channel_row(row: &Value) -> bool {
    row["target_kind"].as_str() == Some("channel")
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveScope {
    pub source: ScopeRoot,
    pub destination: ScopeRoot,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum FailurePolicy {
    Rollback,
    ContinueUnchanged,
    /// Staged-byte disposal is irreversible; never run mover compensation.
    StopIrreversible,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedStores {
    pub faces: bool,
    pub jobs: bool,
    pub ledger: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionIntent {
    pub scopes: Vec<MoveScope>,
    pub failure_policy: FailurePolicy,
    pub stores: AffectedStores,
    pub data: Value,
    pub result: Value,
}
impl Plan {
    pub fn file(&self) -> &FileMove {
        &self.files[0]
    }
}
pub fn hash(value: &impl Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).expect("serializable intent"))
    )
}

/// Ask glibc to return freed heap pages to the OS after large snapshot/metadata passes.
/// Rate-limited to avoid excessive madvise syscalls on fast request bursts.
pub fn trim_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static LAST_TRIM_SEC: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let prev = LAST_TRIM_SEC.load(Ordering::Relaxed);
        if now.saturating_sub(prev) >= 5
            && LAST_TRIM_SEC
                .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            unsafe {
                libc::malloc_trim(0);
            }
        }
    }
}
pub fn validate_id(id: &str) -> Result<()> {
    let parsed = uuid::Uuid::parse_str(id)
        .map_err(|_| Error::new(400, "invalid_request", "操作编号无效"))?;
    if parsed.get_version_num() != 4
        || parsed.get_variant() != uuid::Variant::RFC4122
        || id.len() != 36
    {
        return Err(Error::new(400, "invalid_request", "操作编号必须是 UUID v4"));
    }
    Ok(())
}
pub fn final_result(plan: &Plan) -> Value {
    json!({"ok":true,"id":plan.id,"person":plan.person,"changed":plan.files.len(),"staged":false})
}

#[cfg(test)]
mod mutation_tests {
    use super::*;
    #[test]
    fn only_actual_ambiguous_write_errors_have_unknown_outcome() {
        for errno in [
            rustix::io::Errno::IO,
            rustix::io::Errno::STALE,
            rustix::io::Errno::TIMEDOUT,
        ] {
            assert!(Error::from(errno).mutation_outcome.is_none());
            let error = Error::mutation(std::io::Error::from_raw_os_error(errno.raw_os_error()));
            assert_eq!(error.mutation_outcome.as_deref(), Some("unknown"));
            let restored: Error =
                serde_json::from_value(serde_json::to_value(error).unwrap()).unwrap();
            assert_eq!(restored.mutation_outcome.as_deref(), Some("unknown"));
        }
        for errno in [
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::PERM,
            rustix::io::Errno::EXIST,
            rustix::io::Errno::NOENT,
        ] {
            assert!(
                Error::mutation(std::io::Error::from_raw_os_error(errno.raw_os_error()))
                    .mutation_outcome
                    .is_none()
            );
        }
        let old: Error = serde_json::from_value(
            json!({"code":"storage_unavailable","error":"old receipt","status":503,"path":null}),
        )
        .unwrap();
        assert!(old.mutation_outcome.is_none());
    }

    #[test]
    fn operation_state_and_error_roundtrip() {
        let err = OperationError::from_error(&Error::conflict("源文件已被移走").at("/tmp/a.mp4"))
            .with_vid(Some("vid-1".into()))
            .with_conflicting_op_id(Some("op-0".into()));
        assert_eq!(err.http_status, 409);
        assert_eq!(err.code, "stale_preview");
        assert!(!err.retryable);
        let state = OperationState::Rejected { error: err.clone() };
        let encoded = serde_json::to_value(&state).unwrap();
        assert_eq!(encoded["status"], "rejected");
        assert_eq!(encoded["error"]["vid"], "vid-1");
        assert_eq!(encoded["error"]["conflicting_op_id"], "op-0");
        let decoded: OperationState = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, state);

        let running = OperationState::Running {
            phase: ExecutionPhase::Metadata,
            completed: 1,
            total: 3,
        };
        let running_json = serde_json::to_value(&running).unwrap();
        assert_eq!(running_json["status"], "running");
        assert_eq!(running_json["phase"], "metadata");
        assert_eq!(
            serde_json::from_value::<OperationState>(running_json).unwrap(),
            running
        );
    }
}
