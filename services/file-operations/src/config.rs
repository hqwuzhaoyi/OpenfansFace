use crate::model::{Error, Result};
use std::{env, path::PathBuf};

#[derive(Clone)]
pub struct Config {
    pub base: PathBuf,
    pub media: PathBuf,
    pub ledger: PathBuf,
    pub bind: String,
    pub token: Option<String>,
    pub fixture: Option<PathBuf>,
    pub parity_root: Option<PathBuf>,
}
impl Config {
    pub fn from_env() -> Result<Self> {
        fn required(name: &str) -> Result<PathBuf> {
            let value = env::var(name)
                .map_err(|_| Error::new(503, "configuration", format!("缺少配置 {name}")))?;
            Ok(std::fs::canonicalize(value)?)
        }
        fn optional_file(name: &str) -> Result<PathBuf> {
            let value = env::var(name)
                .map_err(|_| Error::new(503, "configuration", format!("缺少配置 {name}")))?;
            Ok(std::fs::canonicalize(&value).unwrap_or_else(|_| PathBuf::from(value)))
        }
        let config = Self {
            base: required("FACES_BASE")?,
            media: required("MEDIA2_ROOT")?,
            ledger: optional_file("PEACH_LEDGER_PATH")?,
            bind: env::var("FILE_OPERATIONS_BIND").unwrap_or("127.0.0.1:8930".into()),
            token: env::var("FILE_OPERATIONS_RUST_TOKEN").ok(),
            parity_root: env::var("FILE_OPERATIONS_PARITY_ROOT")
                .ok()
                .map(std::fs::canonicalize)
                .transpose()?,
            fixture: env::var("FILE_OPERATIONS_FIXTURE_ROOT")
                .ok()
                .map(std::fs::canonicalize)
                .transpose()?,
        };
        if !config.base.is_dir() || !config.media.is_dir() {
            return Err(Error::new(
                503,
                "configuration",
                "本地状态目录和媒体根目录必须已存在",
            ));
        }
        // Remote binding is an explicit authenticated deployment decision.
        let address: std::net::SocketAddr = config
            .bind
            .parse()
            .map_err(|_| Error::new(503, "configuration", "监听地址无效"))?;
        if !address.ip().is_loopback() && config.token.as_deref().is_none_or(str::is_empty) {
            return Err(Error::new(
                503,
                "configuration",
                "非本机监听必须配置访问令牌",
            ));
        }
        if let Some(root) = &config.fixture
            && (root.parent() != Some(std::fs::canonicalize("/tmp")?.as_path())
                || !root
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("face-admin-person-fileops-")
                || config.base != root.join("base")
                || config.media != root.join("media")
                || config.ledger != root.join("ledger.db")
                || crate::control::read(
                    &root.join(".fileops-fixture"),
                    crate::control::MARKER_LIMIT,
                )?
                .unwrap_or_default()
                    != "person file operations"
                || !address.ip().is_loopback())
        {
            return Err(Error::new(
                503,
                "configuration",
                "故障注入只允许完整位于 /tmp 的标记隔离夹具",
            ));
        }
        if let Some(root) = &config.parity_root {
            // Parity reads consistent disposable backups, never live SQLite/WAL files.
            // An existing authority is rejected even if its lock happens to be free.
            if config.base != root.join("base")
                || config.ledger != root.join("ledger.db")
                || config.media.starts_with(root)
                || root.starts_with(&config.media)
                || config.fixture.is_some()
                || std::fs::read_to_string(root.join(".fileops-parity"))?
                    != "isolated sqlite backups"
                || root.join("state").exists()
                || config.base.join("file-operations-rust").exists()
                || !address.ip().is_loopback()
            {
                return Err(Error::new(
                    503,
                    "parity_configuration",
                    "只读对照要求独立备份、全新状态和本机监听；不能复制执行权威",
                ));
            }
            crate::db::configure_parity(root.clone())?;
        }
        Ok(config)
    }
    pub fn require_writer(&self) -> Result<()> {
        if self.parity_root.is_some() {
            return Err(Error::new(
                403,
                "read_only_parity",
                "只读对照不允许执行、发布或恢复",
            ));
        }
        Ok(())
    }
    pub fn creators(&self) -> PathBuf {
        self.media.join("pikpak/creators")
    }
    pub fn channels(&self) -> PathBuf {
        self.media.join("pikpak/channels")
    }
    pub fn jav(&self) -> PathBuf {
        self.media.join("jav")
    }
    pub fn state_dir(&self) -> PathBuf {
        self.parity_root
            .as_ref()
            .map(|p| p.join("state"))
            .unwrap_or_else(|| self.base.join("file-operations-rust"))
    }
    pub fn state_db(&self) -> PathBuf {
        self.state_dir().join("operations.sqlite3")
    }
    pub fn review_sessions_db(&self) -> PathBuf {
        self.state_dir().join("review-sessions.sqlite3")
    }
}
