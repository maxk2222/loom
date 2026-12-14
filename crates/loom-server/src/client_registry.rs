//! Client registry: identity (Postgres) + live state (Redis) + sessions.

use crate::redisx::Rt;
use anyhow::Result;
use loom_core::ids::{sha256_hex, ClientId};
use loom_protocol::pb::{
    DeploymentCapacity, DeploymentReport, InventoryReport, ManagedBackendState,
};
use serde_json::{json, Value};
use sqlx::PgPool;

#[derive(Clone)]
pub struct ClientRegistry {
    pub db: PgPool,
    pub rt: Rt,
    /// Model routing snapshot — patched live so inventory reports reach the
    /// scheduler's capability filter without waiting for an admin reload.
    pub models: crate::model_registry::ModelRegistry,
}

#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct ClientRow {
    pub id: uuid::Uuid,
    pub name: String,
    pub status: String,
    pub last_seen_at: Option<chrono::DateTime<chrono::Utc>>,
    pub version: String,
    pub platform: String,
    pub labels: serde_json::Value,
    pub desired_config: serde_json::Value,
    pub config_version: i64,
    pub ui_url: String,
    pub advertise_addrs: serde_json::Value,
}

impl ClientRegistry {
    /// Validate a credential: either an enroll token (first connect, creates
    /// the client row + issues device credential) or a device credential.
    /// Returns (client_id, issued_device_credential_or_empty).
    pub async fn authenticate(
        &self,
        client_id: &str,
        credential: &str,
        name: &str,
        version: &str,
        platform: &str,
    ) -> Result<Option<(String, String)>> {
        if credential.is_empty() {
            return Ok(None);
        }
        let hash = sha256_hex(credential);
        if !client_id.is_empty() {
            // Existing client: match id + credential hash, must be active.
            let row: Option<(uuid::Uuid, String)> = sqlx::query_as(
                "SELECT id, status FROM clients WHERE id = $1::uuid AND credential_hash = $2",
            )
            .bind(client_id)
            .bind(&hash)
            .fetch_optional(&self.db)
            .await?;
            if let Some((id, status)) = row {
                if status != "active" {
                    return Ok(None);
                }
                // Name renames propagate on reconnect — skip silently when
                // the desired name is already taken by another client.
                sqlx::query(
                    "UPDATE clients SET last_seen_at = now(), version = $2, platform = $3,
                     name = CASE WHEN $4 <> '' AND NOT EXISTS (SELECT 1 FROM clients WHERE name = $4 AND id <> $1) THEN $4 ELSE name END
                     WHERE id = $1",
                )
                .bind(id)
                .bind(version)
                .bind(platform)
                .bind(name)
                .execute(&self.db)
                .await?;
                return Ok(Some((id.to_string(), String::new())));
            }
            return Ok(None);
        }

        // Enrollment: spend a use atomically — check + increment in one
        // statement or two concurrent enrolls with the same token both pass
        // `used < max_uses` and over-admit.
        let tok: Option<(uuid::Uuid,)> = sqlx::query_as(
            "UPDATE enroll_tokens SET used = used + 1
             WHERE token_hash = $1 AND used < max_uses AND expires_at > now()
             RETURNING id",
        )
        .bind(&hash)
        .fetch_optional(&self.db)
        .await?;
        if tok.is_none() {
            return Ok(None);
        }

        let device_cred = format!("dev_{}", loom_core::ids::opaque_token(32));
        let cred_hash = sha256_hex(&device_cred);
        let cid = ClientId::new().0;
        // RETURNING id: on a name conflict the existing row keeps its id — the
        // client must learn that id, not the freshly generated one, or every
        // subsequent credential check misses the row.
        let row_id: (uuid::Uuid,) = sqlx::query_as(
            "INSERT INTO clients (id, name, credential_hash, status, version, platform) VALUES ($1,$2,$3,'active',$4,$5)
             ON CONFLICT (name) DO UPDATE SET credential_hash=$3, status='active', version=$4, platform=$5, last_seen_at=now()
             RETURNING id",
        )
        .bind(cid)
        .bind(if name.is_empty() { "client" } else { name })
        .bind(&cred_hash)
        .bind(version)
        .bind(platform)
        .fetch_one(&self.db)
        .await?;
        Ok(Some((row_id.0.to_string(), device_cred)))
    }

    /// Mark a client + its deployments online; store session id. `via` is
    /// the listener kind the control stream arrived on ("mtls" | "plain" |
    /// "bootstrap"); `ui_url`/`addrs` are the client's self-advertised admin
    /// UI endpoint + interface addresses from Hello.
    pub async fn set_online(
        &self,
        client_id: &str,
        session_id: &str,
        version: &str,
        via: &str,
        ui_url: &str,
        addrs: &[String],
    ) -> Result<()> {
        // The field is client-controlled — before it becomes a clickable
        // dashboard link, enforce http(s) scheme + a parseable host so no
        // javascript:/data: payload can ever reach an admin's browser.
        let ui_url = sanitize_ui_url(ui_url);
        let mut c = self.rt.conn.clone();
        let _: () = redis::pipe()
            .cmd("HSET")
            .arg(self.rt.k(&format!("client:{client_id}")))
            .arg("online")
            .arg("1")
            .arg("session_id")
            .arg(session_id)
            .arg("last_hb")
            .arg(now_ms())
            .arg("version")
            .arg(version)
            .arg("via")
            .arg(via)
            .arg("ui_url")
            .arg(&ui_url)
            .ignore()
            .cmd("SET")
            .arg(self.rt.k(&format!("client:{client_id}:sess")))
            .arg(session_id)
            .ignore()
            .query_async(&mut c)
            .await?;
        sqlx::query(
            "UPDATE clients SET last_seen_at = now(), ui_url = $2, advertise_addrs = $3 WHERE id = $1::uuid",
        )
        .bind(client_id)
        .bind(&ui_url)
        .bind(serde_json::json!(sanitize_addrs(addrs)))
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Heartbeat bookkeeping.
    pub async fn heartbeat(&self, client_id: &str, session_id: &str) -> Result<()> {
        let mut c = self.rt.conn.clone();
        let _: bool = redis::cmd("HSET")
            .arg(self.rt.k(&format!("client:{client_id}")))
            .arg("last_hb")
            .arg(now_ms())
            .query_async(&mut c)
            .await
            .unwrap_or(false);
        // Dashboard freshness reads Postgres last_seen_at — refresh it from
        // heartbeats, throttled to one write per minute per client so the
        // write rate stays flat regardless of heartbeat interval.
        let first_in_window: Option<String> = redis::cmd("SET")
            .arg(self.rt.k(&format!("client:{client_id}:seen_write")))
            .arg("1")
            .arg("NX")
            .arg("EX")
            .arg(60)
            .query_async(&mut c)
            .await
            .unwrap_or(None);
        if first_in_window.is_some() {
            let _ = sqlx::query("UPDATE clients SET last_seen_at = now() WHERE id = $1::uuid")
                .bind(client_id)
                .execute(&self.db)
                .await;
        }
        let _ = session_id;
        Ok(())
    }

    /// Process an inventory report: upsert deployments (Postgres reported side),
    /// Deployment ids tombstoned via desired.deployments[id].removed —
    /// reports for these must not resurrect runtime state or DB rows.
    async fn removed_dep_ids(&self, client_id: &str) -> Vec<String> {
        let desired_deps: Value = sqlx::query_scalar(
            "SELECT COALESCE(desired_config->'deployments','{}'::jsonb) FROM clients WHERE id=$1::uuid",
        )
        .bind(client_id)
        .fetch_optional(&self.db)
        .await
        .unwrap_or_default()
        .unwrap_or_else(|| json!({}));
        desired_deps
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(_, v)| v["removed"].as_bool() == Some(true))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// update runtime dep hashes (Redis).
    pub async fn apply_inventory(&self, client_id: &str, inv: &InventoryReport) -> Result<()> {
        let mut c = self.rt.conn.clone();
        // Tombstones: deployments the admin hard-deleted carry
        // desired.deployments[id].removed — a report that still contains
        // one (sent before the ConfigPush landed) must not re-create the
        // row, and any row that slipped through gets deleted here.
        let removed_ids = self.removed_dep_ids(client_id).await;
        if !removed_ids.is_empty() {
            let _ = sqlx::query("DELETE FROM deployments WHERE id::text = ANY($1)")
                .bind(&removed_ids)
                .execute(&self.db)
                .await;
        }
        for d in &inv.deployments {
            if removed_ids.iter().any(|r| r == &d.deployment_id) {
                let _: () = redis::cmd("DEL")
                    .arg(self.rt.k(&format!("dep:{}", d.deployment_id)))
                    .arg(self.rt.k(&format!("dep:{}:leases", d.deployment_id)))
                    .query_async(&mut c)
                    .await
                    .unwrap_or(());
                continue;
            }
            upsert_deployment(&self.db, client_id, d).await?;
            write_dep_runtime(&mut c, &self.rt, client_id, d, None).await?;
            // Patch the routing snapshot: without this, fresh probe results
            // and enabled toggles only exist in Postgres/Redis while the
            // scheduler keeps filtering on the stale snapshot.
            let caps = d
                .capabilities
                .as_ref()
                .map(|cp| serde_json::from_value(dep_caps_json(cp)).unwrap_or_default());
            self.models
                .patch_deployment(&d.deployment_id, caps, Some(d.enabled))
                .await;
        }
        // Deployments no longer reported by the client → disable them so they
        // leave the routing pool (soft-delete: usage/history keep FK refs).
        let reported: Vec<String> = inv
            .deployments
            .iter()
            .map(|d| d.deployment_id.clone())
            .collect();
        let stale: Vec<String> = sqlx::query_scalar(
            "UPDATE deployments SET enabled=false, updated_at=now()
             WHERE client_id=$1::uuid AND enabled=true AND NOT (id::text = ANY($2))
             RETURNING id::text",
        )
        .bind(client_id)
        .bind(&reported)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default();
        for dep_id in &stale {
            let _: () = redis::cmd("HSET")
                .arg(self.rt.k(&format!("dep:{dep_id}")))
                .arg("state")
                .arg("unavailable")
                .query_async(&mut c)
                .await
                .unwrap_or(());
            self.models
                .patch_deployment(dep_id, None, Some(false))
                .await;
        }
        let caps: Vec<_> = inv
            .capacities
            .iter()
            .filter(|c| !removed_ids.iter().any(|r| r == &c.deployment_id))
            .cloned()
            .collect();
        self.apply_capacity(client_id, &caps, None).await?;
        write_managed_runtime(&mut c, &self.rt, client_id, &inv.managed_backends).await;
        Ok(())
    }

    /// Update runtime capacity hashes.
    pub async fn apply_capacity(
        &self,
        client_id: &str,
        caps: &[DeploymentCapacity],
        host: Option<&loom_protocol::pb::HostStats>,
    ) -> Result<()> {
        let mut c = self.rt.conn.clone();
        let removed_ids = self.removed_dep_ids(client_id).await;
        if let Some(h) = host {
            let _: () = redis::cmd("HSET")
                .arg(self.rt.k(&format!("client:{client_id}")))
                .arg("cpu_pct")
                .arg(h.cpu_pct)
                .arg("ram_pct")
                .arg(h.ram_pct)
                .arg("ram_used_bytes")
                .arg(h.ram_used_bytes)
                .arg("ram_total_bytes")
                .arg(h.ram_total_bytes)
                .arg("pressure")
                .arg(h.pressure as u32)
                .arg("has_gpu")
                .arg(h.has_gpu as u32)
                .arg("gpu_name")
                .arg(&h.gpu_name)
                .arg("gpu_util_pct")
                .arg(h.gpu_util_pct)
                .arg("gpu_mem_used_bytes")
                .arg(h.gpu_mem_used_bytes)
                .arg("gpu_mem_total_bytes")
                .arg(h.gpu_mem_total_bytes)
                .arg("stats_at")
                .arg(now_ms())
                .query_async(&mut c)
                .await?;
        }
        // A capacity report must never resurrect a disabled deployment: the
        // routing snapshot excludes it, but `state=available` on the runtime
        // hash would still paint a stale member healthy until the next
        // reconcile — and a stale session (pre-kick) could otherwise keep it
        // dispatchable.
        let disabled_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM deployments WHERE client_id=$1::uuid AND enabled=false",
        )
        .bind(client_id)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default();
        for cap in caps {
            if removed_ids.iter().any(|r| r == &cap.deployment_id)
                || disabled_ids.iter().any(|r| r == &cap.deployment_id)
            {
                continue;
            }
            let key = self.rt.k(&format!("dep:{}", cap.deployment_id));
            let state = if cap.accepting {
                "available"
            } else {
                "draining"
            };
            // Capacity fields land atomically in one Lua script. `tier2_free`
            // is recomputed server-side from the lease set — the client's own
            // `free` value is telemetry only (`tier2_reported_free`): leases
            // are server-authoritative, and a stale report would otherwise
            // clobber the HINCRBY bookkeeping and starve/over-admit the queue
            // (same hazard `kv_used` is already protected against below).
            // `health`/`kv_reported_used` stay conditional inside the script:
            // "" = older client without health reporting, 0 = cannot measure.
            let _: i64 = redis::Script::new(crate::lua::CAPACITY_APPLY)
                .key(&key)
                .key(self.rt.k(&format!("dep:{}:leases", cap.deployment_id)))
                .arg(cap.tier2_total)
                .arg(cap.inflight_local)
                .arg(cap.inflight_tier2)
                .arg(&cap.sharing_mode)
                .arg(state)
                .arg(cap.pressure_gated as u32)
                .arg(now_ms())
                .arg(&cap.health)
                .arg(cap.kv_used_tokens)
                .arg(cap.tier2_free)
                .invoke_async(&mut c)
                .await?;
            // Reported config lands in Postgres — the columns are a mirror of
            // what the client last reported (0 while private/disabled), not
            // admin intent (that lives in clients.desired_config). NULLIF(0)
            // on max_concurrent/local_reserve keeps old clients that do not
            // send the fields from clobbering stored values; the
            // IS DISTINCT FROM guard avoids write churn at heartbeat cadence.
            let _ = sqlx::query(
                "UPDATE deployments
                 SET tier2_max = $2,
                     sharing_mode = COALESCE(NULLIF($3,''), sharing_mode),
                     max_concurrent = COALESCE(NULLIF($4,0), max_concurrent),
                     local_reserve = COALESCE(NULLIF($5,0), local_reserve),
                     updated_at = now()
                 WHERE id = $1::uuid
                   AND (tier2_max, sharing_mode, max_concurrent, local_reserve)
                       IS DISTINCT FROM (
                           $2,
                           COALESCE(NULLIF($3,''), sharing_mode),
                           COALESCE(NULLIF($4,0), max_concurrent),
                           COALESCE(NULLIF($5,0), local_reserve))",
            )
            .bind(&cap.deployment_id)
            .bind(cap.tier2_total as i32)
            .bind(&cap.sharing_mode)
            .bind(cap.max_concurrent as i32)
            .bind(cap.local_reserve as i32)
            .execute(&self.db)
            .await;
            // Adapter-derived budget feeds the effective budget when no admin
            // override exists. 0 = client cannot measure → leave stored value.
            if cap.kv_budget_tokens > 0 {
                let res: Result<_, _> = sqlx::query(
                    "UPDATE deployments SET reported_kv_budget_tokens = $2 \
                     WHERE id = $1::uuid \
                       AND reported_kv_budget_tokens IS DISTINCT FROM $2",
                )
                .bind(&cap.deployment_id)
                .bind(cap.kv_budget_tokens as i64)
                .execute(&self.db)
                .await;
                // Only repatch the routing snapshot when the stored value
                // actually changed — the COALESCE read belongs to the
                // registry so the admin override always wins correctly.
                if res.map(|r| r.rows_affected() > 0).unwrap_or(false) {
                    self.models.patch_kv_budget(&cap.deployment_id).await;
                }
            }
        }
        // wake the scheduler
        self.rt.publish("ev:capacity", "1").await.ok();
        Ok(())
    }

    /// Client went offline: run CLIENT_OFFLINE lua across its dep keys,
    /// return (requeue_request_ids, fail_request_ids).
    /// Mark a client offline and reap its leases — but only when the
    /// disconnecting stream is still the current session. A stale duplicate
    /// connection dying after a fresh Hello must not touch the live session's
    /// online flag, dep states or leases.
    pub async fn client_offline(
        &self,
        client_id: &str,
        session_id: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut c = self.rt.conn.clone();
        let current: Option<String> = redis::cmd("HGET")
            .arg(self.rt.k(&format!("client:{client_id}")))
            .arg("session_id")
            .query_async(&mut c)
            .await
            .unwrap_or(None);
        if current.as_deref() != Some(session_id) {
            return Ok((vec![], vec![]));
        }
        // find dep ids for this client
        let dep_ids: Vec<String> =
            sqlx::query_scalar("SELECT id::text FROM deployments WHERE client_id = $1::uuid")
                .bind(client_id)
                .fetch_all(&self.db)
                .await
                .unwrap_or_default();
        if dep_ids.is_empty() {
            // No deployments to reap — still mark the client offline, but only
            // if the session check still holds.
            let _: String = redis::Script::new(
                "if redis.call('HGET', KEYS[1], 'session_id') == ARGV[1] \
                 then redis.call('HSET', KEYS[1], 'online', '0') return 'OK' \
                 else return 'STALE' end",
            )
            .key(self.rt.k(&format!("client:{client_id}")))
            .arg(session_id)
            .invoke_async(&mut c)
            .await
            .unwrap_or_default();
            return Ok((vec![], vec![]));
        }
        let mut keys = Vec::new();
        // client hash first: the script re-checks session ownership
        // atomically so a stale disconnect can never reap a newer session's
        // leases.
        keys.push(self.rt.k(&format!("client:{client_id}")));
        for d in &dep_ids {
            keys.push(self.rt.k(&format!("dep:{d}")));
            keys.push(self.rt.k(&format!("dep:{d}:leases")));
        }
        let script = redis::Script::new(crate::lua::CLIENT_OFFLINE);
        let res: redis::Value = script
            .key(keys)
            .arg(session_id)
            .invoke_async(&mut c)
            .await
            .unwrap_or(redis::Value::Nil);
        let res: Vec<Vec<String>> = redis::from_redis_value(&res).unwrap_or_default();
        let reserved = res.first().cloned().unwrap_or_default();
        let active = res.get(1).cloned().unwrap_or_default();
        Ok((reserved, active))
    }

    /// Fetch deployment runtime state.
    pub async fn dep_runtime(&self, dep_id: &str) -> Result<Option<DepRuntime>> {
        let mut c = self.rt.conn.clone();
        let v: Option<std::collections::HashMap<String, String>> = redis::cmd("HGETALL")
            .arg(self.rt.k(&format!("dep:{dep_id}")))
            .query_async(&mut c)
            .await?;
        let Some(m) = v else { return Ok(None) };
        if m.is_empty() {
            return Ok(None);
        }
        Ok(Some(DepRuntime {
            state: m.get("state").cloned().unwrap_or_default(),
            health: m.get("health").cloned().unwrap_or_default(),
            tier2_free: m
                .get("tier2_free")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            tier2_total: m
                .get("tier2_total")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            client_id: m.get("client_id").cloned().unwrap_or_default(),
            pressure_gated: m.get("pressure_gated").map(|v| v == "1").unwrap_or(false),
            kv_used: m.get("kv_used").and_then(|v| v.parse().ok()).unwrap_or(0),
        }))
    }

    /// All deployments whose runtime state is `available`.
    pub async fn available_deployments(&self) -> Result<Vec<String>> {
        // Deployments live in Postgres (identity); runtime availability in Redis.
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id::text FROM deployments WHERE enabled = true")
                .fetch_all(&self.db)
                .await?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(rt) = self.dep_runtime(&id).await? {
                if rt.state == "available" && rt.tier2_free > 0 && rt.health != "down" {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }

    /// Live client view for the dashboard (Postgres + Redis merge).
    pub async fn live_clients(&self) -> Result<Vec<serde_json::Value>> {
        let rows: Vec<ClientRow> = sqlx::query_as(
            "SELECT id, name, status, last_seen_at, version, platform, labels, desired_config, config_version, ui_url, advertise_addrs FROM clients ORDER BY name",
        )
        .fetch_all(&self.db)
        .await?;
        let mut out = Vec::new();
        for r in rows {
            let cid = r.id.to_string();
            let mut c = self.rt.conn.clone();
            let vals: Vec<Option<String>> = redis::cmd("HMGET")
                .arg(self.rt.k(&format!("client:{cid}")))
                .arg("online")
                .arg("cpu_pct")
                .arg("ram_pct")
                .arg("ram_used_bytes")
                .arg("ram_total_bytes")
                .arg("has_gpu")
                .arg("gpu_name")
                .arg("gpu_util_pct")
                .arg("gpu_mem_used_bytes")
                .arg("gpu_mem_total_bytes")
                .arg("stats_at")
                .arg("last_hb")
                .arg("via")
                .arg("ui_url")
                .query_async(&mut c)
                .await
                .unwrap_or_default();
            let f = |i: usize| vals.get(i).and_then(|v| v.clone());
            let num = |i: usize| f(i).and_then(|s| s.parse::<f64>().ok());
            // Effective liveness: online flag AND a heartbeat younger than
            // the watcher's stale threshold (45s) — a crashed client can
            // leave online=1 behind long after its stream died.
            let hb_fresh = num(11)
                .map(|t| crate::client_registry::now_ms() - t as i64 <= 45_000)
                .unwrap_or(false);
            let live = f(0).as_deref() == Some("1") && hb_fresh;
            out.push(json!({
                "id": cid,
                "name": r.name,
                "status": if live { r.status.as_str() } else { "offline" },
                "enrollment_status": r.status,
                "online": live,
                "last_seen_at": r.last_seen_at,
                "version": r.version,
                "platform": r.platform,
                "labels": r.labels,
                "config_version": r.config_version,
                "ui_url": r.ui_url,
                "addrs": r.advertise_addrs,
                "via": f(12),
                "stats": if f(10).is_some() { json!({
                    "cpu_pct": num(1),
                    "ram_pct": num(2),
                    "ram_used_bytes": num(3),
                    "ram_total_bytes": num(4),
                    "gpu": if f(5).as_deref() == Some("1") { json!({
                        "name": f(6),
                        "util_pct": num(7),
                        "mem_used_bytes": num(8),
                        "mem_total_bytes": num(9),
                    }) } else { serde_json::Value::Null },
                    "at": num(10),
                }) } else { serde_json::Value::Null },
            }));
        }
        Ok(out)
    }
}

#[derive(Debug)]
pub struct DepRuntime {
    pub state: String,
    /// Client-reported generation health: "healthy" | "degraded" | "down" |
    /// "unknown". `down` (crash breaker open, or a dead backend) must be
    /// excluded from routing even while `state` still reads available.
    pub health: String,
    pub tier2_free: u32,
    pub tier2_total: u32,
    pub client_id: String,
    /// Closed by the client's local pressure monitor (cpu/ram over limits).
    pub pressure_gated: bool,
    /// Server-side KV tokens currently reserved by live leases.
    pub kv_used: i64,
}

/// pb::Capabilities → the JSON shape stored in deployments.capabilities and
/// parsed into loom_core::Capabilities for the routing snapshot.
fn dep_caps_json(c: &loom_protocol::pb::Capabilities) -> serde_json::Value {
    json!({
        "chat": c.chat, "completions": c.completions, "embeddings": c.embeddings,
        "tools": c.tools, "vision": c.vision, "json_mode": c.json_mode,
        "streaming": c.streaming, "context_length": c.context_length,
        "modalities": c.modalities,
        "images": c.images, "audio_speech": c.audio_speech,
        "audio_transcription": c.audio_transcription,
        "audio_translation": c.audio_translation, "video": c.video,
        "video_input": c.video_input,
    })
}

async fn upsert_deployment(db: &PgPool, client_id: &str, d: &DeploymentReport) -> Result<()> {
    let caps = d.capabilities.as_ref().map(dep_caps_json);
    sqlx::query(
        "INSERT INTO deployments (id, client_id, name, backend_type, endpoint_url, model_name, capabilities, enabled, reported)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (id) DO UPDATE SET name=$3, backend_type=$4, endpoint_url=$5,
           model_name=$6, capabilities=$7, reported=$9, updated_at=now()",
    )
    .bind(&d.deployment_id)
    .bind(client_id)
    .bind(&d.name)
    .bind(&d.backend_type)
    .bind(&d.endpoint_url)
    .bind(&d.model_name)
    .bind(caps.unwrap_or_else(|| json!({})))
    .bind(d.enabled)
    .bind(json!({"health": d.health}))
    .execute(db)
    .await?;
    Ok(())
}

async fn write_dep_runtime(
    c: &mut redis::aio::ConnectionManager,
    rt: &Rt,
    client_id: &str,
    d: &DeploymentReport,
    state: Option<&str>,
) -> Result<()> {
    let key = rt.k(&format!("dep:{}", d.deployment_id));
    let mut pipe = redis::pipe();
    pipe.cmd("HSET")
        .arg(&key)
        .arg("client_id")
        .arg(client_id)
        .arg("model_name")
        .arg(&d.model_name)
        .arg("health")
        .arg(&d.health)
        .arg("last_report")
        .arg(now_ms());
    if let Some(s) = state {
        pipe.arg("state").arg(s);
    }
    // capabilities JSON for routing filter + admin views — keep in sync
    // with the full shape written to Postgres.
    if let Some(cp) = &d.capabilities {
        pipe.arg("capabilities")
            .arg(serde_json::to_string(&dep_caps_json(cp)).unwrap_or_default());
    }
    let _: () = pipe.ignore().query_async(c).await?;
    Ok(())
}

/// Full-replace per-client managed-engine runtime state (vLLM process
/// supervision). Metadata only — no logs, no engine internals. Lives in
/// Redis alongside other ephemeral runtime state; the admin UI joins it
/// onto deployments via the reported `deployment_ids`. Last-known state
/// persists while a client is offline — the dashboard greys it by client
/// status rather than trusting it as live.
async fn write_managed_runtime(
    c: &mut redis::aio::ConnectionManager,
    rt: &Rt,
    client_id: &str,
    states: &[ManagedBackendState],
) {
    let key = rt.k(&format!("client:{client_id}:managed"));
    if states.is_empty() {
        let _: () = redis::cmd("DEL")
            .arg(&key)
            .query_async(c)
            .await
            .unwrap_or(());
        return;
    }
    let arr: Vec<Value> = states
        .iter()
        .map(|m| {
            json!({
                "backend_id": m.backend_id,
                "backend_name": m.backend_name,
                "mode": m.mode,
                "phase": m.phase,
                "model": m.model,
                "pid": m.pid,
                "restarts": m.restarts,
                "last_error": m.last_error,
                "started_at_ms": m.started_at_ms,
                "restart_required": m.restart_required,
                "engine_port": m.engine_port,
                "deployment_ids": m.deployment_ids,
                "reported_at": now_ms(),
            })
        })
        .collect();
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg(serde_json::to_string(&arr).unwrap_or_default())
        .query_async(c)
        .await
        .unwrap_or(());
}

pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Client-supplied admin UI URL → only keep well-formed http(s) URLs with a
/// parseable host:port. Anything else (empty, javascript:, relative) stores
/// as "" so the dashboard never renders a client-controlled link payload.
pub fn sanitize_ui_url(raw: &str) -> String {
    let rest = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"));
    let Some(rest) = rest else {
        return String::new();
    };
    let hostport = rest.split('/').next().unwrap_or("");
    let host = hostport
        .strip_prefix('[')
        .and_then(|h| h.split(']').next())
        .unwrap_or_else(|| hostport.split(':').next().unwrap_or(""));
    if host.is_empty() || host.chars().any(|c| c.is_whitespace()) {
        return String::new();
    }
    raw.to_string()
}

/// Client-supplied interface addresses → keep only strings that actually
/// parse as IP literals (drops injected text/HTML before JSONB storage).
pub fn sanitize_addrs(addrs: &[String]) -> Vec<String> {
    addrs
        .iter()
        .filter(|a| a.parse::<std::net::IpAddr>().is_ok())
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capacity reports must persist the client's reported config into
    /// `deployments` — and fields older clients do not send (0) must not
    /// clobber stored values. Env-gated: needs LOOM_TEST_DATABASE_URL +
    /// LOOM_TEST_REDIS_URL (see AGENTS.md).
    #[tokio::test]
    async fn capacity_report_persists_reported_config() {
        let (Some(db_url), Some(redis_url)) = (
            loom_testkit::harness::test_database_url(),
            loom_testkit::harness::test_redis_url(),
        ) else {
            return;
        };
        let db = PgPool::connect(&db_url).await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        let rt = Rt::connect(&redis_url, &format!("loom:test:{}:", uuid::Uuid::new_v4()))
            .await
            .unwrap();
        let reg = ClientRegistry {
            db: db.clone(),
            rt,
            models: crate::model_registry::ModelRegistry::new(db.clone()),
        };
        let client_id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO clients (id, name, credential_hash, status) VALUES ($1::uuid, $2, 'h', 'active')")
            .bind(&client_id)
            .bind(format!("t-{}", &client_id[..8]))
            .execute(&db)
            .await
            .unwrap();
        let dep_id = uuid::Uuid::new_v4().to_string();
        upsert_deployment(
            &db,
            &client_id,
            &loom_protocol::pb::DeploymentReport {
                deployment_id: dep_id.clone(),
                name: "d".into(),
                backend_type: "vllm".into(),
                endpoint_url: "http://x".into(),
                model_name: "m".into(),
                capabilities: None,
                enabled: true,
                health: "healthy".into(),
            },
        )
        .await
        .unwrap();
        let cap = |t2: u32, mc: u32, lr: u32| loom_protocol::pb::DeploymentCapacity {
            deployment_id: dep_id.clone(),
            tier2_total: t2,
            tier2_free: t2,
            sharing_mode: "shared".into(),
            accepting: true,
            health: "healthy".into(),
            max_concurrent: mc,
            local_reserve: lr,
            ..Default::default()
        };
        // New client reports full config → all columns mirror the report.
        reg.apply_capacity(&client_id, &[cap(8, 20, 1)], None)
            .await
            .unwrap();
        let row: (i32, String, i32, i32) = sqlx::query_as(
            "SELECT tier2_max, sharing_mode, max_concurrent, local_reserve FROM deployments WHERE id=$1::uuid",
        )
        .bind(&dep_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row, (8, "shared".to_string(), 20, 1));
        // Old client omits max_concurrent/local_reserve (0) → those
        // columns keep their stored values while the rest still syncs.
        reg.apply_capacity(&client_id, &[cap(5, 0, 0)], None)
            .await
            .unwrap();
        let row: (i32, String, i32, i32) = sqlx::query_as(
            "SELECT tier2_max, sharing_mode, max_concurrent, local_reserve FROM deployments WHERE id=$1::uuid",
        )
        .bind(&dep_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row, (5, "shared".to_string(), 20, 1));
        // A later report with changed config lands in full.
        reg.apply_capacity(&client_id, &[cap(6, 30, 2)], None)
            .await
            .unwrap();
        let row: (i32, String, i32, i32) = sqlx::query_as(
            "SELECT tier2_max, sharing_mode, max_concurrent, local_reserve FROM deployments WHERE id=$1::uuid",
        )
        .bind(&dep_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row, (6, "shared".to_string(), 30, 2));
    }

    /// The JSON written to deployments.capabilities / Redis must round-trip
    /// into loom_core::Capabilities — the scheduler filters on that shape.
    #[test]
    fn dep_caps_json_roundtrips_into_core_capabilities() {
        let pb = loom_protocol::pb::Capabilities {
            chat: true,
            vision: true,
            streaming: true,
            context_length: 262144,
            modalities: vec!["image".into()],
            images: true,
            audio_speech: true,
            video: true,
            ..Default::default()
        };
        let caps: loom_core::capability::Capabilities =
            serde_json::from_value(dep_caps_json(&pb)).unwrap();
        assert!(caps.vision);
        assert!(caps.images && caps.audio_speech && caps.video);
        assert_eq!(caps.context_length, 262144);
        assert!(caps.modalities.contains("image"));
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    #[test]
    fn ui_url_accepts_http_and_https() {
        assert_eq!(
            sanitize_ui_url("http://192.168.3.10:8392"),
            "http://192.168.3.10:8392"
        );
        assert_eq!(
            sanitize_ui_url("https://node.ts.net:8392/ui"),
            "https://node.ts.net:8392/ui"
        );
        assert_eq!(sanitize_ui_url("http://[::1]:8392"), "http://[::1]:8392");
    }

    #[test]
    fn ui_url_rejects_non_http_schemes() {
        assert_eq!(sanitize_ui_url("javascript:alert(1)"), "");
        assert_eq!(sanitize_ui_url("data:text/html,x"), "");
        assert_eq!(sanitize_ui_url(""), "");
        assert_eq!(sanitize_ui_url("ftp://x"), "");
        assert_eq!(sanitize_ui_url("http://"), "");
    }

    #[test]
    fn addrs_keeps_ip_literals_only() {
        let out = sanitize_addrs(&[
            "192.168.3.10".to_string(),
            "100.64.1.2".to_string(),
            "not-an-ip".to_string(),
            "<script>".to_string(),
        ]);
        assert_eq!(out, vec!["192.168.3.10", "100.64.1.2"]);
    }
}
