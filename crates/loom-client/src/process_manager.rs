//! Managed engine process supervision.
//!
//! The client owns the lifecycle of managed backends (initially vLLM):
//! start/stop/restart, crash recovery with backoff + quarantine, re-attach
//! across client restarts (a client *update* must not drop inference), and
//! log capture. Two launch modes:
//!
//! - **binary**: host python/venv (`python -m vllm.entrypoints.openai.api_server`
//!   or a `vllm` binary in PATH). Spawned children are awaited by a wait
//!   task (no zombies — the exit status feeds crash accounting); engines
//!   adopted after a client restart are not our children and are supervised
//!   via pid probing instead.
//! - **docker**: a generated docker-compose project per backend under
//!   `<config-dir>/managed/<id>/`. The compose project outlives the client
//!   process, so re-attach is just container inspection.
//!
//! Convergence model: each backend runtime has `desired_running`; a 2s
//! supervision loop observes reality and closes the gap. Manual API actions
//! flip `desired` (restart is a one-shot flag); crash recovery uses the same
//! path — there is exactly one writer of process state transitions.

use loom_core::config::{BackendConfig, ManagedConfig, ManagedMode};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Crash-restart ladder (indexed by consecutive crash count, clamped).
const BACKOFF_SECS: [u64; 4] = [5, 15, 60, 300];
/// Sliding window for quarantine accounting.
const CRASH_WINDOW: Duration = Duration::from_secs(600);
/// Crashes inside the window that trip quarantine.
const CRASH_QUARANTINE: usize = 5;
/// Grace period between SIGTERM/`compose stop` and SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(30);
/// Engine inside the docker container always binds this port; the host
/// port is a compose mapping.
const CONTAINER_PORT: u16 = 8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Stopped,
    Starting,
    Running,
    Stopping,
    Crashed,
    Backoff,
    Quarantined,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExitInfo {
    pub at_ms: u64,
    pub code: Option<i32>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcState {
    pub phase: Phase,
    pub desired_running: bool,
    pub pid: Option<u32>,
    pub container: Option<String>,
    pub started_at_ms: Option<u64>,
    pub restarts: u32,
    pub last_exit: Option<ExitInfo>,
    pub last_error: String,
    /// Hash of the ManagedConfig the *running process* was launched with.
    pub launched_hash: u64,
    /// Current config diverges from the launched one — edits never apply
    /// automatically, a manual restart is required.
    pub restart_required: bool,
    pub engine_port: u16,
}

impl Default for ProcState {
    fn default() -> Self {
        Self {
            phase: Phase::Stopped,
            desired_running: false,
            pid: None,
            container: None,
            started_at_ms: None,
            restarts: 0,
            last_exit: None,
            last_error: String::new(),
            launched_hash: 0,
            restart_required: false,
            engine_port: 0,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn config_hash(m: &ManagedConfig) -> u64 {
    use sha2::Digest;
    let raw = serde_json::to_vec(m).unwrap_or_default();
    let d = sha2::Sha256::digest(&raw);
    u64::from_le_bytes(d[..8].try_into().unwrap_or([0; 8]))
}

struct BackendRt {
    backend_id: String,
    cfg: RwLock<ManagedConfig>,
    st: RwLock<ProcState>,
    desired: AtomicBool,
    /// Serializes start/stop/restart and crash-recovery actions.
    op: tokio::sync::Mutex<()>,
    /// Written exactly once per launch by the wait task / docker observer.
    exit_slot: Mutex<Option<ExitInfo>>,
    crash_times: Mutex<VecDeque<Instant>>,
    backoff_until: Mutex<Option<Instant>>,
    /// One-shot restart request consumed by the supervision loop.
    restart_req: AtomicBool,
    cancel: CancellationToken,
}

impl BackendRt {
    fn snapshot(&self) -> ProcState {
        self.st.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn update<F: FnOnce(&mut ProcState)>(&self, f: F) {
        if let Ok(mut w) = self.st.write() {
            f(&mut w);
        }
    }

    fn cfg(&self) -> ManagedConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn take_exit(&self) -> Option<ExitInfo> {
        self.exit_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn clear_exit(&self) {
        *self.exit_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    runtimes: RwLock<HashMap<String, Arc<BackendRt>>>,
    http: reqwest::Client,
    cancel: CancellationToken,
    /// Fires on every state transition — capacity/inventory push trigger.
    changed: Arc<tokio::sync::Notify>,
}

impl ProcessManager {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            inner: Arc::new(Inner {
                dir: config_dir.join("managed"),
                runtimes: RwLock::new(HashMap::new()),
                http: reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap_or_default(),
                cancel: CancellationToken::new(),
                changed: Arc::new(tokio::sync::Notify::new()),
            }),
        }
    }

    pub fn shutdown(&self) {
        self.inner.cancel.cancel();
    }

    /// State-change notifier — the connector ties inventory pushes to this.
    pub fn changed(&self) -> Arc<tokio::sync::Notify> {
        self.inner.changed.clone()
    }

    fn backend_dir(&self, backend_id: &str) -> PathBuf {
        // Backend ids are uuid-shaped; sanitize defensively anyway.
        let safe: String = backend_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.inner.dir.join(safe)
    }

    pub fn dir_of(&self, backend_id: &str) -> PathBuf {
        self.backend_dir(backend_id)
    }

    /// Reconcile runtime set with config: create runtimes for newly managed
    /// backends, drop (and stop) removed/unmanaged ones, refresh configs.
    pub async fn sync_from_config(&self, backends: &[BackendConfig]) {
        let managed: Vec<&BackendConfig> = backends
            .iter()
            .filter(|b| b.enabled && b.managed.is_some())
            .collect();
        let wanted: std::collections::HashSet<String> =
            managed.iter().map(|b| b.id.clone()).collect();

        // Drop runtimes whose backend vanished or is no longer managed —
        // the engine is ours, so it gets stopped rather than orphaned.
        let doomed: Vec<String> = {
            let rts = self
                .inner
                .runtimes
                .read()
                .unwrap_or_else(|e| e.into_inner());
            rts.keys()
                .filter(|k| !wanted.contains(*k))
                .cloned()
                .collect()
        };
        for id in doomed {
            let rt = self
                .inner
                .runtimes
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(rt) = rt {
                info!(backend = %id, "managed backend removed from config — stopping engine");
                rt.cancel.cancel();
                rt.desired.store(false, Ordering::SeqCst);
                let _guard = rt.op.lock().await;
                stop_engine(&rt, &self.backend_dir(&id)).await;
                self.inner.changed.notify_one();
            }
        }

        for b in managed {
            let Some(m) = b.managed.clone() else { continue };
            let hash = config_hash(&m);
            let existing = {
                let rts = self
                    .inner
                    .runtimes
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                rts.get(&b.id).cloned()
            };
            if let Some(rt) = existing {
                let old_hash = config_hash(&rt.cfg());
                if old_hash != hash {
                    rt.update(|s| {
                        s.restart_required = s.launched_hash != hash && s.launched_hash != 0;
                    });
                    *rt.cfg.write().unwrap_or_else(|e| e.into_inner()) = m;
                    self.inner.changed.notify_one();
                }
                continue;
            }

            // New runtime — adopt an already-running engine (re-attach) or
            // converge toward autostart.
            let dir = self.backend_dir(&b.id);
            let rt = Arc::new(BackendRt {
                backend_id: b.id.clone(),
                cfg: RwLock::new(m.clone()),
                st: RwLock::new(ProcState::default()),
                desired: AtomicBool::new(false),
                op: tokio::sync::Mutex::new(()),
                exit_slot: Mutex::new(None),
                crash_times: Mutex::new(VecDeque::new()),
                backoff_until: Mutex::new(None),
                restart_req: AtomicBool::new(false),
                cancel: CancellationToken::new(),
            });
            rt.update(|s| s.engine_port = m.port);

            let attached = self.reattach(&rt, &dir, &m).await;
            // Operator/server power intent outranks autostart: the file is
            // written by start()/stop(), so a client restart converges to
            // the last explicit power state instead of briefly booting an
            // engine the operator deliberately stopped. No file = autostart.
            let initial_desired = attached || read_desired_power(&dir).unwrap_or(m.autostart);
            rt.desired.store(initial_desired, Ordering::SeqCst);
            rt.update(|s| s.desired_running = initial_desired);

            self.inner
                .runtimes
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(b.id.clone(), rt.clone());

            let pm = self.clone();
            let rt2 = rt.clone();
            tokio::spawn(async move {
                pm.supervise(rt2, dir).await;
            });
            info!(backend = %b.id, mode = %m.mode, autostart = m.autostart, reattached = attached, "managed backend registered");
        }
    }

    /// Adopt a live engine this client started before a restart/update.
    /// Returns true when a running process was adopted.
    async fn reattach(&self, rt: &Arc<BackendRt>, dir: &Path, m: &ManagedConfig) -> bool {
        match m.mode {
            ManagedMode::Binary => {
                let Some(meta) = read_state_file(dir) else {
                    return false;
                };
                if meta.pid == 0 || !group_alive(meta.pid) {
                    return false;
                }
                if !cmdline_matches(meta.pid, &meta.marker) {
                    debug!(backend = %rt.backend_id, pid = meta.pid, "pid alive but cmdline mismatch — not ours");
                    return false;
                }
                rt.update(|s| {
                    s.pid = Some(meta.pid);
                    s.launched_hash = meta.config_hash;
                    s.started_at_ms = Some(meta.started_at_ms);
                    s.phase = Phase::Starting; // until the first health probe
                    s.restart_required = meta.config_hash != config_hash(m);
                });
                info!(backend = %rt.backend_id, pid = meta.pid, "re-attached to running engine");
                true
            }
            ManagedMode::Docker => {
                let name = container_name(&rt.backend_id);
                match docker_inspect(&name).await {
                    Some(info) if info.running => {
                        rt.update(|s| {
                            s.container = Some(name.clone());
                            s.launched_hash = info.config_hash;
                            s.started_at_ms = Some(info.started_at_ms);
                            s.phase = Phase::Starting;
                            s.restart_required =
                                info.config_hash != config_hash(m) && info.config_hash != 0;
                        });
                        info!(backend = %rt.backend_id, container = %name, "re-attached to running container");
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    /// One supervision loop per backend: observe reality, converge desired.
    async fn supervise(&self, rt: Arc<BackendRt>, dir: PathBuf) {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = rt.cancel.cancelled() => break,
                _ = self.inner.cancel.cancelled() => break,
                _ = tick.tick() => {}
            }
            self.tick(&rt, &dir).await;
        }
    }

    async fn tick(&self, rt: &Arc<BackendRt>, dir: &Path) {
        // --- 0. desired flag → snapshot mirror ---------------------------
        let desired = rt.desired.load(Ordering::SeqCst);
        if rt.snapshot().desired_running != desired {
            rt.update(|s| s.desired_running = desired);
            self.inner.changed.notify_one();
        }

        // --- 1. one-shot restart request ---------------------------------
        if rt.restart_req.swap(false, Ordering::SeqCst) {
            let _guard = rt.op.lock().await;
            rt.crash_times
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            *rt.backoff_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if engine_alive(rt).await {
                rt.update(|s| s.phase = Phase::Stopping);
                self.inner.changed.notify_one();
                stop_engine(rt, dir).await;
            }
            rt.clear_exit();
            rt.update(|s| {
                s.phase = Phase::Stopped;
                s.pid = None;
                s.container = None;
                s.started_at_ms = None;
                s.restart_required = false;
            });
            self.inner.changed.notify_one();
        }

        // --- 2. observe ---------------------------------------------------
        let snap = rt.snapshot();
        let alive = engine_alive(rt).await;

        // --- 3. alive engine: starting vs running ------------------------
        if alive && matches!(snap.phase, Phase::Starting | Phase::Running) {
            let cfg = rt.cfg();
            let port = if snap.engine_port != 0 {
                snap.engine_port
            } else {
                cfg.port
            };
            let healthy = probe_engine(&self.inner.http, &cfg, port).await;
            let want = if healthy {
                Phase::Running
            } else {
                Phase::Starting
            };
            if snap.phase != want {
                rt.update(|s| s.phase = want);
                self.inner.changed.notify_one();
            }
        }

        // --- 4. unexpected death ------------------------------------------
        if !alive && matches!(snap.phase, Phase::Starting | Phase::Running) {
            let exit = rt.take_exit().unwrap_or(ExitInfo {
                at_ms: now_ms(),
                code: None,
                detail: "process exited".into(),
            });
            rt.clear_exit();
            cleanup_after_death(rt, dir).await;

            let restart = match rt.cfg().restart_policy.as_str() {
                "always" => true,
                "never" => false,
                // on-crash: restart unless the exit was clean
                _ => exit.code.unwrap_or(-1) != 0,
            };
            let mut crashes = rt.crash_times.lock().unwrap_or_else(|e| e.into_inner());
            crashes.push_back(Instant::now());
            while crashes.front().is_some_and(|t| t.elapsed() > CRASH_WINDOW) {
                crashes.pop_front();
            }
            let count = crashes.len();
            drop(crashes);

            let quarantined = count >= CRASH_QUARANTINE;
            let code = exit.code;
            rt.update(|s| {
                s.last_exit = Some(exit);
                s.pid = None;
                s.container = None;
                s.started_at_ms = None;
                s.phase = if quarantined {
                    Phase::Quarantined
                } else if restart && desired {
                    Phase::Backoff
                } else {
                    Phase::Crashed
                };
                if quarantined {
                    s.last_error = format!(
                        "{CRASH_QUARANTINE} crashes inside {}min — quarantined until manual start",
                        CRASH_WINDOW.as_secs() / 60
                    );
                }
            });
            if restart && desired && !quarantined {
                let idx = count.saturating_sub(1).min(BACKOFF_SECS.len() - 1);
                let wait = BACKOFF_SECS[idx];
                *rt.backoff_until.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Instant::now() + Duration::from_secs(wait));
                warn!(backend = %rt.backend_id, crashes = count, backoff_secs = wait, code = ?code, "engine crashed — restart with backoff");
            } else {
                warn!(backend = %rt.backend_id, code = ?code, quarantined, "engine exited");
            }
            self.inner.changed.notify_one();
        }

        // --- 5. converge up ------------------------------------------------
        let snap = rt.snapshot();
        let backoff_due = rt
            .backoff_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| Instant::now() < t);
        // Spawn only from states that semantically allow it:
        //  - Stopped: initial autostart, manual start, consumed restart request
        //  - Backoff: crash-recovery whose backoff has expired
        // Crashed is terminal — a manual start() is the only way out (it
        // resets the phase to Stopped); Quarantined likewise. Restart policy
        // already decided Backoff-vs-Crashed at death time, so no policy
        // check belongs here.
        if desired
            && !alive
            && matches!(snap.phase, Phase::Stopped | Phase::Backoff)
            && !backoff_due
        {
            let _guard = rt.op.lock().await;
            if rt.desired.load(Ordering::SeqCst) && !engine_alive(rt).await {
                rt.update(|s| {
                    s.phase = Phase::Starting;
                    s.started_at_ms = Some(now_ms());
                    s.last_error.clear();
                });
                self.inner.changed.notify_one();
                match start_engine(rt, dir).await {
                    Ok(()) => {
                        let hash = config_hash(&rt.cfg());
                        rt.update(|s| {
                            // every launch after the first counts as a restart
                            // (crash recovery, manual restart, backoff retry)
                            if s.launched_hash != 0 {
                                s.restarts = s.restarts.saturating_add(1);
                            }
                            s.launched_hash = hash;
                            s.restart_required = false;
                        });
                    }
                    Err(e) => {
                        warn!(backend = %rt.backend_id, error = %e, "engine spawn failed");
                        let mut crashes = rt.crash_times.lock().unwrap_or_else(|e| e.into_inner());
                        crashes.push_back(Instant::now());
                        while crashes.front().is_some_and(|t| t.elapsed() > CRASH_WINDOW) {
                            crashes.pop_front();
                        }
                        let count = crashes.len();
                        drop(crashes);
                        // Spawn failures count toward quarantine exactly like
                        // crashes: a config error (missing binary, broken
                        // compose) can never self-heal, and even a transient
                        // cause (docker daemon down) deserves a stopped
                        // operator-visible state after repeated failure
                        // rather than an infinite silent retry loop.
                        if count >= CRASH_QUARANTINE {
                            rt.update(|s| {
                                s.phase = Phase::Quarantined;
                                s.last_error = format!(
                                    "{CRASH_QUARANTINE} spawn failures inside {}min — quarantined until manual start (last: {e})",
                                    CRASH_WINDOW.as_secs() / 60,
                                );
                                s.started_at_ms = None;
                            });
                        } else {
                            let idx = count.saturating_sub(1).min(BACKOFF_SECS.len() - 1);
                            *rt.backoff_until.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(Instant::now() + Duration::from_secs(BACKOFF_SECS[idx]));
                            rt.update(|s| {
                                s.phase = Phase::Backoff;
                                s.last_error = e.to_string();
                                s.started_at_ms = None;
                            });
                        }
                    }
                }
                self.inner.changed.notify_one();
            }
        }

        // --- 6. converge down ----------------------------------------------
        if !desired && alive && snap.phase != Phase::Stopped {
            let _guard = rt.op.lock().await;
            if engine_alive(rt).await {
                rt.update(|s| s.phase = Phase::Stopping);
                self.inner.changed.notify_one();
                stop_engine(rt, dir).await;
                rt.clear_exit();
                rt.update(|s| {
                    s.phase = Phase::Stopped;
                    s.pid = None;
                    s.container = None;
                    s.started_at_ms = None;
                });
                self.inner.changed.notify_one();
            }
        }
    }

    // -------------------------------------------------------------------
    // Imperative API surface (local admin API)
    // -------------------------------------------------------------------

    pub async fn start(&self, backend_id: &str) -> Result<(), String> {
        let rt = self.rt(backend_id)?;
        // Manual start clears quarantine + backoff — the operator is in charge.
        rt.crash_times
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *rt.backoff_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
        rt.desired.store(true, Ordering::SeqCst);
        write_desired_power(&self.backend_dir(backend_id), true);
        rt.update(|s| {
            s.desired_running = true;
            if matches!(
                s.phase,
                Phase::Quarantined | Phase::Crashed | Phase::Backoff
            ) {
                s.phase = Phase::Stopped;
                s.last_error.clear();
            }
        });
        self.inner.changed.notify_one();
        Ok(())
    }

    pub async fn stop(&self, backend_id: &str) -> Result<(), String> {
        let rt = self.rt(backend_id)?;
        rt.desired.store(false, Ordering::SeqCst);
        write_desired_power(&self.backend_dir(backend_id), false);
        rt.update(|s| s.desired_running = false);
        self.inner.changed.notify_one();
        Ok(())
    }

    pub async fn restart(&self, backend_id: &str) -> Result<(), String> {
        let rt = self.rt(backend_id)?;
        rt.desired.store(true, Ordering::SeqCst);
        rt.update(|s| s.desired_running = true);
        rt.restart_req.store(true, Ordering::SeqCst);
        self.inner.changed.notify_one();
        Ok(())
    }

    pub fn state(&self, backend_id: &str) -> Option<ProcState> {
        let rts = self
            .inner
            .runtimes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        rts.get(backend_id).map(|rt| rt.snapshot())
    }

    pub fn states(&self) -> HashMap<String, ProcState> {
        let rts = self
            .inner
            .runtimes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        rts.iter().map(|(k, v)| (k.clone(), v.snapshot())).collect()
    }

    /// True when the backend is managed and its engine is intentionally or
    /// transiently down in a way that is *expected* — health probing must
    /// not circuit-break or recover in this state.
    pub fn is_expected_down(&self, backend_id: &str) -> bool {
        self.state(backend_id)
            .map(|s| {
                matches!(
                    s.phase,
                    Phase::Stopped
                        | Phase::Starting
                        | Phase::Backoff
                        | Phase::Quarantined
                        | Phase::Stopping
                )
            })
            .unwrap_or(false)
    }

    pub fn managed_model(&self, backend_id: &str) -> Option<String> {
        let rts = self
            .inner
            .runtimes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        rts.get(backend_id).map(|rt| rt.cfg().model)
    }

    fn rt(&self, backend_id: &str) -> Result<Arc<BackendRt>, String> {
        let rts = self
            .inner
            .runtimes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        rts.get(backend_id)
            .cloned()
            .ok_or_else(|| format!("backend '{backend_id}' is not managed"))
    }

    /// Log tail: binary mode reads the engine log file, docker mode asks
    /// compose. Local-only by design — never relayed server-side.
    pub async fn logs(&self, backend_id: &str, tail: usize) -> Result<Vec<String>, String> {
        let rt = self.rt(backend_id)?;
        let cfg = rt.cfg();
        let dir = self.backend_dir(backend_id);
        let tail = tail.clamp(1, 5000);
        match cfg.mode {
            ManagedMode::Binary => {
                let path = dir.join("engine.log");
                let raw = tokio::fs::read_to_string(&path)
                    .await
                    .map_err(|e| format!("read log: {e}"))?;
                let lines: Vec<String> = raw.lines().map(|l| l.to_string()).collect();
                let start = lines.len().saturating_sub(tail);
                Ok(lines[start..].to_vec())
            }
            ManagedMode::Docker => {
                let proj = project_name(backend_id);
                let out = tokio::process::Command::new("docker")
                    .args(["compose", "-p", &proj, "logs", "--no-color", "--tail"])
                    .arg(tail.to_string())
                    .current_dir(&dir)
                    .output()
                    .await
                    .map_err(|e| format!("docker compose logs: {e}"))?;
                let raw = String::from_utf8_lossy(&out.stdout).to_string()
                    + &String::from_utf8_lossy(&out.stderr);
                Ok(raw.lines().map(|l| l.to_string()).collect())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Observation helpers
// ---------------------------------------------------------------------------

/// Engine liveness. Binary mode: an occupied exit slot is authoritative for
/// self-spawned children (pid probing has a zombie window); re-attached
/// engines are not our children and probe cleanly. Docker: container state.
async fn engine_alive(rt: &Arc<BackendRt>) -> bool {
    let snap = rt.snapshot();
    if let Some(pid) = snap.pid {
        return group_alive(pid);
    }
    if let Some(name) = &snap.container {
        let info = docker_inspect(name).await;
        if let Some(i) = &info {
            if !i.running {
                // Mirror the exit into the slot once, like the binary wait task.
                let mut slot = rt.exit_slot.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(ExitInfo {
                        at_ms: now_ms(),
                        code: i.exit_code,
                        detail: "container exited".into(),
                    });
                }
            }
        }
        return info.map(|i| i.running).unwrap_or(false);
    }
    false
}

async fn cleanup_after_death(rt: &Arc<BackendRt>, dir: &Path) {
    let cfg = rt.cfg();
    match cfg.mode {
        ManagedMode::Binary => {
            let _ = std::fs::remove_file(dir.join("state.json"));
        }
        ManagedMode::Docker => {
            // Remove the dead container so the next `compose up` recreates
            // cleanly (dead containers with the same name block creation).
            let proj = project_name(&rt.backend_id);
            let _ = tokio::process::Command::new("docker")
                .args(["compose", "-p", &proj, "rm", "-f", "-s"])
                .current_dir(dir)
                .output()
                .await;
        }
    }
}

async fn probe_engine(http: &reqwest::Client, cfg: &ManagedConfig, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &cfg.host
    };
    let url = format!("http://{host}:{port}/health");
    matches!(http.get(&url).send().await, Ok(r) if r.status().is_success())
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // kill(pid, 0) probes existence without signaling.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// True while any member of the process group led by `pgid` exists.
/// Group-liveness is the correct engine-death signal: interpreters that
/// re-exec (macOS framework python!) or fork workers keep every descendant
/// inside the spawn-time process group, while the direct child pid we
/// recorded may itself be a short-lived wrapper.
#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    // EPERM means the group exists but is owned by someone else — for a
    // liveness probe that is still *alive* (standard kill(2) idiom).
    // ESRCH is the only "dead" answer; zombies count as alive until reaped,
    // which the wait task handles promptly for self-spawned children.
    let rc = unsafe { libc::kill(-(pgid as i32), 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn group_alive(pgid: u32) -> bool {
    pid_alive(pgid)
}

fn cmdline_matches(pid: u32, marker: &str) -> bool {
    if marker.is_empty() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) {
            return raw.contains(marker);
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
        {
            return String::from_utf8_lossy(&out.stdout).contains(marker);
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Binary mode
// ---------------------------------------------------------------------------

struct StateFile {
    pid: u32,
    config_hash: u64,
    started_at_ms: u64,
    marker: String,
}

fn read_state_file(dir: &Path) -> Option<StateFile> {
    let raw = std::fs::read_to_string(dir.join("state.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(StateFile {
        pid: v["pid"].as_u64()? as u32,
        config_hash: v["config_hash"].as_u64().unwrap_or(0),
        started_at_ms: v["started_at_ms"].as_u64().unwrap_or(0),
        marker: v["marker"].as_str().unwrap_or("").to_string(),
    })
}

fn write_desired_power(dir: &Path, running: bool) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join("desired_power"), if running { "1" } else { "0" });
}

fn read_desired_power(dir: &Path) -> Option<bool> {
    match std::fs::read_to_string(dir.join("desired_power"))
        .ok()?
        .trim()
    {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn write_state_file(dir: &Path, sf: &StateFile) {
    let v = serde_json::json!({
        "pid": sf.pid,
        "config_hash": sf.config_hash,
        "started_at_ms": sf.started_at_ms,
        "marker": sf.marker,
    });
    let tmp = dir.join("state.json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join("state.json"));
    }
}

fn resolve_binary_argv(cfg: &ManagedConfig) -> Result<Vec<String>, String> {
    let args = cfg.engine_args(&cfg.host, cfg.port);
    if !cfg.python.is_empty() {
        let mut v = vec![
            cfg.python.clone(),
            "-m".into(),
            "vllm.entrypoints.openai.api_server".into(),
        ];
        v.extend(args);
        return Ok(v);
    }
    if which("vllm").is_some() {
        let mut v = vec!["vllm".into(), "serve".into()];
        v.extend(args);
        return Ok(v);
    }
    if which("python3").is_some() {
        let mut v = vec![
            "python3".into(),
            "-m".into(),
            "vllm.entrypoints.openai.api_server".into(),
        ];
        v.extend(args);
        return Ok(v);
    }
    Err("no vllm launcher found — configure managed.python (venv interpreter) or install vllm into PATH".into())
}

pub fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Docker mode
// ---------------------------------------------------------------------------

pub fn project_name(backend_id: &str) -> String {
    let short: String = backend_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    format!("loom-mb-{}", short.to_lowercase())
}

pub fn container_name(backend_id: &str) -> String {
    project_name(backend_id)
}

struct ContainerInfo {
    running: bool,
    config_hash: u64,
    started_at_ms: u64,
    exit_code: Option<i32>,
}

async fn docker_inspect(name: &str) -> Option<ContainerInfo> {
    let out = tokio::process::Command::new("docker")
        .args(["inspect", "--format", "{{json .}}", name])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let running = v["State"]["Running"].as_bool().unwrap_or(false);
    let hash = v["Config"]["Labels"]["loom.cfghash"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let started = v["State"]["StartedAt"].as_str().unwrap_or("");
    let started_at_ms = chrono::DateTime::parse_from_rfc3339(started)
        .map(|t| t.timestamp_millis() as u64)
        .unwrap_or(0);
    let exit_code = v["State"]["ExitCode"].as_i64().map(|c| c as i32);
    Some(ContainerInfo {
        running,
        config_hash: hash,
        started_at_ms,
        exit_code,
    })
}

/// Compose project file — written as JSON (valid YAML, trivially correct
/// escaping for free). `restart: "no"`: restart authority stays with the
/// supervisor so both modes share one crash-accounting state machine.
fn compose_file(
    cfg: &ManagedConfig,
    hash: u64,
    backend_id: &str,
    hf_cache: &str,
    cache_root: &Path,
) -> serde_json::Value {
    let args = cfg.engine_args("0.0.0.0", CONTAINER_PORT);
    let devices = if cfg.gpu_ids.is_empty() {
        serde_json::json!([{"driver": "nvidia", "count": "all", "capabilities": ["gpu"]}])
    } else {
        serde_json::json!([{
            "driver": "nvidia",
            "device_ids": cfg.gpu_ids.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
            "capabilities": ["gpu"],
        }])
    };
    // JIT-compile caches (FlashInfer/Triton/vLLM artifacts) persist across
    // container recreations — without them every engine restart recompiles
    // kernels for minutes. They live in the backend dir: isolated per
    // backend and cleaned up with it.
    let jc = |name: &str| format!("{}/{name}", cache_root.join("jit-cache").display());
    serde_json::json!({
        "services": {
            "engine": {
                "image": cfg.image,
                "container_name": container_name(backend_id),
                "command": args,
                "ports": [format!("{}:{}:{}", cfg.host, cfg.port, CONTAINER_PORT)],
                "volumes": [
                    format!("{hf_cache}:/root/.cache/huggingface"),
                    format!("{}:/root/.cache/vllm", jc("vllm")),
                    format!("{}:/root/.cache/flashinfer", jc("flashinfer")),
                    format!("{}:/root/.triton", jc("triton")),
                ],
                "ipc": "host",
                "environment": cfg.env,
                // vLLM pins host memory (cudaHostAlloc/mlock) and spawns deep
                // thread stacks — docker defaults are too small for big models.
                "ulimits": {
                    "memlock": {"soft": -1, "hard": -1},
                    "stack": {"soft": 67108864, "hard": 67108864},
                },
                "labels": {
                    "loom.managed": "true",
                    "loom.backend": backend_id,
                    "loom.cfghash": hash.to_string(),
                },
                "deploy": {
                    "resources": {
                        "reservations": {
                            "devices": devices,
                        }
                    }
                },
                "restart": "no",
            }
        }
    })
}

fn resolve_hf_cache(cfg: &ManagedConfig, dir: &Path) -> String {
    if !cfg.hf_cache.is_empty() {
        return cfg.hf_cache.clone();
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cand = PathBuf::from(home).join(".cache/huggingface");
        if cand.is_dir() {
            return cand.to_string_lossy().to_string();
        }
    }
    dir.join("hf-cache").to_string_lossy().to_string()
}

// ---------------------------------------------------------------------------
// Engine lifecycle
// ---------------------------------------------------------------------------

async fn start_engine(rt: &Arc<BackendRt>, dir: &Path) -> Result<(), String> {
    let cfg = rt.cfg();
    if cfg.port == 0 {
        return Err("managed.port must be an explicit port".into());
    }
    cfg.validate()?;
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("create {}: {e}", dir.display()))?;
    match cfg.mode {
        ManagedMode::Binary => start_binary(rt, dir, &cfg).await,
        ManagedMode::Docker => start_docker(rt, dir, &cfg).await,
    }
}

#[cfg(unix)]
async fn start_binary(rt: &Arc<BackendRt>, dir: &Path, cfg: &ManagedConfig) -> Result<(), String> {
    let argv = resolve_binary_argv(cfg)?;

    // Log capture: stdout+stderr appended to engine.log, rotated at 2MB.
    let log_path = dir.join("engine.log");
    rotate_log(&log_path, 2 * 1024 * 1024);
    let logf = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("open log {}: {e}", log_path.display()))?;
    let logf2 = logf.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdout(Stdio::from(logf));
    cmd.stderr(Stdio::from(logf2));
    cmd.stdin(Stdio::null());
    cmd.current_dir(dir);
    // Own process group — stop signals the whole tree (vllm workers).
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    if !cfg.gpu_ids.is_empty() {
        let ids = cfg
            .gpu_ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        cmd.env("CUDA_VISIBLE_DEVICES", ids);
    }
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    cmd.kill_on_drop(false);

    let mut child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", argv[0]))?;
    let pid = child.id().unwrap_or(0);

    let hash = config_hash(cfg);
    write_state_file(
        dir,
        &StateFile {
            pid,
            config_hash: hash,
            started_at_ms: now_ms(),
            marker: cfg.model.clone(),
        },
    );
    rt.update(|s| {
        s.pid = Some(pid);
        s.container = None;
        s.engine_port = cfg.port;
    });
    rt.clear_exit();

    // Reap the child exactly once — an unreaped child becomes a zombie,
    // which would defeat pid-liveness probing (kill(pid,0) succeeds on
    // zombies). The wait task owns the handle outright; start is serialized
    // by the op lock, so no previous unconsumed child can exist here.
    let rt2 = rt.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        let info = ExitInfo {
            at_ms: now_ms(),
            code: status.as_ref().ok().and_then(|st| st.code()),
            detail: match &status {
                Ok(st) => format!("process exited: {st}"),
                Err(e) => format!("wait error: {e}"),
            },
        };
        *rt2.exit_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
    });

    info!(backend = %rt.backend_id, pid, "engine spawned (binary)");
    Ok(())
}

#[cfg(not(unix))]
async fn start_binary(rt: &Arc<BackendRt>, dir: &Path, cfg: &ManagedConfig) -> Result<(), String> {
    let _ = (rt, dir, cfg);
    Err("binary managed mode is only supported on unix".into())
}

fn rotate_log(path: &Path, cap: u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > cap {
            // Keep the tail end — cheap rotation without a second file.
            if let Ok(raw) = std::fs::read(path) {
                let keep = (cap / 2) as usize;
                let tail = if raw.len() > keep {
                    raw[raw.len() - keep..].to_vec()
                } else {
                    raw
                };
                let _ = std::fs::write(path, tail);
            }
        }
    }
}

async fn start_docker(rt: &Arc<BackendRt>, dir: &Path, cfg: &ManagedConfig) -> Result<(), String> {
    let hash = config_hash(cfg);
    let hf_cache = resolve_hf_cache(cfg, dir);
    if let Err(e) = std::fs::create_dir_all(&hf_cache) {
        warn!(path = %hf_cache, error = %e, "hf cache dir not creatable — continuing anyway");
    }
    for sub in ["jit-cache/vllm", "jit-cache/flashinfer", "jit-cache/triton"] {
        let _ = std::fs::create_dir_all(dir.join(sub));
    }
    let compose = compose_file(cfg, hash, &rt.backend_id, &hf_cache, dir);
    let raw = serde_json::to_vec_pretty(&compose).map_err(|e| e.to_string())?;
    tokio::fs::write(dir.join("docker-compose.yml"), raw)
        .await
        .map_err(|e| format!("write compose file: {e}"))?;

    let proj = project_name(&rt.backend_id);
    let out = tokio::process::Command::new("docker")
        .args(["compose", "-p", &proj, "up", "-d"])
        .current_dir(dir)
        .output()
        .await
        .map_err(|e| format!("spawn docker compose: {e} — is docker installed?"))?;
    if !out.status.success() {
        return Err(format!(
            "docker compose up failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    rt.update(|s| {
        s.container = Some(container_name(&rt.backend_id));
        s.pid = None;
        s.engine_port = cfg.port;
    });
    info!(backend = %rt.backend_id, project = %proj, "engine started (docker compose)");
    Ok(())
}

async fn stop_engine(rt: &Arc<BackendRt>, dir: &Path) {
    let snap = rt.snapshot();
    if let Some(pid) = snap.pid {
        stop_pid_tree(pid).await;
        let _ = std::fs::remove_file(dir.join("state.json"));
    }
    if snap.container.is_some() {
        let proj = project_name(&rt.backend_id);
        // compose stop (grace) then down; the project dir stays for logs.
        let _ = tokio::process::Command::new("docker")
            .args(["compose", "-p", &proj, "stop", "-t"])
            .arg(STOP_GRACE.as_secs().to_string())
            .current_dir(dir)
            .output()
            .await;
        let _ = tokio::process::Command::new("docker")
            .args(["compose", "-p", &proj, "down"])
            .current_dir(dir)
            .output()
            .await;
    }
}

#[cfg(unix)]
async fn stop_pid_tree(pid: u32) {
    // SIGTERM the process group, grace, then SIGKILL what survives.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if !group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
async fn stop_pid_tree(pid: u32) {
    let _ = pid;
}

// ---------------------------------------------------------------------------
// Environment detection (for the local UI)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ManagedDetect {
    pub supported: bool,
    pub reason: String,
    pub in_container: bool,
    pub docker_compose: bool,
    pub docker_version: String,
    /// The CLI existing is not enough — the daemon socket must be reachable
    /// (group membership!). When false, docker_error carries the why.
    pub docker_accessible: bool,
    pub docker_error: String,
    /// First port in the 8000..8030 scan that is free on the loopback bind —
    /// prefill for the wizard so users rarely think about ports at all.
    pub free_port: u16,
    pub vllm_binary: bool,
    pub python3: bool,
    pub default_image: String,
}

pub async fn detect() -> ManagedDetect {
    let in_container = Path::new("/.dockerenv").exists();
    let docker_version = match tokio::process::Command::new("docker")
        .args(["compose", "version", "--short"])
        .output()
        .await
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    };
    let docker_compose = !docker_version.is_empty();
    // CLI presence says nothing about daemon access — probe the socket.
    // `docker info` is the cheap canonical check; permission-denied on
    // /var/run/docker.sock is the classic missing-docker-group failure.
    let (docker_accessible, docker_error) = if docker_compose {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::process::Command::new("docker")
                .args(["info", "--format", "{{.ServerVersion}}"])
                .output(),
        )
        .await
        {
            Ok(Ok(o)) if o.status.success() => (true, String::new()),
            Ok(Ok(o)) => {
                let e = String::from_utf8_lossy(&o.stderr);
                let first = e.lines().next().unwrap_or("docker daemon unreachable");
                let hint = if e.contains("permission denied") {
                    format!("{first} — add the client user to the docker group: sudo usermod -aG docker $USER && restart the client service")
                } else {
                    first.to_string()
                };
                (false, hint)
            }
            _ => (
                false,
                "docker daemon probe timed out or failed to spawn".into(),
            ),
        }
    } else {
        (false, String::new())
    };
    let vllm_binary = which("vllm").is_some();
    let python3 = which("python3").is_some();
    let unix = cfg!(unix);
    let supported = !in_container && unix;
    let reason = if in_container {
        "client runs inside a container — managed engines are unsupported (no docker-in-docker / gpu passthrough)".into()
    } else if !unix {
        "managed engines require a unix host".into()
    } else {
        String::new()
    };
    // Cheap probe: first loopback port in the common engine range that
    // accepts a bind right now. Not a reservation — races are fine, the
    // wizard only uses it as a prefill.
    let mut free_port = 8000u16;
    for p in 8000..8030u16 {
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() {
            free_port = p;
            break;
        }
    }
    ManagedDetect {
        supported,
        reason,
        in_container,
        docker_compose,
        docker_version,
        docker_accessible,
        docker_error,
        free_port,
        vllm_binary,
        python3,
        default_image: "vllm/vllm-openai:v0.11.0".into(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn managed(python: &str, port: u16) -> ManagedConfig {
        ManagedConfig {
            mode: ManagedMode::Binary,
            autostart: true,
            model: "fake-model".into(),
            port,
            host: "127.0.0.1".into(),
            python: python.into(),
            image: "vllm/vllm-openai:v0.11.0".into(),
            gpu_ids: vec![],
            gpu_memory_utilization: 0.9,
            max_model_len: 0,
            extra_args: vec![],
            env: Default::default(),
            restart_policy: "on-crash".into(),
            hf_cache: String::new(),
            served_model_name: String::new(),
        }
    }

    #[test]
    fn validate_rejects_bad_configs() {
        let mut m = managed("", 8000);
        assert!(m.validate().is_ok());
        m.model = "  ".into();
        assert!(m.validate().unwrap_err().contains("model"));
        m = managed("relative/python", 8000);
        assert!(m.validate().unwrap_err().contains("absolute"));
        m = managed("", 8000);
        m.restart_policy = "sometimes".into();
        assert!(m.validate().unwrap_err().contains("restart_policy"));
    }

    #[test]
    fn validate_image_pinning() {
        let mut m = managed("", 8000);
        m.mode = ManagedMode::Docker;
        assert!(m.validate().is_ok(), "default pinned image passes");
        m.image = "vllm/vllm-openai".into();
        assert!(m.validate().unwrap_err().contains("pinned"));
        m.image = "vllm/vllm-openai:latest".into();
        assert!(m.validate().unwrap_err().contains("pinned"));
        m.image = "host:5000/img".into();
        assert!(
            m.validate().unwrap_err().contains("pinned"),
            "registry port is not a tag"
        );
        m.image = "host:5000/img:v1".into();
        assert!(m.validate().is_ok());
        m.image = "img@sha256:abc".into();
        assert!(m.validate().is_ok());
    }

    #[test]
    fn engine_args_shape() {
        let mut m = managed("", 8000);
        m.gpu_memory_utilization = 0.85;
        m.max_model_len = 4096;
        m.extra_args = vec!["--enable-prefix-caching".into()];
        let args = m.engine_args("0.0.0.0", 8000);
        let joined = args.join(" ");
        assert!(joined.contains("--model fake-model"));
        assert!(joined.contains("--host 0.0.0.0"));
        assert!(joined.contains("--port 8000"));
        assert!(joined.contains("--gpu-memory-utilization 0.85"));
        assert!(joined.contains("--max-model-len 4096"));
        assert!(joined.ends_with("--enable-prefix-caching"));
    }

    #[test]
    fn compose_file_structure() {
        let mut m = managed("", 8100);
        m.mode = ManagedMode::Docker;
        m.gpu_ids = vec![1, 2];
        m.env.insert("HF_TOKEN".into(), "secret".into());
        let c = compose_file(&m, 42, "abcdef12-xxxx", "/hf", Path::new("/tmp/mb-test"));
        let svc = &c["services"]["engine"];
        assert_eq!(svc["image"].as_str().unwrap(), m.image);
        assert_eq!(svc["container_name"].as_str().unwrap(), "loom-mb-abcdef12");
        assert_eq!(svc["ports"][0].as_str().unwrap(), "127.0.0.1:8100:8000");
        assert_eq!(svc["restart"].as_str().unwrap(), "no");
        assert_eq!(svc["ipc"].as_str().unwrap(), "host");
        assert_eq!(svc["labels"]["loom.cfghash"].as_str().unwrap(), "42");
        assert_eq!(svc["environment"]["HF_TOKEN"].as_str().unwrap(), "secret");
        let devs = &svc["deploy"]["resources"]["reservations"]["devices"][0];
        assert_eq!(devs["device_ids"][0].as_str().unwrap(), "1");
        assert_eq!(devs["device_ids"][1].as_str().unwrap(), "2");
        let cmd: Vec<&str> = svc["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(cmd.contains(&"--model"));
        assert!(cmd.contains(&"fake-model"));
        // container always binds 0.0.0.0:8000 internally
        let port_idx = cmd.iter().position(|a| *a == "--port").unwrap();
        assert_eq!(cmd[port_idx + 1], "8000");
        // vLLM runtime requirements: memlock for pinned memory, big stacks
        assert_eq!(svc["ulimits"]["memlock"]["soft"].as_i64().unwrap(), -1);
        assert_eq!(svc["ulimits"]["stack"]["soft"].as_i64().unwrap(), 67108864);
        // JIT caches persist across container recreation (per-backend isolated)
        let vols: Vec<&str> = svc["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(vols.iter().any(|v| v.contains("jit-cache/flashinfer")));
        assert!(vols.iter().any(|v| v.contains("jit-cache/triton")));
        assert!(vols.iter().any(|v| v.contains("jit-cache/vllm")));
        assert!(vols.iter().any(|v| v.starts_with("/hf:")));
    }

    #[test]
    fn compose_file_all_gpus_when_unset() {
        let mut m = managed("", 8100);
        m.mode = ManagedMode::Docker;
        let c = compose_file(&m, 1, "abcdef12", "/hf", Path::new("/tmp/mb-test"));
        let devs = &c["services"]["engine"]["deploy"]["resources"]["reservations"]["devices"][0];
        assert_eq!(devs["count"].as_str().unwrap(), "all");
        assert!(devs.get("device_ids").is_none());
    }

    #[test]
    fn config_hash_stable_and_sensitive() {
        let m = managed("", 8000);
        assert_eq!(config_hash(&m), config_hash(&m));
        let mut m2 = m.clone();
        m2.max_model_len = 1;
        assert_ne!(config_hash(&m), config_hash(&m2));
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(project_name("abcdef12-3456"), "loom-mb-abcdef12");
        // non-alphanumerics are stripped, result is lowercase
        assert!(project_name("ABCD EF12").starts_with("loom-mb-"));
    }

    // -----------------------------------------------------------------------
    // Lifecycle integration — a fake engine script standing in for vllm.
    // -----------------------------------------------------------------------
    #[cfg(unix)]
    mod lifecycle {
        use super::super::*;
        use loom_core::config::BackendType;

        const FAKE_ENGINE: &str = r#"#!/usr/bin/env python3
import sys, time, threading, signal
from http.server import BaseHTTPRequestHandler, HTTPServer

port = 8000
args = sys.argv[1:]
for i, a in enumerate(args):
    if a == "--port" and i + 1 < len(args):
        port = int(args[i + 1])

class H(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200 if self.path == "/health" else 404)
        self.end_headers()
    def log_message(self, *a):
        pass

srv = HTTPServer(("127.0.0.1", port), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
print("fake engine up", flush=True)
while True:
    time.sleep(0.5)
"#;

        fn write_fake(dir: &Path) -> PathBuf {
            let p = dir.join("fake_engine.py");
            std::fs::write(&p, FAKE_ENGINE).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        }

        fn free_port() -> u16 {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        }

        fn managed_bin(python: &str, port: u16, autostart: bool) -> ManagedConfig {
            ManagedConfig {
                mode: ManagedMode::Binary,
                autostart,
                model: "fake-model".into(),
                port,
                host: "127.0.0.1".into(),
                python: python.into(),
                image: "vllm/vllm-openai:v0.11.0".into(),
                gpu_ids: vec![],
                gpu_memory_utilization: 0.0,
                max_model_len: 0,
                extra_args: vec![],
                env: Default::default(),
                restart_policy: "on-crash".into(),
                hf_cache: String::new(),
                served_model_name: String::new(),
            }
        }

        fn backend(id: &str, m: ManagedConfig) -> BackendConfig {
            BackendConfig {
                id: id.into(),
                name: "t".into(),
                backend_type: BackendType::Vllm,
                endpoint: format!("http://127.0.0.1:{}", m.port),
                api_key: String::new(),
                deployments: vec![],
                enabled: true,
                remote: false,
                api_version: String::new(),
                health_interval_secs: 15,
                managed: Some(m),
            }
        }

        async fn wait_phase(pm: &ProcessManager, id: &str, want: Phase, secs: u64) -> ProcState {
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                let st = pm.state(id).expect("runtime exists");
                if st.phase == want {
                    return st;
                }
                assert!(
                    Instant::now() < deadline,
                    "phase never became {:?} (stuck at {:?}, err: {})",
                    want,
                    st.phase,
                    st.last_error
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        #[tokio::test]
        async fn binary_start_run_stop() {
            let dir = tempfile::tempdir().unwrap();
            let fake = write_fake(dir.path());
            let port = free_port();
            let id = uuid::Uuid::new_v4().to_string();
            let pm = ProcessManager::new(dir.path());
            let b = backend(&id, managed_bin(fake.to_str().unwrap(), port, true));
            pm.sync_from_config(&[b]).await;

            // autostart → engine comes up and health-probes to Running
            let st = wait_phase(&pm, &id, Phase::Running, 20).await;
            assert!(st.pid.unwrap_or(0) > 0);
            let pid = st.pid.unwrap();

            // stop → process group terminates
            pm.stop(&id).await.unwrap();
            let st = wait_phase(&pm, &id, Phase::Stopped, 20).await;
            assert!(st.pid.is_none());
            assert!(!pid_alive(pid));
            pm.shutdown();
        }

        #[tokio::test]
        async fn binary_crash_restarts_with_backoff() {
            let dir = tempfile::tempdir().unwrap();
            let fake = write_fake(dir.path());
            let port = free_port();
            let id = uuid::Uuid::new_v4().to_string();
            let pm = ProcessManager::new(dir.path());
            let b = backend(&id, managed_bin(fake.to_str().unwrap(), port, true));
            pm.sync_from_config(&[b]).await;

            let st = wait_phase(&pm, &id, Phase::Running, 20).await;
            let pid = st.pid.unwrap();
            // external kill — an unexpected crash of the whole engine tree
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };

            // backoff (5s) then restart → running again with a NEW pid.
            // NB: waiting for Running directly is racy (the phase still IS
            // Running until detection) — wait for the pid to actually change.
            let deadline = Instant::now() + Duration::from_secs(40);
            let st2 = loop {
                let st = pm.state(&id).expect("runtime exists");
                if st.phase == Phase::Running && st.pid.is_some() && st.pid != Some(pid) {
                    break st;
                }
                assert!(
                    Instant::now() < deadline,
                    "engine never came back with a new pid (phase {:?})",
                    st.phase
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            assert!(st2.restarts >= 1);
            pm.stop(&id).await.unwrap();
            wait_phase(&pm, &id, Phase::Stopped, 20).await;
            pm.shutdown();
        }

        #[tokio::test]
        async fn reattach_after_manager_restart() {
            let dir = tempfile::tempdir().unwrap();
            let fake = write_fake(dir.path());
            let port = free_port();
            let id = uuid::Uuid::new_v4().to_string();
            let m = managed_bin(fake.to_str().unwrap(), port, true);
            let b = backend(&id, m.clone());

            // first client generation: engine comes up
            let pm1 = ProcessManager::new(dir.path());
            pm1.sync_from_config(std::slice::from_ref(&b)).await;
            let st = wait_phase(&pm1, &id, Phase::Running, 20).await;
            let pid = st.pid.unwrap();
            // client "restarts": supervision stops, the engine survives
            pm1.shutdown();

            // second generation: must adopt rather than respawn
            let pm2 = ProcessManager::new(dir.path());
            pm2.sync_from_config(std::slice::from_ref(&b)).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let st2 = pm2.state(&id).expect("runtime exists");
            assert_eq!(st2.pid, Some(pid), "same engine process adopted");
            assert!(st2.desired_running, "adopted engines imply desired=running");
            wait_phase(&pm2, &id, Phase::Running, 20).await;

            pm2.stop(&id).await.unwrap();
            wait_phase(&pm2, &id, Phase::Stopped, 20).await;
            pm2.shutdown();
        }

        #[tokio::test]
        async fn restart_policy_never_stays_crashed() {
            let dir = tempfile::tempdir().unwrap();
            let fake = write_fake(dir.path());
            let port = free_port();
            let id = uuid::Uuid::new_v4().to_string();
            let mut m = managed_bin(fake.to_str().unwrap(), port, true);
            m.restart_policy = "never".into();
            let pm = ProcessManager::new(dir.path());
            let b = backend(&id, m);
            pm.sync_from_config(&[b]).await;

            let st = wait_phase(&pm, &id, Phase::Running, 20).await;
            unsafe { libc::kill(-(st.pid.unwrap() as i32), libc::SIGKILL) };
            let st = wait_phase(&pm, &id, Phase::Crashed, 20).await;
            assert!(st.last_exit.is_some());
            // and it must not come back on its own
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(pm.state(&id).unwrap().phase, Phase::Crashed);
            pm.shutdown();
        }
    }
}
