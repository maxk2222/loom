//! Shared configuration schemas (client TOML config, desired-state payload
//! pushed by the server, capacity models).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use crate::capability::{BackendType, Capabilities, SharingMode};

// ---------------------------------------------------------------------------
// Client local configuration (TOML file, editable via local admin API)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Human-readable workstation name shown in the dashboard.
    #[serde(default = "default_client_name")]
    pub name: String,

    /// Server base URL for the gRPC channel, e.g. https://loom.example.org:50051
    #[serde(default)]
    pub server_url: String,

    /// Connect to the central server at all. When false the workstation runs
    /// fully local — no gRPC session, no tier-2 sharing.
    #[serde(default = "default_true")]
    pub connect_enabled: bool,

    /// Device credential issued at enrollment.
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub device_credential: String,

    /// Priority (local) OpenAI API listener.
    #[serde(default)]
    pub local_api: LocalApiConfig,

    /// Inference backends and their deployments.
    #[serde(default)]
    pub backends: Vec<BackendConfig>,

    /// gRPC connector tuning.
    #[serde(default)]
    pub connector: ConnectorConfig,

    /// Whether this workstation participates in cluster sharing at all.
    #[serde(default)]
    pub sharing_enabled: bool,

    /// Local resource pressure limits: when system CPU/RAM exceed these,
    /// tier-2 admission gates close so local work always wins.
    #[serde(default)]
    pub pressure: PressureConfig,

    /// Updater.
    #[serde(default)]
    pub updater: UpdaterConfig,

    /// Self-healing on generation crashes: consecutive backend failures trip
    /// a per-deployment circuit breaker that reports `down` and attempts
    /// `unload → reload` with backoff before quarantining.
    #[serde(default)]
    pub recovery: RecoveryConfig,

    /// Desktop tray icon settings.
    #[serde(default)]
    pub tray: TrayConfig,

    /// Optional remote-config overrides pushed by the server (desired state).
    #[serde(default)]
    pub config_version: u64,
}

impl ClientConfig {
    /// Primary server URL for display/derivation (updater manifest base):
    /// `server_url` when set, else the first connector endpoint.
    pub fn primary_server_url(&self) -> &str {
        if !self.server_url.is_empty() {
            &self.server_url
        } else {
            self.connector
                .endpoints
                .first()
                .map(|e| e.url.as_str())
                .unwrap_or("")
        }
    }
}

fn default_client_name() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "loom-client".into())
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            name: default_client_name(),
            server_url: String::new(),
            connect_enabled: true,
            client_id: String::new(),
            device_credential: String::new(),
            local_api: LocalApiConfig::default(),
            backends: Vec::new(),
            connector: ConnectorConfig::default(),
            sharing_enabled: false,
            pressure: PressureConfig::default(),
            updater: UpdaterConfig::default(),
            recovery: RecoveryConfig::default(),
            tray: TrayConfig::default(),
            config_version: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalApiConfig {
    /// Bind address for the priority API + local admin UI.
    #[serde(default = "default_local_bind")]
    pub bind: String,
    /// Optional bearer token required on local API (empty = open on loopback).
    #[serde(default)]
    pub api_key: String,
    /// Optional local UI user (first-run setup wizard). Argon2 hash, not
    /// plaintext — when set, the UI signs in with username+password and gets
    /// a session cookie instead of needing the raw api_key.
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub user_hash: String,
    /// Set once the first-run auth wizard was completed or skipped — keeps it
    /// from showing on every start while the API stays open.
    #[serde(default)]
    pub setup_done: bool,
    /// Serve the embedded minimal UI at /ui.
    #[serde(default = "default_true")]
    pub serve_ui: bool,
}

fn default_local_bind() -> String {
    "127.0.0.1:8391".into()
}
fn default_true() -> bool {
    true
}

impl Default for LocalApiConfig {
    fn default() -> Self {
        Self {
            bind: default_local_bind(),
            api_key: String::new(),
            user_name: String::new(),
            user_hash: String::new(),
            setup_done: false,
            serve_ui: true,
        }
    }
}

/// One gRPC server endpoint. `endpoints` is tried in order — earlier
/// entries win (LAN/Tailscale first, public fallback last). `pki=false`
/// marks a credential-only path (e.g. Cloudflare tunnel → plaintext
/// listener): cert bootstrap/renewal and the CSR-in-Hello flow are skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorEndpoint {
    pub url: String,
    #[serde(default = "default_true")]
    pub pki: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorConfig {
    /// Heartbeat interval in seconds.
    #[serde(default = "default_hb")]
    pub heartbeat_secs: u64,
    /// Ordered server endpoints. Empty = single implicit endpoint built
    /// from the top-level `server_url` (pki on — classic behaviour).
    #[serde(default)]
    pub endpoints: Vec<ConnectorEndpoint>,
    /// TLS mode for the gRPC channel.
    #[serde(default)]
    pub tls: TlsMode,
    /// Path to a CA bundle to verify the server (empty = system roots).
    #[serde(default)]
    pub ca_cert_path: String,
    /// Client certificate + key for mTLS — required when the server runs
    /// with grpc_tls.client_ca_path set. Empty = automatic PKI: the client
    /// enrolls/renews certs via the server's bootstrap listener.
    #[serde(default)]
    pub client_cert_path: String,
    #[serde(default)]
    pub client_key_path: String,
    /// TLS bootstrap endpoint for cert issuance/renewal (server-auth only).
    /// Empty = derive from server_url with port+1.
    #[serde(default)]
    pub bootstrap_url: String,
}

fn default_hb() -> u64 {
    10
}

impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            heartbeat_secs: default_hb(),
            endpoints: Vec::new(),
            tls: TlsMode::Auto,
            ca_cert_path: String::new(),
            client_cert_path: String::new(),
            client_key_path: String::new(),
            bootstrap_url: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// TLS when URL scheme is https/grpcs, plaintext for http/grpc (dev).
    #[default]
    Auto,
    /// Always TLS.
    Require,
    /// Plaintext (dev/lab only).
    Off,
}

/// Local resource pressure thresholds. Disabled when `enabled` is false or
/// both percentages are 0. When breached, every non-private deployment's
/// tier-2 gate closes (`accepting` flips off so the server drains away) and
/// — with `unload_models` — idle deployments also unload their model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PressureConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// System CPU usage % that triggers the gate (0 = ignore CPU).
    #[serde(default)]
    pub cpu_pct: u8,
    /// System RAM usage % that triggers the gate (0 = ignore RAM).
    #[serde(default)]
    pub ram_pct: u8,
    /// Also unload models on idle deployments while the gate is closed.
    /// auto_load deployments re-warm automatically once pressure clears.
    #[serde(default)]
    pub unload_models: bool,
    /// Seconds pressure must stay below limits before gates reopen
    /// (hysteresis so the gate does not flap on noisy load).
    #[serde(default = "default_pressure_cooldown")]
    pub cooldown_secs: u64,
    /// GPU VRAM usage % above which `auto_load` skips warming — a deployment
    /// whose model would not fit anyway must not even try (0 = ignore).
    /// Not a tier-2 gate: only the warm-up path consults this.
    #[serde(default)]
    pub gpu_vram_pct: u8,
}

fn default_pressure_cooldown() -> u64 {
    30
}

impl Default for PressureConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cpu_pct: 0,
            ram_pct: 0,
            unload_models: false,
            cooldown_secs: default_pressure_cooldown(),
            gpu_vram_pct: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryConfig {
    /// Self-healing on generation crashes at all.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Consecutive crash-classified failures that trip the breaker.
    #[serde(default = "default_recovery_threshold")]
    pub failure_threshold: u32,
    /// Max seconds to wait for in-flight requests to drain before unloading
    /// anyway — on a crashed engine in-flight work fails regardless.
    #[serde(default = "default_idle_grace")]
    pub idle_grace_secs: u64,
    /// Backoff between reload attempts in seconds; the last value repeats.
    #[serde(default = "default_recovery_backoff")]
    pub backoff_secs: Vec<u64>,
    /// Reload attempts before quarantine.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// Retry cadence while quarantined — a manually repaired backend heals
    /// on its own without waiting for a client restart.
    #[serde(default = "default_quarantine_retry")]
    pub quarantine_retry_secs: u64,
}

fn default_recovery_threshold() -> u32 {
    3
}
fn default_idle_grace() -> u64 {
    30
}
fn default_recovery_backoff() -> Vec<u64> {
    vec![60, 300, 900]
}
fn default_max_attempts() -> u32 {
    5
}
fn default_quarantine_retry() -> u64 {
    3600
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            failure_threshold: default_recovery_threshold(),
            idle_grace_secs: default_idle_grace(),
            backoff_secs: default_recovery_backoff(),
            max_attempts: default_max_attempts(),
            quarantine_retry_secs: default_quarantine_retry(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdaterConfig {
    #[serde(default)]
    pub enabled: bool,
    /// "stable" | "beta"
    #[serde(default = "default_channel")]
    pub channel: String,
    /// Automatically apply updates when found (default: manual).
    #[serde(default)]
    pub auto_apply: bool,
    /// minisign public key (base64) used to verify release artifacts.
    /// Empty = built-in LOOM release key; set to pin your own signing key.
    #[serde(default)]
    pub public_key: String,
    /// HTTP base of the server's dashboard/API used to fetch the release
    /// manifest. Empty = derived from `server_url` (grpc port → http port).
    #[serde(default)]
    pub server_base: String,
}

fn default_channel() -> String {
    "stable".into()
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            channel: default_channel(),
            auto_apply: false,
            public_key: String::new(),
            server_base: String::new(),
        }
    }
}

/// One inference backend endpoint attached to this workstation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendConfig {
    /// Unique id — stable across restarts; generated once.
    pub id: String,
    /// Friendly name (unique per client).
    pub name: String,
    pub backend_type: BackendType,
    /// Base URL of the backend, e.g. http://127.0.0.1:11434
    pub endpoint: String,
    /// Optional API key for the backend itself.
    #[serde(default)]
    pub api_key: String,
    /// Deployments exposed through this backend.
    #[serde(default)]
    pub deployments: Vec<DeploymentConfig>,
    /// Enabled toggle.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Hosted/remote provider (OpenRouter, Groq, Azure, Anthropic, …): no own
    /// compute — auto-load warm-up and JIT keep-warm are skipped.
    #[serde(default)]
    pub remote: bool,
    /// Azure OpenAI only: api-version query param.
    #[serde(default = "default_api_version")]
    pub api_version: String,
    /// Health probe interval seconds.
    #[serde(default = "default_health")]
    pub health_interval_secs: u64,
    /// Process lifecycle management: when present, the client owns the
    /// engine process behind `endpoint` (start/stop/restart/crash recovery).
    /// Absent = external/unmanaged backend (the historical default).
    #[serde(default)]
    pub managed: Option<ManagedConfig>,
}

/// How a managed engine process is launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManagedMode {
    /// Host python/venv: `python -m vllm.entrypoints.openai.api_server` or
    /// a `vllm` binary found in PATH — supervised via pid file + re-attach.
    Binary,
    /// Generated docker-compose project under the client config dir —
    /// lifecycle via `docker compose`, state re-attached from compose.
    Docker,
}

impl std::fmt::Display for ManagedMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManagedMode::Binary => write!(f, "binary"),
            ManagedMode::Docker => write!(f, "docker"),
        }
    }
}

/// Process-lifecycle configuration for a client-managed inference engine
/// (initially vLLM). The backend's `endpoint` must match the engine's
/// loopback address — the UI derives it from `port` automatically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedConfig {
    pub mode: ManagedMode,
    /// Start the engine together with the client.
    #[serde(default)]
    pub autostart: bool,
    /// Model to serve (HF id or local path), e.g. "Qwen/Qwen3-32B".
    #[serde(default)]
    pub model: String,
    /// Port the engine listens on — must be explicit; there is no
    /// auto-scan (the endpoint URL is derived from this port).
    #[serde(default)]
    pub port: u16,
    /// Bind host for the engine listener — loopback by default so the
    /// engine is never exposed outside the machine (LOOM is the only door).
    #[serde(default = "default_loopback")]
    pub host: String,
    /// binary mode: python interpreter inside a venv with vllm installed
    /// (absolute path). Empty = auto-detect (`vllm` binary in PATH).
    #[serde(default)]
    pub python: String,
    /// docker mode: image reference. Must be pinned (tag or digest) —
    /// `latest`/untagged is rejected at validation time.
    #[serde(default = "default_vllm_image")]
    pub image: String,
    /// GPU device indices the engine may use — CUDA_VISIBLE_DEVICES in
    /// binary mode, compose device reservation in docker mode.
    /// Empty = all visible GPUs.
    #[serde(default)]
    pub gpu_ids: Vec<u32>,
    /// vLLM --gpu-memory-utilization (0.0 = engine default).
    #[serde(default)]
    pub gpu_memory_utilization: f32,
    /// vLLM --max-model-len (0 = engine default).
    #[serde(default)]
    pub max_model_len: u32,
    /// Extra engine args — argv entries, never shell-parsed.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Additional environment (e.g. HF_TOKEN). Secrets are masked in API
    /// round-trips the same way `api_key` is.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Crash restart policy: "on-crash" (default, backoff + quarantine),
    /// "always" (restart even after clean exits), "never".
    #[serde(default = "default_restart_policy")]
    pub restart_policy: String,
    /// docker mode: host directory mounted as the HF cache inside the
    /// container. Empty = `$HOME/.cache/huggingface` when it exists, else
    /// `<config-dir>/hf-cache`.
    #[serde(default)]
    pub hf_cache: String,
    /// vLLM --served-model-name — the model id the OpenAI API exposes.
    /// Empty = vLLM default (the model path itself). Clients routing by
    /// deployment model_name rely on this matching.
    #[serde(default)]
    pub served_model_name: String,
}

fn default_loopback() -> String {
    "127.0.0.1".into()
}

fn default_vllm_image() -> String {
    "vllm/vllm-openai:v0.11.0".into()
}

fn default_restart_policy() -> String {
    "on-crash".into()
}

impl ManagedConfig {
    /// Engine argv *after* the program itself, shared by both launch modes.
    /// `bind_host`/`bind_port` are what the engine process itself must bind
    /// (docker mode: always 0.0.0.0:8000 inside the container; binary mode:
    /// the configured host/port directly).
    pub fn engine_args(&self, bind_host: &str, bind_port: u16) -> Vec<String> {
        let mut args = vec![
            "--model".into(),
            self.model.clone(),
            "--host".into(),
            bind_host.to_string(),
            "--port".into(),
            bind_port.to_string(),
        ];
        if self.gpu_memory_utilization > 0.0 {
            args.push("--gpu-memory-utilization".into());
            args.push(format!("{}", self.gpu_memory_utilization));
        }
        if self.max_model_len > 0 {
            args.push("--max-model-len".into());
            args.push(self.max_model_len.to_string());
        }
        if !self.served_model_name.trim().is_empty() {
            args.push("--served-model-name".into());
            args.push(self.served_model_name.trim().to_string());
        }
        // Extra args are shlex-tokenized per entry: a line like
        // `--max-model-len 32768` becomes two argv entries, quotes group
        // values with spaces. Tokenization only — nothing is ever
        // shell-evaluated (no expansion, no substitution). Unparseable
        // entries (unbalanced quotes) are dropped; validate() rejects them
        // up-front so they never reach here in practice.
        for entry in &self.extra_args {
            match shlex::split(entry) {
                Some(parts) => args.extend(parts),
                None => args.push(entry.clone()),
            }
        }
        args
    }

    /// Config-time validation — the local API rejects invalid managed
    /// blocks before they ever reach the supervisor.
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("managed.model is required".into());
        }
        if self.host.trim().is_empty() {
            return Err("managed.host must not be empty".into());
        }
        if !matches!(
            self.restart_policy.as_str(),
            "on-crash" | "always" | "never"
        ) {
            return Err(format!(
                "managed.restart_policy must be on-crash|always|never, got '{}'",
                self.restart_policy
            ));
        }
        match self.mode {
            ManagedMode::Binary => {
                if !self.python.is_empty() && !std::path::Path::new(&self.python).is_absolute() {
                    return Err("managed.python must be an absolute path".into());
                }
            }
            ManagedMode::Docker => {
                let img = self.image.trim();
                if img.is_empty() {
                    return Err("managed.image is required in docker mode".into());
                }
                // Pinned images only: digest is always pinned; a tag must
                // exist and not be `latest`. Note `host:5000/img` — a colon
                // in the registry part is not a tag; only the segment after
                // the last `/` counts.
                let last = img.rsplit('/').next().unwrap_or(img);
                let pinned =
                    img.contains('@') || (last.contains(':') && !last.ends_with(":latest"));
                if !pinned {
                    return Err(
                        "managed.image must be pinned (tag or digest — no latest/untagged)".into(),
                    );
                }
            }
        }
        if self.gpu_memory_utilization < 0.0 || self.gpu_memory_utilization > 1.0 {
            return Err("managed.gpu_memory_utilization must be in 0.0..=1.0".into());
        }
        for a in &self.extra_args {
            if a.trim().is_empty() {
                return Err("managed.extra_args must not contain empty entries".into());
            }
            if shlex::split(a).is_none() {
                return Err(format!(
                    "managed.extra_args entry has unbalanced quotes: '{a}'"
                ));
            }
        }
        if self.port == 0 {
            return Err("managed.port must be an explicit port (1-65535)".into());
        }
        Ok(())
    }
}

fn default_api_version() -> String {
    "2024-10-21".into()
}

fn default_health() -> u64 {
    15
}

/// Sentinel for `DeploymentConfig::model_name`: the deployment follows the
/// backend's currently loaded model — most recently loaded instance wins
/// (vLLM's single resident model, LM Studio `loaded_instances`, Ollama
/// `/api/ps`; falls back to the first listed model when the backend exposes
/// no loaded-set). Only meaningful on non-remote backends.
pub const DYNAMIC_MODEL: &str = "auto";

/// A deployment = one model exposed under a deployment id on the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentConfig {
    /// Unique deployment id (registered server-side).
    pub id: String,
    /// Friendly name.
    pub name: String,
    /// Physical model name understood by the backend (e.g. "llama3.1:8b").
    /// `DYNAMIC_MODEL` ("auto") binds the currently loaded model at runtime.
    pub model_name: String,
    /// Capability overrides (merged over probed values).
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Manual overrides win over probing.
    #[serde(default)]
    pub capability_overrides: bool,
    /// Max concurrent requests on this deployment (all classes).
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    /// Slots reserved for local priority traffic.
    #[serde(default = "default_reserve")]
    pub local_reserve: u32,
    /// Max concurrent tier-2 requests.
    #[serde(default = "default_tier2")]
    pub tier2_max: u32,
    /// Sharing mode toward the cluster.
    #[serde(default)]
    pub sharing_mode: SharingMode,
    /// Proactively load the model when the backend is healthy and the
    /// deployment is idle (JIT engines like Ollama/LM Studio).
    #[serde(default)]
    pub auto_load: bool,
    /// Enabled toggle.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_max_concurrent() -> u32 {
    4
}
fn default_reserve() -> u32 {
    1
}
fn default_tier2() -> u32 {
    2
}

impl Default for DeploymentConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            model_name: String::new(),
            capabilities: Capabilities::default(),
            capability_overrides: false,
            max_concurrent: default_max_concurrent(),
            local_reserve: default_reserve(),
            tier2_max: default_tier2(),
            sharing_mode: SharingMode::default(),
            auto_load: false,
            enabled: true,
        }
    }
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            backend_type: BackendType::Vllm,
            endpoint: String::new(),
            api_key: String::new(),
            deployments: Vec::new(),
            enabled: true,
            remote: false,
            api_version: default_api_version(),
            health_interval_secs: default_health(),
            managed: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Desired state pushed from server (client-relevant config only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesiredClientConfig {
    /// Deployment-level desired values (keyed by deployment id).
    #[serde(default)]
    pub deployments: BTreeMap<String, DesiredDeployment>,
    /// Client-level desired values.
    #[serde(default)]
    pub client: DesiredClientFields,
    /// Backend-level desired values (keyed by backend id) — managed-engine
    /// control: create/update/remove managed vLLM backends, power state,
    /// restart requests. Declarative: the client converges its local config
    /// and process supervision toward this state.
    #[serde(default)]
    pub backends: BTreeMap<String, DesiredBackend>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesiredBackend {
    /// Desired power state of the managed engine. None = leave untouched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    /// Edge-triggered restart request, kubectl-rollout style: a timestamp
    /// (unix ms). The client restarts the engine when this is newer than the
    /// last applied value (persisted across client restarts), so the flag
    /// can stay in the desired document without causing restart loops.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_at: Option<i64>,
    /// Managed engine config — full replacement when present. Required
    /// (with `name`) when creating a backend that does not exist yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<ManagedConfig>,
    /// Backend display name — set on create, renames on update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Full-replacement deployment list for this backend. The server
    /// generates stable deployment ids; the client materializes them with
    /// default admission settings (deployment-level desired entries refine
    /// them independently).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployments: Option<Vec<DesiredManagedDeployment>>,
    /// Remove the backend entirely: the engine is stopped, deployments
    /// dropped, and the backend leaves the client config on the next apply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredManagedDeployment {
    pub id: String,
    pub name: String,
    /// Physical model the backend serves — for managed vLLM this is the
    /// served model name (managed.served_model_name or the model itself).
    pub model_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesiredDeployment {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier2_max: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_reserve: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharing_mode: Option<SharingMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Server-side delete: the client drops this deployment from its own
    /// config entirely. Without it a hard-deleted deployment would be
    /// re-created by the next inventory report (upsert is authoritative).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<bool>,
    /// Effective KV token budget the client's local admission mirrors as a
    /// backstop (0/None = fall back to the adapter-measured budget).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kv_budget_tokens: Option<u64>,
    /// Admission mode mirror: "auto" | "slots" | "tokens". "slots" turns
    /// the token backstop off entirely; "tokens" requires a positive
    /// budget (admin or adapter) or the deployment admits nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_mode: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesiredClientFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharing_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    /// Updater directives pushed by the admin (roll-out a release).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updater: Option<DesiredUpdater>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesiredUpdater {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_apply: Option<bool>,
    /// Trigger an update check + apply right now (one-shot, not persisted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_now: Option<bool>,
    /// HTTP base of the server's release-manifest endpoint, pushed so clients
    /// don't have to guess it from the gRPC address (custom ports break the
    /// :50051→:8080 derivation). Persisted into `updater.server_base`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_base: Option<String>,
}

// ---------------------------------------------------------------------------
// Server configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_http_bind")]
    pub http_bind: String,
    #[serde(default = "default_grpc_bind")]
    pub grpc_bind: String,
    #[serde(default = "default_database_url")]
    pub database_url: String,
    #[serde(default = "default_redis_url")]
    pub redis_url: String,
    /// Key prefix + environment namespace for Redis keys, e.g. "loom:prod:"
    #[serde(default = "default_redis_prefix")]
    pub redis_prefix: String,
    /// TLS config for the gRPC listener (optional; Caddy can terminate instead).
    #[serde(default)]
    pub grpc_tls: Option<GrpcTlsConfig>,
    /// Optional extra plaintext gRPC listener kept alive during a TLS
    /// migration — legacy clients reconnect here until they switch to TLS.
    #[serde(default)]
    pub grpc_plain_bind: Option<String>,
    /// Optional TLS bootstrap listener (server-auth only, no client cert):
    /// clients enroll/renew mTLS certs here via CSR exchange in Hello.
    #[serde(default)]
    pub grpc_bootstrap_bind: Option<String>,
    /// Directory for mutable data (logo uploads, release artifacts).
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    /// Trust reverse-proxy identity headers (CF-Connecting-IP,
    /// X-Forwarded-For, X-Forwarded-Proto). Set ONLY when every request is
    /// guaranteed to arrive through a trusted proxy (e.g. Cloudflare Tunnel
    /// terminating at localhost) — with this on, a direct connection can
    /// spoof client IPs and bypass per-IP rate limiting.
    #[serde(default)]
    pub trusted_proxy: bool,
    /// Scheduler/queue runtime tunables (overridable via routing_policies).
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// Request metadata retention in days.
    #[serde(default = "default_retention")]
    pub history_retention_days: u32,
}

fn default_http_bind() -> String {
    "0.0.0.0:8080".into()
}
fn default_grpc_bind() -> String {
    "0.0.0.0:50051".into()
}
fn default_database_url() -> String {
    "postgres://loom:loom@localhost:5432/loom".into()
}
fn default_redis_url() -> String {
    "redis://localhost:6379/0".into()
}
fn default_redis_prefix() -> String {
    "loom:prod:".into()
}
fn default_data_dir() -> String {
    "./data".into()
}
fn default_retention() -> u32 {
    30
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            http_bind: default_http_bind(),
            grpc_bind: default_grpc_bind(),
            database_url: default_database_url(),
            redis_url: default_redis_url(),
            redis_prefix: default_redis_prefix(),
            grpc_tls: None,
            grpc_plain_bind: None,
            grpc_bootstrap_bind: None,
            data_dir: default_data_dir(),
            trusted_proxy: false,
            scheduler: SchedulerConfig::default(),
            history_retention_days: default_retention(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcTlsConfig {
    pub cert_path: String,
    pub key_path: String,
    /// CA bundle that client certificates are verified against. When set,
    /// the listener requires mTLS — clients must present a cert signed by
    /// this CA. Device credentials still authenticate at the app layer.
    #[serde(default)]
    pub client_ca_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// Global max queued requests across all classes.
    #[serde(default = "default_max_queue")]
    pub max_queue: usize,
    /// Max seconds a request may wait in queue.
    #[serde(default = "default_queue_timeout")]
    pub queue_timeout_secs: u64,
    /// Lease TTL seconds (reservation before assignment ack).
    #[serde(default = "default_lease_ttl")]
    pub lease_ttl_secs: u64,
    /// Ack timeout for AssignRequest.
    #[serde(default = "default_ack_timeout")]
    pub assign_ack_timeout_ms: u64,
    /// Max candidate attempts per request.
    #[serde(default = "default_attempts")]
    pub max_attempts: u32,
    /// Number of priority classes in the global queue.
    #[serde(default = "default_classes")]
    pub priority_classes: u32,
    /// Stream idle timeout (server-side): an active request dies only when
    /// no data chunk arrives for this many seconds — running streams are
    /// never killed mid-generation.
    #[serde(default = "default_request_deadline", alias = "request_deadline_secs")]
    pub stream_idle_timeout_secs: u64,
    /// Output tokens reserved per request for KV-budget admission when the
    /// caller does not specify max_tokens. An explicit max_tokens is used
    /// verbatim — it is the declared worst case, never capped.
    #[serde(default = "default_kv_output_reserve")]
    pub kv_output_reserve_tokens: u64,
    /// Safety margin (%) added to every request footprint to absorb
    /// prompt-estimate error against real tokenizer counts.
    #[serde(default = "default_kv_margin_pct")]
    pub kv_margin_pct: u64,
    /// Total dispatch attempts per logical request (first try + transparent
    /// re-dispatches) after transient post-dispatch failures — client
    /// mid model-switch, transport drop, upstream 5xx. Only applies while
    /// no response byte has reached the caller yet.
    #[serde(default = "default_request_attempts")]
    pub request_max_attempts: u32,
}

fn default_max_queue() -> usize {
    512
}
fn default_queue_timeout() -> u64 {
    120
}
fn default_lease_ttl() -> u64 {
    30
}
fn default_ack_timeout() -> u64 {
    3000
}
fn default_attempts() -> u32 {
    3
}
fn default_classes() -> u32 {
    4
}
fn default_request_deadline() -> u64 {
    600
}
fn default_kv_output_reserve() -> u64 {
    8192
}
fn default_kv_margin_pct() -> u64 {
    20
}
fn default_request_attempts() -> u32 {
    3
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_queue: default_max_queue(),
            queue_timeout_secs: default_queue_timeout(),
            lease_ttl_secs: default_lease_ttl(),
            assign_ack_timeout_ms: default_ack_timeout(),
            max_attempts: default_attempts(),
            priority_classes: default_classes(),
            stream_idle_timeout_secs: default_request_deadline(),
            kv_output_reserve_tokens: default_kv_output_reserve(),
            kv_margin_pct: default_kv_margin_pct(),
            request_max_attempts: default_request_attempts(),
        }
    }
}

/// Desktop tray icon settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TrayConfig {
    /// Show a system-tray icon (requires a desktop session).
    #[serde(default)]
    pub enabled: bool,
}

#[cfg(test)]
mod desired_backends_tests {
    use super::*;

    /// The server authors desired state as JSON (postgres jsonb → config_push
    /// bytes); the client parses the same type. This roundtrip is the schema
    /// contract — a serde drift here breaks remote management silently.
    #[test]
    fn desired_backend_json_roundtrip() {
        let payload = serde_json::json!({
            "deployments": {},
            "client": {},
            "backends": {
                "b-1": {
                    "running": true,
                    "restart_at": 1730000000000i64,
                    "name": "gpu-0 vllm",
                    "managed": {
                        "mode": "docker",
                        "model": "Qwen/Qwen3-32B",
                        "port": 8000,
                        "image": "vllm/vllm-openai:v0.11.0",
                        "gpu_memory_utilization": 0.9,
                        "restart_policy": "on-crash",
                        "autostart": true,
                        "extra_args": ["--max-model-len", "32768"]
                    },
                    "deployments": [
                        {"id": "d-1", "name": "qwen3", "model_name": "Qwen/Qwen3-32B", "enabled": true}
                    ]
                }
            }
        });
        let d: DesiredClientConfig =
            serde_json::from_value(payload).expect("desired payload must parse");
        let b = d.backends.get("b-1").expect("backend entry");
        assert_eq!(b.running, Some(true));
        assert_eq!(b.restart_at, Some(1730000000000));
        let m = b.managed.as_ref().expect("managed config");
        assert_eq!(m.model, "Qwen/Qwen3-32B");
        assert_eq!(m.port, 8000);
        assert!(m.validate().is_ok(), "authored config must validate");
        // serde defaults fill what the server form never sends
        assert_eq!(m.host, "127.0.0.1");
        assert!(m.env.is_empty());
        // served-model-name lands in argv when set
        let mut m2 = m.clone();
        m2.served_model_name = "qwen3".into();
        let args = m2.engine_args("0.0.0.0", 8000);
        let pos = args.iter().position(|a| a == "--served-model-name");
        assert!(pos.is_some(), "served-model-name flag present");
        assert_eq!(args[pos.unwrap() + 1], "qwen3");
        // and absent when empty
        assert!(!m
            .engine_args("0.0.0.0", 8000)
            .iter()
            .any(|a| a == "--served-model-name"));
        let deps = b.deployments.as_ref().expect("deployments");
        assert_eq!(deps[0].id, "d-1");
        assert!(deps[0].enabled);
    }

    /// Extra args are shlex-tokenized per entry — a flag+value line becomes
    /// two argv entries, quotes group values, unbalanced quotes surface in
    /// validate() before they can crash-loop an engine.
    #[test]
    fn extra_args_shlex_tokenized() {
        let mut m = ManagedConfig {
            mode: ManagedMode::Binary,
            autostart: false,
            model: "m".into(),
            port: 8000,
            host: "127.0.0.1".into(),
            python: String::new(),
            image: String::new(),
            gpu_ids: vec![],
            gpu_memory_utilization: 0.0,
            max_model_len: 0,
            extra_args: vec![
                "--max-model-len 32768".into(),
                "--tokenizer \"/path with space/tok\"".into(),
                "--enable-prefix-caching".into(),
            ],
            env: Default::default(),
            restart_policy: "on-crash".into(),
            hf_cache: String::new(),
            served_model_name: String::new(),
        };
        let args = m.engine_args("127.0.0.1", 8000);
        // argv tail after the fixed prefix: shlex-split flag/value pairs,
        // quoted values grouped, bare flags verbatim.
        let pos = args.iter().position(|a| a == "--max-model-len").unwrap();
        assert_eq!(
            &args[pos..],
            [
                "--max-model-len",
                "32768",
                "--tokenizer",
                "/path with space/tok",
                "--enable-prefix-caching",
            ]
        );
        assert!(m.validate().is_ok());
        m.extra_args.push("--unbalanced 'quote".into());
        assert!(m.validate().unwrap_err().contains("unbalanced"));
        m.extra_args.pop();
        m.port = 0;
        assert!(m.validate().unwrap_err().contains("port"));
    }

    /// Older servers/clients: payloads without the backends key must still
    /// parse (additive evolution both directions).
    #[test]
    fn desired_without_backends_parses() {
        let d: DesiredClientConfig =
            serde_json::from_str(r#"{"deployments":{},"client":{}}"#).unwrap();
        assert!(d.backends.is_empty());
    }
}
