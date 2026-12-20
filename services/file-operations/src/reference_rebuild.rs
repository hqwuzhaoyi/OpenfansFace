//! Debounced background face-reference rebuild scheduler.
//! Coalesces bursts of archive/unarchive confirmations with a 15s trailing debounce
//! and a 60s max-wait ceiling so continuous human review does not rebuild `references.npz`
//! on every single confirmation while guaranteeing bounded staleness.
use crate::{
    config::Config,
    engine::Engine,
    model::{Error, Result},
    processing_scheduler,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const DEFAULT_DEBOUNCE_MS: u64 = 15_000;
pub const DEFAULT_MAX_WAIT_MS: u64 = 60_000;

fn configured_u64(key: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

#[derive(Debug, Clone)]
pub struct DebounceWindow {
    pub debounce: Duration,
    pub max_wait: Duration,
    pub pending: bool,
    pub first_pending_at: Option<Instant>,
    pub last_event_at: Option<Instant>,
    pub stopped: bool,
}

impl DebounceWindow {
    pub fn new(debounce: Duration, max_wait: Duration) -> Self {
        Self {
            debounce,
            max_wait: max_wait.max(debounce),
            pending: false,
            first_pending_at: None,
            last_event_at: None,
            stopped: false,
        }
    }

    pub fn notify_at(&mut self, now: Instant) {
        if !self.pending {
            self.pending = true;
            self.first_pending_at = Some(now);
        }
        self.last_event_at = Some(now);
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.pending {
            return None;
        }
        let trailing = self.last_event_at? + self.debounce;
        let max_deadline = self.first_pending_at? + self.max_wait;
        Some(trailing.min(max_deadline))
    }

    pub fn is_ready_at(&self, now: Instant) -> bool {
        self.next_deadline().is_some_and(|d| now >= d)
    }

    pub fn drain_ready_at(&mut self, now: Instant) -> bool {
        if !self.is_ready_at(now) {
            return false;
        }
        self.pending = false;
        self.first_pending_at = None;
        self.last_event_at = None;
        true
    }
}

pub struct ReferenceRebuildWake {
    state: Mutex<DebounceWindow>,
    cv: Condvar,
}

impl ReferenceRebuildWake {
    pub fn new() -> Arc<Self> {
        let debounce = Duration::from_millis(configured_u64(
            "REFERENCE_REBUILD_DEBOUNCE_MS",
            DEFAULT_DEBOUNCE_MS,
            0,
            300_000,
        ));
        let max_wait = Duration::from_millis(configured_u64(
            "REFERENCE_REBUILD_MAX_WAIT_MS",
            DEFAULT_MAX_WAIT_MS,
            0,
            600_000,
        ));
        Self::with_durations(debounce, max_wait)
    }

    pub fn with_durations(debounce: Duration, max_wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DebounceWindow::new(debounce, max_wait)),
            cv: Condvar::new(),
        })
    }

    pub fn notify(&self) {
        self.notify_at(Instant::now());
    }

    pub fn notify_at(&self, now: Instant) {
        let mut guard = self.state.lock().unwrap();
        guard.notify_at(now);
        self.cv.notify_all();
    }

    pub fn notify_stop(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.stopped = true;
        self.cv.notify_all();
    }

    pub fn wait_until_ready(&self, stop: &AtomicBool) -> bool {
        let mut guard = self.state.lock().unwrap();
        loop {
            if guard.stopped || stop.load(Ordering::Relaxed) {
                return false;
            }
            let now = Instant::now();
            if guard.drain_ready_at(now) {
                return true;
            }
            match guard.next_deadline() {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(now).min(Duration::from_millis(250));
                    let (next, _) = self.cv.wait_timeout(guard, wait).unwrap();
                    guard = next;
                }
                None => {
                    let (next, _) = self.cv.wait_timeout(guard, Duration::from_millis(250)).unwrap();
                    guard = next;
                }
            }
        }
    }
}

fn dispatch_publish_references(
    publisher: &crate::admission::AcceptedPublisher,
    staged: Value,
) -> Result<Value> {
    let (reply, wait) = tokio::sync::oneshot::channel();
    publisher
        .send(crate::Work {
            command: crate::Command::Metadata {
                command: "processing-publish-references".into(),
                body: staged,
            },
            reply,
            lock: None,
        })
        .map_err(|_| Error::new(503, "writer_busy", "执行队列已满或执行器不可用"))?;
    wait.blocking_recv()
        .map_err(|_| Error::new(503, "outcome_unknown", "参考特征发布回执未知"))?
}

fn trigger_reference_rebuild(
    config: &Config,
    worker: &crate::admission::Worker,
    stop: &AtomicBool,
) {
    if config.parity_root.is_some() || !worker.is_accepting() || stop.load(Ordering::Relaxed) {
        return;
    }
    let compute_url = std::env::var("PROCESSING_COMPUTE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(compute_url) = compute_url else {
        return;
    };
    let preview_engine = match Engine::open_preview(config.clone()) {
        Ok(engine) => engine,
        Err(_) => return,
    };
    let ref_state = match processing_scheduler::reference_state(&preview_engine) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("debounced reference_state skipped: {}", err.error);
            return;
        }
    };
    if ref_state["valid"].as_bool() == Some(true) || stop.load(Ordering::Relaxed) {
        return;
    }
    let input_v = ref_state["input_version"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if input_v.is_empty() {
        return;
    }
    let timeout = Duration::from_millis(configured_u64(
        "REFERENCE_REBUILD_HTTP_TIMEOUT_MS",
        30_000,
        1_000,
        120_000,
    ));
    let resp = match processing_scheduler::http_post_json_with_timeout(
        &compute_url,
        "/v1/compute/references",
        &json!({
            "base": config.base.to_string_lossy(),
            "root": config.media.to_string_lossy(),
            "input_version": input_v,
            "state": ref_state,
        }),
        timeout,
        Some(stop),
    ) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("debounced /v1/compute/references skipped: {err}");
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let staged = &resp["result"];
    if !staged["staged_path"].is_string() {
        return;
    }
    let Ok(publisher) = worker.begin_publisher() else {
        return;
    };
    if let Err(err) = dispatch_publish_references(&publisher, staged.clone()) {
        eprintln!("debounced processing-publish-references failed: {}", err.error);
    }
}

pub fn spawn_reference_rebuild_worker(
    config: Config,
    worker: crate::admission::Worker,
    wake: Arc<ReferenceRebuildWake>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("reference-rebuild-debouncer".into())
        .spawn(move || {
            while wake.wait_until_ready(&stop) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                trigger_reference_rebuild(&config, &worker, &stop);
            }
        })
        .expect("start reference rebuild debouncer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_enforces_15s_trailing_and_60s_max_wait() {
        assert_eq!(DEFAULT_DEBOUNCE_MS, 15_000);
        assert_eq!(DEFAULT_MAX_WAIT_MS, 60_000);

        let t0 = Instant::now();
        let mut win = DebounceWindow::new(
            Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            Duration::from_millis(DEFAULT_MAX_WAIT_MS),
        );

        // Single event at t=0 fires at t=15s
        win.notify_at(t0);
        assert_eq!(win.next_deadline(), Some(t0 + Duration::from_secs(15)));
        assert!(!win.is_ready_at(t0 + Duration::from_secs(14)));
        assert!(win.is_ready_at(t0 + Duration::from_secs(15)));

        // Trailing reset: notify at t=0, then t=10s -> fires at t=25s (not 15s)
        let mut burst = DebounceWindow::new(
            Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            Duration::from_millis(DEFAULT_MAX_WAIT_MS),
        );
        burst.notify_at(t0);
        burst.notify_at(t0 + Duration::from_secs(10));
        assert_eq!(burst.next_deadline(), Some(t0 + Duration::from_secs(25)));
        assert!(!burst.is_ready_at(t0 + Duration::from_secs(20)));
        assert!(burst.is_ready_at(t0 + Duration::from_secs(25)));

        // Continuous burst every 10s hits the 60s max wait ceiling!
        let mut continuous = DebounceWindow::new(
            Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            Duration::from_millis(DEFAULT_MAX_WAIT_MS),
        );
        for step in [0u64, 10, 20, 30, 40, 50, 55] {
            continuous.notify_at(t0 + Duration::from_secs(step));
        }
        assert_eq!(continuous.next_deadline(), Some(t0 + Duration::from_secs(60)));
        assert!(!continuous.is_ready_at(t0 + Duration::from_secs(59)));
        assert!(continuous.drain_ready_at(t0 + Duration::from_secs(60)));
        assert!(!continuous.pending);
    }

    #[test]
    fn wake_coalesces_burst_and_fires_once() {
        let wake = ReferenceRebuildWake::with_durations(
            Duration::from_millis(60),
            Duration::from_millis(180),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let fires = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_bg = wake.clone();
        let stop_bg = stop.clone();
        let fires_bg = fires.clone();
        let handle = std::thread::spawn(move || {
            while wake_bg.wait_until_ready(&stop_bg) {
                fires_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        for _ in 0..5 {
            wake.notify();
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fires.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::Relaxed);
        wake.notify_stop();
        handle.join().unwrap();
    }
}
