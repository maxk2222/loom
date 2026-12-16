//! Local priority OpenAI API + local admin REST + embedded minimal UI.
//! Works fully without a server connection (local-first).

use crate::backend_manager::BackendManager;
use crate::config::ConfigStore;
use crate::connector::Connector;
use crate::scheduler::{LocalScheduler, RequestClass};
use crate::telemetry;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use loom_core::capability::{ApiType, BackendType, RequiredCaps};
use loom_core::config::BackendConfig;
use loom_core::error::{ApiError, ErrorCode};
use loom_core::openai::{request_model, required_caps_from_request, ModelList};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Instant;
use tracing::{info, warn};

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<ConfigStore>,
    pub backends: BackendManager,
    pub scheduler: LocalScheduler,
    pub connector: Connector,
    pub started: Instant,
    /// Live request registry for the admin UI.
    pub requests: Arc<RwLock<HashMap<String, RequestInfo>>>,
    /// Finished-request ring buffer (charts).
    pub history: Arc<RwLock<VecDeque<FinReq>>>,
    /// Rolling capacity gauge samples (20 s cadence, ~7 d window) — feeds
    /// the capacity-over-time chart beyond the page-open horizon.
    pub cap_history: Arc<RwLock<VecDeque<CapSample>>>,
    /// Local UI sessions: sha256(token) -> expiry (unix ms). In-memory only —
    /// a restart simply means logging in again.
    pub sessions: Arc<RwLock<HashMap<String, i64>>>,
    /// Admin notices pushed by the server (+ persistence path).
    pub notes: crate::notes::SharedNotes,
    pub notes_path: std::path::PathBuf,
    /// Live host metrics from the pressure monitor.
    pub sys_stats: crate::sysmon::SharedStats,
    /// Managed engine process supervision.
    pub procs: crate::process_manager::ProcessManager,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct FinReq {
    pub class: String,
    pub api: String,
    pub deployment_id: String,
    pub duration_ms: i64,
    pub ttft_ms: i64,
    /// first reasoning token latency (0 = no reasoning) — history.json
    /// written before this field existed deserializes to 0.
    #[serde(default)]
    pub ttfrt_ms: i64,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub status: String,
    pub ended_unix_ms: i64,
}

/// Load a persisted history snapshot (best-effort; keeps the newest 300).
pub fn load_history_file(path: &std::path::Path) -> VecDeque<FinReq> {
    let Ok(bytes) = std::fs::read(path) else {
        return VecDeque::new();
    };
    let mut items: Vec<FinReq> = serde_json::from_slice(&bytes).unwrap_or_default();
    if items.len() > 300 {
        items.drain(..items.len() - 300);
    }
    items.into_iter().collect()
}

/// Persist the history ring (atomic via tmp+rename).
pub fn save_history_file(path: &std::path::Path, ring: &RwLock<VecDeque<FinReq>>) {
    let items: Vec<FinReq> = ring.read().unwrap().iter().cloned().collect();
    let Ok(json) = serde_json::to_vec(&items) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// One aggregated capacity gauge sample (fleet-wide sums over the local
/// deployments — the same math the status page applies live).
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct CapSample {
    /// unix ms
    pub ts: i64,
    /// leased KV tokens across deployments
    pub used: u64,
    /// summed budget over accepting deployments (0 = no token gate)
    pub budget: u64,
    /// occupied request slots (tier-1 local + tier-2 inflight)
    pub slots_a: u64,
    /// summed concurrency pools
    pub slots_t: u64,
}

/// ~8 days at a 20 s tick — covers the largest chart window plus margin.
const CAP_HIST_KEEP_MS: i64 = 8 * 24 * 3600 * 1000;
const CAP_HIST_MAX: usize = 40_000;

/// Aggregate one capacity_snapshot() into a storable sample — mirrors the
/// status page's exact math so live and persisted series agree.
pub fn cap_sample_now(caps: &[crate::scheduler::DeploymentCapacityInfo]) -> CapSample {
    CapSample {
        ts: now_ms(),
        used: caps.iter().map(|c| c.kv_used_tokens).sum(),
        budget: caps
            .iter()
            .filter(|c| c.accepting)
            .map(|c| c.kv_budget_tokens)
            .sum(),
        slots_a: caps
            .iter()
            .map(|c| (c.inflight_local + c.inflight_tier2) as u64)
            .sum(),
        slots_t: caps.iter().map(|c| c.max_concurrent as u64).sum(),
    }
}

/// Push a sample into the ring, trimming by age and hard cap.
pub fn cap_history_push(ring: &RwLock<VecDeque<CapSample>>, s: CapSample) {
    let mut h = ring.write().unwrap();
    h.push_back(s);
    let cutoff = now_ms() - CAP_HIST_KEEP_MS;
    while h.front().map(|f| f.ts < cutoff).unwrap_or(false) || h.len() > CAP_HIST_MAX {
        h.pop_front();
    }
}

/// Load persisted capacity samples (best-effort, newest-only on overflow).
pub fn load_cap_history(path: &std::path::Path) -> VecDeque<CapSample> {
    let Ok(bytes) = std::fs::read(path) else {
        return VecDeque::new();
    };
    let mut items: Vec<CapSample> = serde_json::from_slice(&bytes).unwrap_or_default();
    if items.len() > CAP_HIST_MAX {
        items.drain(..items.len() - CAP_HIST_MAX);
    }
    items.into_iter().collect()
}

/// Persist the capacity ring (atomic via tmp+rename).
pub fn save_cap_history(path: &std::path::Path, ring: &RwLock<VecDeque<CapSample>>) {
    let items: Vec<CapSample> = ring.read().unwrap().iter().cloned().collect();
    let Ok(json) = serde_json::to_vec(&items) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Remove an active request and append it to the history ring.
/// `pt`/`ct` are real backend-reported tokens, or the estimate stored at
/// admission time when the backend omitted usage.
pub fn finish_req(
    s: &AppState,
    rid: &str,
    status: &str,
    pt: u32,
    ct: u32,
    ttft_ms: i64,
    ttfrt_ms: i64,
) {
    if let Some(i) = s.requests.write().unwrap().remove(rid) {
        let mut h = s.history.write().unwrap();
        if h.len() >= 300 {
            h.pop_front();
        }
        h.push_back(FinReq {
            class: i.class,
            api: i.api,
            deployment_id: i.deployment_id,
            duration_ms: now_ms() - i.started_unix_ms,
            ttft_ms,
            ttfrt_ms,
            prompt_tokens: if pt > 0 { pt } else { i.est_tokens },
            completion_tokens: ct,
            status: status.into(),
            ended_unix_ms: now_ms(),
        });
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestInfo {
    pub request_id: String,
    pub class: String,
    pub deployment_id: String,
    pub api: String,
    pub started_unix_ms: i64,
    /// Fallback token estimate when the backend omits `usage`.
    #[serde(skip)]
    pub est_tokens: u32,
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        // OpenAI surface
        .route("/v1/chat/completions", post(openai_chat))
        .route("/v1/completions", post(openai_completions))
        .route("/v1/embeddings", post(openai_embeddings))
        .route("/v1/images/generations", post(openai_images))
        .route(
            "/v1/images/edits",
            post(openai_images_edit)
                .route_layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route(
            "/v1/images/variations",
            post(openai_images_variation)
                .route_layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route("/v1/audio/speech", post(openai_speech))
        .route(
            "/v1/audio/transcriptions",
            post(openai_transcription)
                .route_layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/translations",
            post(openai_translation)
                .route_layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route("/v1/videos", post(openai_videos))
        .route("/v1/models", get(openai_models))
        // local admin
        .route("/local/api/status", get(admin_status))
        .route(
            "/local/api/config",
            get(admin_get_config).put(admin_put_config),
        )
        .route(
            "/local/api/backends",
            get(admin_list_backends).post(admin_add_backend),
        )
        .route(
            "/local/api/backends/{id}",
            put(admin_update_backend).delete(admin_delete_backend),
        )
        .route("/local/api/backends/test", post(admin_test_backend))
        .route("/local/api/backends/{id}/process", get(admin_process_state))
        .route(
            "/local/api/backends/{id}/process/start",
            post(admin_process_start),
        )
        .route(
            "/local/api/backends/{id}/process/stop",
            post(admin_process_stop),
        )
        .route(
            "/local/api/backends/{id}/process/restart",
            post(admin_process_restart),
        )
        .route(
            "/local/api/backends/{id}/process/logs",
            get(admin_process_logs),
        )
        .route("/local/api/managed/detect", get(admin_managed_detect))
        .route("/local/api/hf-model-info", get(admin_hf_model_info))
        .route("/local/api/deployments", get(admin_list_deployments))
        .route("/local/api/requests", get(admin_list_requests))
        .route("/local/api/history", get(admin_history))
        .route("/local/api/capacity-series", get(admin_capacity_series))
        .route(
            "/local/api/requests/{id}/cancel",
            post(admin_cancel_request),
        )
        .route(
            "/local/api/sharing",
            get(admin_get_sharing).put(admin_put_sharing),
        )
        .route("/local/api/reprobe", post(admin_reprobe))
        .route(
            "/local/api/connection",
            get(admin_connection).put(admin_put_connection),
        )
        .route("/local/api/metrics", get(admin_metrics))
        .route("/local/api/notes", get(admin_notes))
        .route("/local/api/notes/{id}/dismiss", post(admin_dismiss_note))
        .route("/local/api/update-check", get(admin_update_check))
        .route("/local/api/update", post(admin_update_apply))
        .route("/local/api/auth/status", get(auth_status))
        .route("/local/api/auth/setup", post(local_setup))
        .route("/local/api/auth/skip", post(local_skip))
        .route("/local/api/auth/login", post(local_login))
        .route("/local/api/auth/logout", post(local_logout))
        // NOTE: deliberately outside the /local/api/auth/ prefix — that
        // prefix is public by design (status/setup/login). The key endpoint
        // must run through the normal admin auth gate.
        .route(
            "/local/api/api-key",
            get(auth_api_key_get)
                .post(auth_api_key_post)
                .delete(auth_api_key_delete),
        )
        .route("/healthz", get(|| async { "ok" }));

    let api = if state.cfg_blocking().local_api.serve_ui {
        api.merge(crate::local_ui::router()).route(
            "/",
            get(|| async { axum::response::Redirect::permanent("/ui/") }),
        )
    } else {
        api
    };

    api.layer(middleware::from_fn_with_state(
        state.clone(),
        auth_middleware,
    ))
    .with_state(state)
}

impl AppState {
    fn cfg_blocking(&self) -> loom_core::config::ClientConfig {
        // ConfigStore is async; for the router-construction decision we read
        // synchronously once at startup via try_read fallback.
        futures::executor::block_on(self.cfg.get())
    }
}

/// Local API auth: passes when nothing is configured (open loopback, the
/// historical default), or with a valid Bearer api_key, or a session cookie
/// issued by the first-run setup wizard / login endpoint. Static UI assets,
/// liveness and the auth endpoints themselves stay reachable.
async fn auth_middleware(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = req.uri().path();
    if path.starts_with("/local/api/auth/")
        || (req.method() == axum::http::Method::GET
            && (path == "/healthz" || path == "/" || path.starts_with("/ui")))
    {
        return Ok(next.run(req).await);
    }
    let cfg = state.cfg.get().await;
    let protected = !cfg.local_api.api_key.is_empty() || !cfg.local_api.user_hash.is_empty();
    if !protected {
        return Ok(next.run(req).await);
    }
    // Bearer api_key path.
    let key = &cfg.local_api.api_key;
    if !key.is_empty() {
        let ok = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|v| v == key.as_str())
            .unwrap_or(false);
        if ok {
            return Ok(next.run(req).await);
        }
    }
    // Session-cookie path (setup wizard / login).
    if let Some(tok) = req
        .headers()
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';')
                .filter_map(|p| p.trim().strip_prefix("loom_local_session="))
                .next()
        })
    {
        let th = loom_core::ids::sha256_hex(tok);
        let valid = state
            .sessions
            .read()
            .unwrap()
            .get(&th)
            .is_some_and(|exp| *exp > now_ms());
        if valid {
            return Ok(next.run(req).await);
        }
    }
    Err(StatusCode::UNAUTHORIZED)
}

// ---------------------------------------------------------------------------
// OpenAI endpoints (priority class)
// ---------------------------------------------------------------------------

async fn openai_chat(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::Chat, headers, body).await
}
async fn openai_completions(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::Completions, headers, body).await
}
async fn openai_embeddings(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::Embeddings, headers, body).await
}
async fn openai_images(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::Images, headers, body).await
}
async fn openai_speech(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::AudioSpeech, headers, body).await
}
async fn openai_videos(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    openai_inference(s, ApiType::Video, headers, body).await
}

/// Raw-body variants for multipart audio endpoints. `openai_inference`
/// takes an `InBody` so the downstream admit/forward/bridge flow is shared.
enum InBody {
    Json(Value),
    Multipart {
        bytes: bytes::Bytes,
        content_type: String,
    },
}

async fn openai_multipart(
    s: AppState,
    headers: HeaderMap,
    api: ApiType,
    body: bytes::Bytes,
) -> Response {
    let request_id = loom_core::ids::RequestId::new().to_string();
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let model = match multipart_model(&body, &content_type).await {
        Some(m) => m,
        None => {
            return err(
                ErrorCode::InvalidRequest,
                "missing model field",
                &request_id,
            )
        }
    };
    openai_inference_raw(
        s,
        api,
        headers,
        InBody::Multipart {
            bytes: body,
            content_type,
        },
        model,
        request_id,
    )
    .await
}

async fn openai_transcription(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    openai_multipart(s, headers, ApiType::AudioTranscription, body).await
}
async fn openai_translation(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    openai_multipart(s, headers, ApiType::AudioTranslation, body).await
}
async fn openai_images_edit(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    openai_multipart(s, headers, ApiType::ImagesEdit, body).await
}
async fn openai_images_variation(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    openai_multipart(s, headers, ApiType::ImagesVariation, body).await
}

async fn openai_models(State(s): State<AppState>) -> Json<Value> {
    let models = s.backends.local_models_detailed().await;
    let created = chrono::Utc::now().timestamp();
    let cards = models
        .into_iter()
        .map(|(name, caps, all_probed)| {
            let mut extra = serde_json::Map::new();
            extra.insert(
                "capabilities".into(),
                serde_json::to_value(&caps).unwrap_or_default(),
            );
            // false when any contributing deployment is unprobed — its
            // chat/completions claims are optimistic admission, not fact.
            extra.insert("capabilities_probed".into(), json!(all_probed));
            loom_core::openai::ModelCard {
                id: name,
                object: "model".into(),
                created,
                owned_by: "loom-local".into(),
                extra,
            }
        })
        .collect();
    Json(json!(ModelList {
        object: "list".into(),
        data: cards,
    }))
}

async fn openai_inference(s: AppState, api: ApiType, headers: HeaderMap, body: Value) -> Response {
    let request_id = loom_core::ids::RequestId::new().to_string();
    let model = match request_model(&body) {
        Some(m) => m.to_string(),
        None => return err(ErrorCode::InvalidRequest, "missing model", &request_id),
    };
    openai_inference_raw(s, api, headers, InBody::Json(body), model, request_id).await
}

/// Shared admit → forward → bridge flow for JSON and multipart bodies.
/// `model` is the caller-facing name (JSON field or multipart form field).
async fn openai_inference_raw(
    s: AppState,
    api: ApiType,
    headers: HeaderMap,
    ib: InBody,
    model: String,
    request_id: String,
) -> Response {
    let Some(dep_id) = s.backends.resolve_model(&model).await else {
        return err(ErrorCode::ModelNotFound, "no such model", &request_id);
    };

    // Capability check — only enforced when probing succeeded; unknown caps
    // defer to the backend (its own error surfaces upstream).
    let req_caps = match &ib {
        InBody::Json(b) => required_caps_from_request(b),
        InBody::Multipart { .. } => RequiredCaps::default(),
    };
    if let Some(caps) = s.backends.capabilities(&dep_id).await {
        if !caps.supports_api(api) {
            return err(
                ErrorCode::InvalidRequest,
                "model does not support this endpoint",
                &request_id,
            );
        }
        if !caps.satisfies(&req_caps) {
            return err(
                ErrorCode::InvalidRequest,
                "deployment lacks required capabilities (tools/vision/json_mode)",
                &request_id,
            );
        }
    }
    if let Some(h) = s.backends.health_of(&dep_id).await {
        if h == crate::adapters::Health::Down {
            return err(ErrorCode::Unavailable, "backend is down", &request_id);
        }
    }

    // KV footprint for local accounting: local work burns the same KV the
    // tier-2 budget protects, so it must count into kv_used — counted, not
    // gated (local priority is never refused over the budget). Mirrors the
    // server's estimate: declared output + margin on the prompt estimate.
    let footprint = match &ib {
        InBody::Json(b) if matches!(api, ApiType::Chat | ApiType::Completions) => {
            let cfg = loom_core::config::SchedulerConfig::default();
            loom_core::tokens::request_footprint(b, cfg.kv_output_reserve_tokens, cfg.kv_margin_pct)
        }
        _ => loom_core::tokens::flat_footprint(),
    };
    let token = match s
        .scheduler
        .try_admit(&dep_id, RequestClass::Local, &request_id, footprint)
    {
        Ok(t) => t,
        Err(r) => {
            telemetry::req_rejected("local", r.as_str());
            let code = match r {
                crate::scheduler::RejectReason::NoCapacity => ErrorCode::ConcurrencyExceeded,
                crate::scheduler::RejectReason::BackendDown => ErrorCode::Unavailable,
                _ => ErrorCode::Unavailable,
            };
            return err(code, r.as_str(), &request_id);
        }
    };
    telemetry::req_admitted("local");
    s.connector.notify_capacity();

    s.requests.write().unwrap().insert(
        request_id.clone(),
        RequestInfo {
            request_id: request_id.clone(),
            class: "local".into(),
            deployment_id: dep_id.clone(),
            api: api.as_str().into(),
            started_unix_ms: now_ms(),
            est_tokens: match &ib {
                InBody::Json(b) => loom_core::tokens::estimate_request_tokens(b),
                // rough proxy: ~1 token per 4 bytes of audio payload
                InBody::Multipart { bytes, .. } => (bytes.len() / 4) as u32,
            },
        },
    );

    let started = Instant::now();
    // The admission token's own token — a fresh CancellationToken here would
    // never observe admin/API cancels, so local requests could not be aborted.
    let cancel = token.cancel_token();
    let resp = match &ib {
        InBody::Json(b) => {
            s.backends
                .forward(&dep_id, api, b.clone(), cancel.clone())
                .await
        }
        InBody::Multipart {
            bytes,
            content_type,
        } => {
            s.backends
                .forward_multipart(&dep_id, api, bytes, content_type, cancel.clone())
                .await
        }
    };

    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            telemetry::req_finished("failed");
            s.scheduler.finish_request(&request_id);
            finish_req(&s, &request_id, "failed", 0, 0, 0, 0);
            s.connector.notify_capacity();
            drop(token); // release the admission slot
            return err(ErrorCode::UpstreamError, e.to_string(), &request_id);
        }
    };

    // Bridge task: pumps upstream bytes -> response body. Holds the admission
    // token and upstream cancel for the whole stream lifetime; on client
    // disconnect (tx closed), error or stream end it cancels the upstream
    // request and releases bookkeeping.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    {
        let sched = s.scheduler.clone();
        let conn = s.connector.clone();
        let rid = request_id.clone();
        let dep_id = dep_id.clone();
        let upstream_status = resp.status;
        let text_family = api.is_text_family();
        let mut stream = resp.stream;
        tokio::spawn(async move {
            let _token = token; // keep slot until stream ends
            use futures_util::StreamExt;
            let mut usage = loom_core::openai::Usage::default();
            let mut finish_reason = String::new();
            let mut saw_output = false;
            let mut tail = crate::connector::StreamTail::default();
            let mut outcome = "done";
            let mut ttft_ms: i64 = 0;
            let mut ttfrt_ms: i64 = 0;
            loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => break,
                    v = stream.next() => v,
                };
                match next {
                    Some(Ok(b)) => {
                        let f = tail.inspect(&b, &mut usage, &mut finish_reason);
                        saw_output |= f.content || f.reasoning;
                        if ttfrt_ms == 0 && f.reasoning {
                            ttfrt_ms = started.elapsed().as_millis() as i64;
                        }
                        if ttft_ms == 0 && f.content {
                            ttft_ms = started.elapsed().as_millis() as i64;
                        }
                        // A send stalled on a full channel must still honour
                        // cancellation — the select at loop top never runs
                        // while send is pending, so admin/API cancels would
                        // otherwise wait for a stalled caller forever.
                        let sent = tokio::select! {
                            _ = cancel.cancelled() => break,
                            r = tx.send(Ok(b)) => r,
                        };
                        if sent.is_err() {
                            // caller disconnected -> abort upstream work
                            cancel.cancel();
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        warn!(error = %e, "upstream stream error");
                        s.backends.record_failure(&dep_id, &e);
                        outcome = "failed";
                        let msg = bytes::Bytes::from(
                            "data: {\"error\":{\"message\":\"upstream stream error\"}}\n\n",
                        );
                        let _ = tokio::select! {
                            _ = cancel.cancelled() => break,
                            r = tx.send(Ok(msg)) => r,
                        };
                        break;
                    }
                    None => {
                        // Same rule as the tier-2 path: a proxied 5xx error
                        // body is not a success — it already counted. A 200
                        // with zero tokens/content is a wedged pipeline —
                        // crash-classified for the breaker, not a success.
                        if upstream_status < 400 {
                            outcome = match crate::connector::empty_generation_failure(
                                text_family,
                                upstream_status,
                                saw_output,
                                &usage,
                            ) {
                                Some(e) => {
                                    s.backends.record_failure(&dep_id, &e);
                                    "failed"
                                }
                                None => {
                                    s.backends.record_success(&dep_id);
                                    "done"
                                }
                            };
                        } else {
                            outcome = "failed";
                        }
                        break;
                    }
                }
            }
            telemetry::req_finished(outcome);
            telemetry::req_duration(started.elapsed().as_secs_f64(), "local");
            sched.finish_request(&rid);
            finish_req(
                &s,
                &rid,
                outcome,
                usage.prompt_tokens,
                usage.completion_tokens,
                ttft_ms,
                ttfrt_ms,
            );
            conn.notify_capacity();
        });
    }

    let content_type = if resp.is_event_stream {
        "text/event-stream".to_string()
    } else if !resp.content_type.is_empty() {
        // upstream media type (audio/mpeg, application/json, …) — the
        // backend's own answer wins over a static guess.
        resp.content_type.clone()
    } else {
        "application/json".to_string()
    };
    let _ = headers;

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("x-request-id", &request_id)
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap_or_else(|_| err(ErrorCode::Internal, "response build", &request_id))
}

/// Extract the `model` form field from a raw multipart request body — it
/// decides which local deployment serves the transcription/translation.
async fn multipart_model(body: &[u8], content_type: &str) -> Option<String> {
    let boundary = multer::parse_boundary(content_type).ok()?;
    let bytes = bytes::Bytes::copy_from_slice(body);
    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) });
    let mut mp = multer::Multipart::new(stream, boundary);
    while let Ok(Some(field)) = mp.next_field().await {
        if field.name() == Some("model") {
            return field.text().await.ok().map(|s| s.trim().to_string());
        }
    }
    None
}

fn err(code: ErrorCode, msg: impl Into<String>, request_id: &str) -> Response {
    let e = ApiError::new(code, msg)
        .with_request_id(request_id)
        .envelope();
    (
        StatusCode::from_u16(code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(e),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Local admin endpoints
// ---------------------------------------------------------------------------

async fn admin_status(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    let caps = s.scheduler.capacity_snapshot();
    let uptime = s.started.elapsed().as_secs();
    let sys = s.sys_stats.read().unwrap().clone();
    Json(json!({
        "name": cfg.name,
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": uptime,
        "server_connected": s.connector.is_connected(),
        "server_url": cfg.primary_server_url(),
        "sharing_enabled": cfg.sharing_enabled,
        "capacities": caps,
        "system": sys,
        "update": crate::updater::watchdog_status(),
        "recovery": s.backends.recovery_states().iter().map(|(dep, st)| json!({
            "deployment": dep,
            "breaker": st.breaker.as_str(),
            "consec_failures": st.consec_failures,
            "attempts": st.attempts,
        })).collect::<Vec<_>>(),
    }))
}

async fn admin_get_config(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    // Redact secrets.
    let mut v = serde_json::to_value(&cfg).unwrap_or(json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("device_credential".into(), json!("***"));
        if let Some(backends) = obj.get_mut("backends").and_then(|b| b.as_array_mut()) {
            for b in backends {
                if let Some(o) = b.as_object_mut() {
                    o.insert("api_key".into(), json!("***"));
                }
            }
        }
    }
    Json(v)
}

#[derive(Debug, Deserialize)]
struct PutConfigBody {
    config: loom_core::config::ClientConfig,
}

async fn admin_put_config(State(s): State<AppState>, Json(body): Json<PutConfigBody>) -> Response {
    let mut new_cfg = body.config;
    // Never let the UI overwrite the device credential accidentally.
    let current = s.cfg.get().await;
    if new_cfg.device_credential == "***" || new_cfg.device_credential.is_empty() {
        new_cfg.device_credential = current.device_credential.clone();
    }
    if new_cfg.client_id.is_empty() {
        new_cfg.client_id = current.client_id.clone();
    }
    for b in &mut new_cfg.backends {
        if b.api_key == "***" {
            if let Some(old) = current.backends.iter().find(|o| o.id == b.id) {
                b.api_key = old.api_key.clone();
            } else {
                b.api_key = String::new();
            }
        }
    }
    let res = s.cfg.update(|c| *c = new_cfg.clone()).await;
    match res {
        Ok(_) => {
            s.backends.sync_from_config(&new_cfg).await;
            s.procs.sync_from_config(&new_cfg.backends).await;
            let dep_cfgs: Vec<_> = new_cfg
                .backends
                .iter()
                .flat_map(|b| b.deployments.clone())
                .collect();
            s.scheduler.sync_deployments(&dep_cfgs);
            s.scheduler.set_sharing_enabled(new_cfg.sharing_enabled);
            s.connector.notify_capacity();
            if new_cfg.name != current.name
                || new_cfg.server_url != current.server_url
                || new_cfg.connect_enabled != current.connect_enabled
            {
                s.connector.notify_reconnect();
            }
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err(ErrorCode::Internal, e.to_string(), "admin"),
    }
}

#[derive(Debug, Deserialize)]
struct BackendBody {
    backend: loom_core::config::BackendConfig,
}

async fn admin_list_backends(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    // Never echo secrets: mask api_key, expose only whether one is set.
    let masked: Vec<Value> = cfg
        .backends
        .iter()
        .map(|b| {
            let mut v = serde_json::to_value(b).unwrap_or_default();
            v["api_key"] = json!("");
            v["has_api_key"] = json!(!b.api_key.is_empty());
            // Never echo managed env secrets (HF_TOKEN …) — mask values,
            // keep keys so the form round-trips.
            if let Some(m) = v.get_mut("managed").and_then(|m| m.as_object_mut()) {
                if let Some(env) = m.get_mut("env").and_then(|e| e.as_object_mut()) {
                    for val in env.values_mut() {
                        if !val.as_str().unwrap_or_default().is_empty() {
                            *val = json!("***");
                        }
                    }
                }
            }
            // Live process state for managed backends.
            if b.managed.is_some() {
                if let Some(st) = s.procs.state(&b.id) {
                    v["process"] = serde_json::to_value(&st).unwrap_or_default();
                }
            }
            v
        })
        .collect();
    // Models the backend lists/loads that no deployment covers yet —
    // surfaced for the UI's one-click "add deployment" flow. Dynamic
    // deployments report their bound model alongside the "auto" config.
    let detected = s.backends.detected_models().await;
    let mut out = masked;
    for v in out.iter_mut() {
        let bid = v["id"].as_str().unwrap_or_default().to_string();
        if let Some(ds) = v["deployments"].as_array_mut() {
            for d in ds.iter_mut() {
                if let Some(did) = d["id"].as_str() {
                    let r = s.backends.effective_model(did).await;
                    d["resolved_model"] = json!(r);
                }
            }
        }
        v["detected_models"] = detected
            .get(&bid)
            .map(|ms| {
                json!(ms
                    .iter()
                    .map(|(m, l)| json!({"model": m, "loaded": l}))
                    .collect::<Vec<_>>())
            })
            .unwrap_or(json!([]));
    }
    Json(json!({"backends": out}))
}

/// Endpoint must be a concrete http(s) URL — blocks file://, javascript:,
/// bare strings and (best-effort) keeps the operator from pointing the
/// adapter at non-HTTP schemes.
fn validate_endpoint(endpoint: &str) -> Result<(), String> {
    if endpoint.len() > 512 {
        return Err("endpoint too long".into());
    }
    let u = reqwest::Url::parse(endpoint.trim()).map_err(|e| e.to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("endpoint must be http(s)".into());
    }
    if u.host_str().map(|h| h.is_empty()).unwrap_or(true) {
        return Err("endpoint has no host".into());
    }
    Ok(())
}

async fn admin_add_backend(State(s): State<AppState>, Json(body): Json<BackendBody>) -> Response {
    let mut b = body.backend;
    if let Err(e) = validate_endpoint(&b.endpoint) {
        return err(ErrorCode::InvalidRequest, e, "admin");
    }
    if b.id.is_empty() {
        b.id = uuid::Uuid::new_v4().to_string();
    }
    for d in &mut b.deployments {
        if d.id.is_empty() {
            d.id = uuid::Uuid::new_v4().to_string();
        }
        if d.name.len() > 128 || d.model_name.len() > 256 {
            return err(
                ErrorCode::InvalidRequest,
                "name/model_name too long",
                "admin",
            );
        }
        // "auto" follows the local backend's resident model — hosted/remote
        // providers have no resident-model concept to bind.
        if b.remote && d.model_name == loom_core::config::DYNAMIC_MODEL {
            return err(
                ErrorCode::InvalidRequest,
                "model_name \"auto\" is only valid for local backends",
                "admin",
            );
        }
    }
    // Preserve the stored api_key when the update sends none (the UI never
    // receives the plaintext key back, so it can't resend it).
    if b.api_key.is_empty() {
        let cfg = s.cfg.get().await;
        if let Some(old) = cfg.backends.iter().find(|x| x.id == b.id) {
            b.api_key = old.api_key.clone();
        }
    }
    // Managed engine validation + secret round-trip + endpoint derivation.
    if let Some(m) = &mut b.managed {
        if b.remote {
            return err(
                ErrorCode::InvalidRequest,
                "a managed backend cannot be remote/hosted",
                "admin",
            );
        }
        if let Err(e) = m.validate() {
            return err(ErrorCode::InvalidRequest, e, "admin");
        }
        if b.backend_type != BackendType::Vllm {
            return err(
                ErrorCode::InvalidRequest,
                "managed process control is currently only supported for vllm backends",
                "admin",
            );
        }
        // Port collision across managed backends on this client.
        {
            let cfg = s.cfg.get().await;
            for other in cfg.backends.iter().filter(|x| x.id != b.id) {
                if let Some(om) = &other.managed {
                    if om.port == m.port && om.host == m.host {
                        return err(
                            ErrorCode::InvalidRequest,
                            format!(
                                "managed port {}:{} already used by backend '{}'",
                                m.host, m.port, other.name
                            ),
                            "admin",
                        );
                    }
                }
            }
        }
        // "***" env values round-trip the stored secret (same rule as api_key).
        {
            let cfg = s.cfg.get().await;
            if let Some(old) = cfg.backends.iter().find(|x| x.id == b.id) {
                if let Some(om) = &old.managed {
                    for (k, v) in m.env.iter_mut() {
                        if v == "***" {
                            if let Some(oldv) = om.env.get(k) {
                                *v = oldv.clone();
                            }
                        }
                    }
                }
            }
        }
        // The endpoint of a managed engine is not user input — derive it so
        // adapter and process can never disagree.
        let host = if m.host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            m.host.as_str()
        };
        b.endpoint = format!("http://{host}:{}", m.port);
    }
    let res = s
        .cfg
        .update(|c| {
            c.backends.retain(|x| x.id != b.id);
            c.backends.push(b.clone())
        })
        .await;
    match res {
        Ok(_) => {
            let _ = s.cfg.persist().await;
            let cfg = s.cfg.get().await;
            s.backends.sync_from_config(&cfg).await;
            s.procs.sync_from_config(&cfg.backends).await;
            let deps: Vec<_> = cfg
                .backends
                .iter()
                .flat_map(|b| b.deployments.clone())
                .collect();
            s.scheduler.sync_deployments(&deps);
            s.connector.notify_capacity();
            s.connector.state().push_inventory().await;
            Json(json!({"ok": true, "id": b.id})).into_response()
        }
        Err(e) => err(ErrorCode::Internal, e.to_string(), "admin"),
    }
}

// ---------------- managed engine process control ----------------

async fn admin_process_state(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.procs.state(&id) {
        Some(st) => Json(serde_json::to_value(&st).unwrap_or_default()).into_response(),
        None => err(
            ErrorCode::InvalidRequest,
            format!("backend '{id}' is not managed"),
            "admin",
        ),
    }
}

async fn admin_process_start(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.procs.start(&id).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(ErrorCode::InvalidRequest, e, "admin"),
    }
}

async fn admin_process_stop(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.procs.stop(&id).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(ErrorCode::InvalidRequest, e, "admin"),
    }
}

async fn admin_process_restart(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.procs.restart(&id).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(ErrorCode::InvalidRequest, e, "admin"),
    }
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    tail: Option<usize>,
}

async fn admin_process_logs(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<LogsQuery>,
) -> Response {
    match s.procs.logs(&id, q.tail.unwrap_or(200)).await {
        Ok(lines) => Json(json!({"lines": lines})).into_response(),
        Err(e) => err(ErrorCode::InvalidRequest, e, "admin"),
    }
}

/// Environment probe for the managed-vLLM UI: which launch modes can work
/// on this machine, plus GPU visibility from sysmon.
async fn admin_managed_detect(State(s): State<AppState>) -> Response {
    let mut d = serde_json::to_value(crate::process_manager::detect().await).unwrap_or_default();
    let stats = s.sys_stats.read().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = &stats.gpu {
        d["gpu"] = json!({"name": g.name, "mem_total_bytes": g.mem_total_bytes});
    } else {
        d["gpu"] = Value::Null;
    }
    Json(d).into_response()
}

/// Hugging Face probe for the engine wizard: does the repo exist, is it
/// gated, and how large are the weights? Powers the VRAM traffic-light
/// without any hardcoded model catalog — works for any repo id.
/// Answers are cached for 5 minutes; failures are non-fatal by design.
async fn admin_hf_model_info(
    State(s): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let model = q.get("model").cloned().unwrap_or_default();
    let model = model.trim().trim_matches('/').to_string();
    if model.is_empty()
        || !model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
    {
        return Json(json!({"ok": false, "error": "invalid model id"}));
    }
    // HF_TOKEN from any managed backend can unlock gated repos for the probe.
    let cfg = s.cfg.get().await;
    let token = cfg
        .backends
        .iter()
        .filter_map(|b| b.managed.as_ref())
        .find_map(|m| m.env.get("HF_TOKEN").cloned())
        .filter(|t| !t.is_empty() && t != "***");

    static CACHE: std::sync::OnceLock<
        tokio::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Value)>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(Default::default()));
    if let Some((ts, v)) = cache.lock().await.get(&model) {
        if ts.elapsed() < std::time::Duration::from_secs(300) {
            return Json(v.clone());
        }
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .user_agent("loom-client")
        .build()
        .unwrap_or_default();
    let auth = |r: reqwest::RequestBuilder| match &token {
        Some(t) => r.bearer_auth(t),
        None => r,
    };
    let out = async {
        let meta_url = format!("https://huggingface.co/api/models/{model}");
        let meta = auth(client.get(&meta_url))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = meta.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err("model not found on huggingface.co".to_string());
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Ok(json!({
                "ok": true, "exists": true, "gated": true,
                "weights_bytes": Value::Null,
                "note": "gated or private repo — size unknown without access",
            }));
        }
        if !status.is_success() {
            return Err(format!("huggingface.co answered {status}"));
        }
        let mj: Value = meta.json().await.map_err(|e| e.to_string())?;
        let gated = matches!(
            mj.get("gated"),
            Some(Value::Bool(true)) | Some(Value::String(_))
        );
        // Weight bytes: sum safetensors files in the repo tree (lfs or plain).
        let tree_url =
            format!("https://huggingface.co/api/models/{model}/tree/main?recursive=true");
        let mut weights: u64 = 0;
        if let Ok(resp) = auth(client.get(&tree_url)).send().await {
            if let Ok(entries) = resp.json::<Vec<Value>>().await {
                for e in entries {
                    let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    if path.ends_with(".safetensors") {
                        let size = e
                            .get("lfs")
                            .and_then(|l| l.get("size"))
                            .and_then(|v| v.as_u64())
                            .or_else(|| e.get("size").and_then(|v| v.as_u64()))
                            .unwrap_or(0);
                        weights += size;
                    }
                }
            }
        }
        Ok(json!({
            "ok": true, "exists": true, "gated": gated,
            "weights_bytes": if weights > 0 { json!(weights) } else { Value::Null },
        }))
    }
    .await;
    let v = match out {
        Ok(v) => v,
        Err(e) => json!({"ok": false, "error": e}),
    };
    if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
        cache
            .lock()
            .await
            .insert(model, (std::time::Instant::now(), v.clone()));
    }
    Json(v)
}

async fn admin_update_backend(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<BackendBody>,
) -> Response {
    let mut b = body.backend;
    b.id = id.clone();
    admin_add_backend(State(s), Json(BackendBody { backend: b })).await
}

async fn admin_delete_backend(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    let res = s.cfg.update(|c| c.backends.retain(|b| b.id != id)).await;
    match res {
        Ok(_) => {
            let _ = s.cfg.persist().await;
            let cfg = s.cfg.get().await;
            s.backends.sync_from_config(&cfg).await;
            s.procs.sync_from_config(&cfg.backends).await;
            let deps: Vec<_> = cfg
                .backends
                .iter()
                .flat_map(|b| b.deployments.clone())
                .collect();
            s.scheduler.sync_deployments(&deps);
            s.connector.notify_capacity();
            s.connector.state().push_inventory().await;
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err(ErrorCode::Internal, e.to_string(), "admin"),
    }
}

/// Connectivity probe for the UI's "Test connection" button — hits the
/// endpoint's /v1/models without persisting anything.
#[derive(Debug, Deserialize)]
struct TestBody {
    endpoint: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    backend_type: String,
    #[serde(default)]
    api_version: String,
}

async fn admin_test_backend(State(_s): State<AppState>, Json(b): Json<TestBody>) -> Json<Value> {
    if let Err(e) = validate_endpoint(&b.endpoint) {
        return Json(json!({"ok": false, "error": e}));
    }
    // Build a throwaway adapter so the test exercises the real URL scheme /
    // auth headers of the selected backend type.
    let bt: loom_core::capability::BackendType =
        serde_json::from_value(json!(b.backend_type)).unwrap_or(BackendType::GenericOpenAi);
    let cfg = BackendConfig {
        id: "__test".into(),
        name: "__test".into(),
        backend_type: bt,
        endpoint: b.endpoint.clone(),
        api_key: b.api_key.clone(),
        deployments: vec![],
        enabled: true,
        remote: true,
        api_version: if b.api_version.is_empty() {
            "2024-10-21".into()
        } else {
            b.api_version.clone()
        },
        health_interval_secs: 15,
        managed: None,
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .unwrap_or_default();
    let adapter = crate::adapters::make_adapter(&cfg, client);
    let t = std::time::Instant::now();
    match adapter.list_models().await {
        Ok(models) => Json(json!({
            "ok": true,
            "latency_ms": t.elapsed().as_millis(),
            "models": models,
        })),
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

async fn admin_list_deployments(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    let mut out = Vec::new();
    for b in &cfg.backends {
        for d in &b.deployments {
            let caps = s.backends.capabilities(&d.id).await;
            let health = s.backends.health_of(&d.id).await;
            let resolved = s.backends.effective_model(&d.id).await;
            out.push(json!({
                "deployment": d,
                "backend_id": b.id,
                "backend_type": b.backend_type,
                "capabilities": caps,
                "health": health.map(|h| h.as_str()),
                "resolved_model": resolved,
            }));
        }
    }
    Json(json!({"deployments": out}))
}

async fn admin_list_requests(State(s): State<AppState>) -> Json<Value> {
    let reqs: Vec<RequestInfo> = s.requests.read().unwrap().values().cloned().collect();
    Json(json!({"requests": reqs}))
}

async fn admin_cancel_request(State(s): State<AppState>, Path(id): Path<String>) -> Json<Value> {
    let local = s.scheduler.cancel_request(&id);
    let tier2 = s.connector.abort_request(&id);
    Json(json!({"cancelled": local || tier2}))
}

async fn admin_get_sharing(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    Json(json!({
        "sharing_enabled": cfg.sharing_enabled,
        "pressure": cfg.pressure,
    }))
}

async fn admin_put_sharing(State(s): State<AppState>, Json(body): Json<Value>) -> Json<Value> {
    // Accept both "sharing_enabled" and the legacy UI field "enabled".
    let sharing = body
        .get("sharing_enabled")
        .or_else(|| body.get("enabled"))
        .and_then(|v| v.as_bool());
    if let Some(v) = sharing {
        let _ = s.cfg.update(|c| c.sharing_enabled = v).await;
        s.scheduler.set_sharing_enabled(v);
        s.connector.notify_capacity();
        info!(sharing = v, "sharing toggled via local admin");
    }
    if let Some(p) = body.get("pressure").and_then(|v| v.as_object()) {
        let num = |k: &str| p.get(k).and_then(|v| v.as_u64());
        let _ = s
            .cfg
            .update(|c| {
                if let Some(v) = p.get("enabled").and_then(|v| v.as_bool()) {
                    c.pressure.enabled = v;
                }
                if let Some(v) = num("cpu_pct") {
                    c.pressure.cpu_pct = v.min(100) as u8;
                }
                if let Some(v) = num("ram_pct") {
                    c.pressure.ram_pct = v.min(100) as u8;
                }
                if let Some(v) = p.get("unload_models").and_then(|v| v.as_bool()) {
                    c.pressure.unload_models = v;
                }
                if let Some(v) = num("cooldown_secs") {
                    c.pressure.cooldown_secs = v;
                }
            })
            .await;
        info!("pressure limits updated via local admin");
    }
    let cfg = s.cfg.get().await;
    Json(json!({
        "sharing_enabled": cfg.sharing_enabled,
        "pressure": cfg.pressure,
    }))
}

async fn admin_reprobe(State(s): State<AppState>) -> Json<Value> {
    s.backends.reprobe().await;
    s.connector.notify_capacity();
    Json(json!({"ok": true}))
}

async fn admin_connection(State(s): State<AppState>) -> Json<Value> {
    let session = s.connector.state().session_id.read().unwrap().clone();
    let cfg = s.cfg.get().await;
    Json(json!({
        "connected": s.connector.is_connected(),
        "session_id": session,
        "name": cfg.name,
        "server_url": cfg.primary_server_url(),
        "client_id": cfg.client_id,
        "enabled": cfg.connect_enabled,
    }))
}

/// Update identity/connectivity fields shown in the dashboard. Changing the
/// name or toggling the connection drops the session so the next hello
/// carries the fresh values.
async fn admin_put_connection(State(s): State<AppState>, Json(b): Json<Value>) -> Response {
    let name = b.get("name").and_then(|v| v.as_str()).map(str::to_string);
    let url = b
        .get("server_url")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let enabled = b.get("enabled").and_then(|v| v.as_bool());
    if let Some(n) = &name {
        if n.trim().is_empty() || n.len() > 128 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"name must be 1..128 chars"})),
            )
                .into_response();
        }
    }
    let _ = s
        .cfg
        .update(|c| {
            if let Some(n) = name {
                c.name = n.trim().to_string();
            }
            if let Some(u) = url {
                c.server_url = u.trim().to_string();
            }
            if let Some(e) = enabled {
                c.connect_enabled = e;
            }
        })
        .await;
    s.connector.notify_reconnect();
    Json(json!({"ok":true})).into_response()
}

async fn admin_metrics(State(_s): State<AppState>) -> Json<Value> {
    Json(json!({"note": "prometheus metrics at the dedicated listener when configured"}))
}

/// Admin notices pushed by the server. Persistent briefings first, then
/// newest. `undismissed` counts what the bell badge shows.
async fn admin_notes(State(s): State<AppState>) -> Json<Value> {
    let notes = s.notes.read().unwrap().clone();
    let undismissed = notes.iter().filter(|n| !n.dismissed).count();
    let mut ordered = notes;
    ordered.sort_by(|a, b| {
        b.persistent
            .cmp(&a.persistent)
            .then(b.created_at_unix.cmp(&a.created_at_unix))
    });
    Json(json!({"notes": ordered, "undismissed": undismissed}))
}

/// Client-local dismissal. Persistent briefings cannot be dismissed.
async fn admin_dismiss_note(
    State(s): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<Value> {
    let ok = crate::notes::dismiss(&s.notes, &id);
    if ok {
        crate::notes::save_notes(&s.notes_path, &s.notes);
    }
    Json(json!({"ok": ok}))
}

pub(crate) fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Check GitHub for a newer release vs CARGO_PKG_VERSION.
async fn admin_update_check() -> Json<Value> {
    let latest = fetch_latest_release().await;
    Json(json!({
        "current": env!("CARGO_PKG_VERSION"),
        "latest": latest.as_ref().map(|r| r.0.clone()),
        "url": latest.as_ref().map(|r| r.1.clone()),
    }))
}

/// Manual update trigger: checks the server manifest and applies a pending
/// release (`apply_staged` + process exit; the supervisor restarts us).
/// `?apply=0` only reports whether an update is available.
async fn admin_update_apply(
    State(s): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let cfg = s.cfg.get().await;
    if q.get("apply").map(|v| v.as_str()) == Some("0") {
        let base = crate::updater::manifest_base(&cfg.updater, cfg.primary_server_url());
        if base.is_empty() {
            return Json(json!({ "ok": false, "error": "no server configured" }));
        }
        return match crate::updater::check_for_update(
            &base,
            &cfg.updater.channel,
            crate::updater::arch(),
            env!("CARGO_PKG_VERSION"),
        )
        .await
        {
            Ok((st, _)) => Json(serde_json::to_value(st).unwrap_or_default()),
            Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
        };
    }
    let dir = s
        .cfg
        .path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    // On success run_once swaps the binary and exits — reply first.
    let cfg2 = cfg.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::updater::run_once(
            &cfg2.updater,
            cfg2.primary_server_url(),
            env!("CARGO_PKG_VERSION"),
            &dir,
            true,
        )
        .await
        {
            warn!(error = %e, "manual update failed");
        }
    });
    Json(json!({ "ok": true, "applying": true }))
}

pub(crate) async fn fetch_latest_release() -> Option<(String, String)> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .user_agent("loom-client")
        .build()
        .ok()?;
    let v: Value = client
        .get("https://api.github.com/repos/maxk2222/loom/releases/latest")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    Some((
        v["tag_name"].as_str()?.to_string(),
        v["html_url"].as_str()?.to_string(),
    ))
}

/// Finished-request history for charts.
async fn admin_history(State(s): State<AppState>) -> Json<Value> {
    let h: Vec<FinReq> = s.history.read().unwrap().iter().cloned().collect();
    Json(json!({ "history": h }))
}

/// Time-bucketed local capacity series for the history chart. Window keys
/// mirror the client UI picker; raw sums per bucket — the frontend derives
/// percentages exactly like the live path.
/// Continuous percentile over pre-sorted values — Postgres
/// `percentile_cont` semantics: linear interpolation at rank p·(n−1).
/// Empty input → None (serialises to null = an honest chart gap).
fn pct_sorted(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = p * (sorted.len() - 1) as f64;
    let (lo, hi) = (idx.floor() as usize, idx.ceil() as usize);
    Some(sorted[lo] + (idx - lo as f64) * (sorted[hi] - sorted[lo]))
}

async fn admin_capacity_series(
    State(s): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    // (span ms, bucket secs) — ~50-60 points per window, same targets as the
    // server's stats_window.
    let (span_ms, bucket_s) = match q.get("window").map(String::as_str) {
        Some("1h") => (3_600_000, 60),
        Some("6h") => (21_600_000, 432),
        Some("7d") => (604_800_000, 10_800),
        // "all" = the whole ring (~8 d) — same semantics as the history
        // picker's Infinity window, bounded by what we actually keep.
        Some("all") => (CAP_HIST_KEEP_MS, 14_400),
        _ => (86_400_000, 1_800),
    };
    let cutoff = now_ms() - span_ms;
    let bucket_ms = bucket_s * 1000;
    #[derive(Default)]
    struct BucketAcc {
        used: u64,
        budget: u64,
        slots_t: u64,
        slots_a: u64,
        n: u64,
        kv_pcts: Vec<f64>,
        slot_pcts: Vec<f64>,
    }
    let mut acc: std::collections::BTreeMap<i64, BucketAcc> = Default::default();
    for sm in s.cap_history.read().unwrap().iter() {
        if sm.ts < cutoff {
            continue;
        }
        let b = acc.entry(sm.ts / bucket_ms * bucket_ms).or_default();
        b.used += sm.used;
        b.budget += sm.budget;
        b.slots_t += sm.slots_t;
        b.slots_a += sm.slots_a;
        b.n += 1;
        // Same NULL rule as the server query: a tick only enters the
        // distribution when its denominator is real capacity.
        if sm.budget > 0 {
            b.kv_pcts.push(100.0 * sm.used as f64 / sm.budget as f64);
        }
        if sm.slots_t > 0 {
            b.slot_pcts
                .push(100.0 * sm.slots_a as f64 / sm.slots_t as f64);
        }
    }
    let buckets: Vec<Value> = acc
        .into_iter()
        .map(|(t, mut a)| {
            a.kv_pcts.sort_by(f64::total_cmp);
            a.slot_pcts.sort_by(f64::total_cmp);
            let n = a.n.max(1);
            json!({
                "t": t / 1000,
                "kv_used": a.used / n,
                "kv_budget": a.budget / n,
                "slots_total": a.slots_t / n,
                "slots_active": a.slots_a / n,
                "kv_p50": pct_sorted(&a.kv_pcts, 0.5),
                "kv_p95": pct_sorted(&a.kv_pcts, 0.95),
                "kv_p99": pct_sorted(&a.kv_pcts, 0.99),
                "slots_p50": pct_sorted(&a.slot_pcts, 0.5),
                "slots_p95": pct_sorted(&a.slot_pcts, 0.95),
                "slots_p99": pct_sorted(&a.slot_pcts, 0.99),
            })
        })
        .collect();
    Json(
        json!({ "window": q.get("window").cloned().unwrap_or_else(|| "24h".into()),
                 "bucket_secs": bucket_s, "buckets": buckets }),
    )
}

// ---------------- local UI auth (first-run wizard) ----------------

const LOCAL_SESSION_COOKIE: &str = "loom_local_session";
const SESSION_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

fn issue_session(s: &AppState) -> String {
    let token = loom_core::ids::opaque_token(32);
    s.sessions.write().unwrap().insert(
        loom_core::ids::sha256_hex(&token),
        now_ms() + SESSION_TTL_MS,
    );
    token
}

fn session_cookie(token: &str) -> String {
    format!("{LOCAL_SESSION_COOKIE}={token}; HttpOnly; Path=/; SameSite=Strict; Max-Age=604800")
}

/// Auth surface for the local UI: "open" (nothing configured), "setup"
/// (no user yet — show the first-run wizard), "login" (user exists).
async fn auth_status(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    let user_set = !cfg.local_api.user_hash.is_empty();
    let key_set = !cfg.local_api.api_key.is_empty();
    let mode = if user_set {
        "login"
    } else if !cfg.local_api.setup_done {
        "setup"
    } else if !key_set {
        "open"
    } else {
        "login"
    };
    Json(json!({"mode": mode, "user": cfg.local_api.user_name, "key_set": key_set}))
}

/// First-run wizard: create the local UI user. Only usable while no user
/// exists — afterwards it is closed permanently.
async fn local_setup(State(s): State<AppState>, Json(b): Json<Value>) -> Response {
    let name = b["username"].as_str().unwrap_or("").trim().to_string();
    let pw = b["password"].as_str().unwrap_or("").to_string();
    if name.is_empty() || pw.len() < 8 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"username required, password ≥ 8 chars"})),
        )
            .into_response();
    }
    let already = !s.cfg.get().await.local_api.user_hash.is_empty();
    if already {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"user already configured"})),
        )
            .into_response();
    }
    let hash = match argon2::Argon2::default().hash_password(
        pw.as_bytes(),
        &argon2::password_hash::SaltString::generate(&mut argon2::password_hash::rand_core::OsRng),
    ) {
        Ok(h) => h.to_string(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let name2 = name.clone();
    if s.cfg
        .update(|c| {
            c.local_api.user_name = name;
            c.local_api.user_hash = hash;
            c.local_api.setup_done = true;
        })
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let token = issue_session(&s);
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::SET_COOKIE, session_cookie(&token))
        .body(Body::from(
            serde_json::to_string(&json!({"ok":true,"user":name2})).unwrap(),
        ))
        .unwrap()
}

/// Sign in: `{username,password}` against the stored user, or `{api_key}`
/// matching the configured bearer key — both mint the same session cookie.
async fn local_login(State(s): State<AppState>, Json(b): Json<Value>) -> Response {
    let cfg = s.cfg.get().await;
    let ok = if let Some(k) = b["api_key"].as_str() {
        !cfg.local_api.api_key.is_empty() && k == cfg.local_api.api_key
    } else {
        let name_ok = b["username"].as_str().unwrap_or("") == cfg.local_api.user_name;
        let pw = b["password"].as_str().unwrap_or("");
        name_ok
            && !cfg.local_api.user_hash.is_empty()
            && argon2::password_hash::PasswordHash::new(&cfg.local_api.user_hash)
                .map(|h| {
                    argon2::Argon2::default()
                        .verify_password(pw.as_bytes(), &h)
                        .is_ok()
                })
                .unwrap_or(false)
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let token = issue_session(&s);
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::SET_COOKIE, session_cookie(&token))
        .body(Body::from(
            serde_json::to_string(&json!({"ok":true})).unwrap(),
        ))
        .unwrap()
}

async fn local_logout(State(s): State<AppState>, req: axum::extract::Request) -> Response {
    if let Some(tok) = req
        .headers()
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';')
                .filter_map(|p| p.trim().strip_prefix("loom_local_session="))
                .next()
        })
    {
        s.sessions
            .write()
            .unwrap()
            .remove(&loom_core::ids::sha256_hex(tok));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(
            axum::http::header::SET_COOKIE,
            "loom_local_session=; HttpOnly; Path=/; SameSite=Strict; Max-Age=0",
        )
        .body(Body::empty())
        .unwrap()
}

/// Dismiss the first-run wizard permanently without creating a user —
/// the API stays open on loopback (or stays protected by api_key if set).
async fn local_skip(State(s): State<AppState>) -> Response {
    let _ = s.cfg.update(|c| c.local_api.setup_done = true).await;
    Json(json!({"ok":true})).into_response()
}

/// Reveal the configured local API bearer key. The requester already
/// authenticated (session cookie or the key itself), so returning plaintext
/// is no weaker than reading config.toml on the host.
async fn auth_api_key_get(State(s): State<AppState>) -> Json<Value> {
    let cfg = s.cfg.get().await;
    Json(json!({
        "set": !cfg.local_api.api_key.is_empty(),
        "api_key": cfg.local_api.api_key,
        "bind": cfg.local_api.bind,
        "user_set": !cfg.local_api.user_hash.is_empty(),
    }))
}

/// Set or rotate the local API bearer key: `{rotate:true}` generates a fresh
/// `lk-` key, `{api_key:"…"}` installs a caller-supplied one (min 8 chars).
/// Cookie sessions survive the rotation; bearer callers must switch keys.
async fn auth_api_key_post(State(s): State<AppState>, Json(b): Json<Value>) -> Response {
    let key = if b["rotate"].as_bool().unwrap_or(false) {
        format!("lk-{}", loom_core::ids::opaque_token(20))
    } else if let Some(k) = b["api_key"].as_str() {
        let k = k.trim();
        if k.len() < 8 {
            return (
                StatusCode::BAD_REQUEST,
                "api_key needs at least 8 characters",
            )
                .into_response();
        }
        k.to_string()
    } else {
        return (
            StatusCode::BAD_REQUEST,
            "send {\"rotate\":true} or {\"api_key\":\"…\"}",
        )
            .into_response();
    };
    if s.cfg
        .update(|c| c.local_api.api_key = key.clone())
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Json(json!({"ok": true, "api_key": key})).into_response()
}

/// Clear the bearer key — the API drops to open mode (loopback semantics).
async fn auth_api_key_delete(State(s): State<AppState>) -> Response {
    if s.cfg
        .update(|c| c.local_api.api_key = String::new())
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Json(json!({"ok": true})).into_response()
}

#[cfg(test)]
mod tests {
    use super::pct_sorted;

    fn approx(a: Option<f64>, b: f64) -> bool {
        a.map(|x| (x - b).abs() < 1e-9).unwrap_or(false)
    }

    #[test]
    fn pct_sorted_empty_is_none() {
        assert_eq!(pct_sorted(&[], 0.5), None);
    }

    #[test]
    fn pct_sorted_single_value() {
        let v = vec![42.0];
        assert_eq!(pct_sorted(&v, 0.5), Some(42.0));
        assert_eq!(pct_sorted(&v, 0.0), Some(42.0));
        assert_eq!(pct_sorted(&v, 0.99), Some(42.0));
    }

    #[test]
    fn pct_sorted_matches_percentile_cont() {
        // Postgres percentile_cont(0.5) over [0,10,20,30]: rank 1.5 → 15
        let v = vec![0.0, 10.0, 20.0, 30.0];
        assert!(approx(pct_sorted(&v, 0.0), 0.0));
        assert!(approx(pct_sorted(&v, 0.5), 15.0));
        // p95: rank 2.85 → 20 + 0.85·10 = 28.5
        assert!(approx(pct_sorted(&v, 0.95), 28.5));
        assert!(approx(pct_sorted(&v, 1.0), 30.0));
        // p99 over two points: rank 0.99 → 19.9
        assert!(approx(pct_sorted(&[10.0, 20.0], 0.99), 19.9));
    }
}
