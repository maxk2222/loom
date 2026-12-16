import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../lib/api";
import { Badge, ConfirmModal, Field, Modal, Spinner, Toggle } from "./ui";
import { EngineWizard, WizardResult } from "./EngineWizard";

/** Server-admin control surface for client-managed vLLM engines.
 *  All operations are declarative: they write desired_config.backends and
 *  the client converges — offline clients apply on reconnect. */

interface ManagedEntry {
  backend_id: string;
  name?: string;
  running?: boolean;
  restart_at?: number;
  managed?: {
    mode: "binary" | "docker";
    autostart?: boolean;
    model: string;
    port: number;
    host?: string;
    image?: string;
    python?: string;
    gpu_memory_utilization?: number;
    extra_args?: string[];
    restart_policy?: string;
    hf_cache?: string;
    served_model_name?: string;
    env?: Record<string, string>;
    gpu_ids?: number[];
    max_model_len?: number;
  };
  deployments?: { id: string; name: string; model_name: string; enabled?: boolean }[];
  runtime?: {
    phase?: string;
    pid?: number;
    restarts?: number;
    last_error?: string;
    started_at_ms?: number;
    restart_required?: boolean;
    engine_port?: number;
    reported_at?: number;
  } | null;
  adoptable?: boolean;
}

interface FormState {
  name: string;
  mode: "binary" | "docker";
  model: string;
  port: string;
  image: string;
  python: string;
  gpuUtil: string;
  extraArgs: string;
  autostart: boolean;
  restartPolicy: string;
  hfCache: string;
  servedName: string;
  depName: string;
  envText: string;
  gpuIds: string;
  maxModelLen: string;
}

const emptyForm: FormState = {
  name: "", mode: "docker", model: "", port: "8000", image: "vllm/vllm-openai:v0.11.0",
  python: "", gpuUtil: "0.9", extraArgs: "", autostart: true, restartPolicy: "on-crash",
  hfCache: "", servedName: "", depName: "", envText: "", gpuIds: "", maxModelLen: "",
};

function phaseTone(phase?: string): "ok" | "warn" | "err" | "muted" {
  switch (phase) {
    case "running": return "ok";
    case "starting": case "stopping": case "backoff": return "warn";
    case "crashed": case "quarantined": return "err";
    default: return "muted";
  }
}

function fmtAgo(ms?: number): string {
  if (!ms) return "—";
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  return `${Math.floor(s / 3600)}h ago`;
}


// Ports already claimed by other engines on the same client are the only
// collision knowledge the server has — prefill past them.
function firstFreePort(entries: ManagedEntry[]): number {
  const used = new Set(entries.map((e) => e.managed?.port).filter((x): x is number => !!x));
  for (let p = 8000; p < 8030; p++) if (!used.has(p)) return p;
  return 8000;
}

function LogsViewer({ clientId, backend, onClose }: { clientId: string; backend: { id: string; name: string }; onClose: () => void }) {
  const q = useQuery({
    queryKey: ["managed-logs", clientId, backend.id],
    queryFn: () => api.get<{ lines: string[] }>(`/api/clients/${clientId}/managed/${backend.id}/logs?tail=300`),
    refetchInterval: 3000,
    retry: false,
  });
  const ref = useState(() => ({ el: null as HTMLPreElement | null }))[0];
  return (
    <Modal open title={`logs — ${backend.name}`} onClose={onClose} wide>
      {q.isLoading && <Spinner />}
      {q.error && <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{q.error instanceof Error ? q.error.message : "log pull failed"}</div>}
      {q.data && (
        <pre
          ref={(el) => { if (el && el.scrollHeight - el.scrollTop - el.clientHeight < 200) el.scrollTop = el.scrollHeight; ref.el = el; }}
          className="max-h-[60vh] overflow-auto rounded-lg bg-black/40 p-3 font-mono text-[11px] leading-relaxed text-text/90"
        >
          {q.data.lines.length ? q.data.lines.join("\n") : "(no log output yet)"}
        </pre>
      )}
      <div className="mt-2 text-[10px] text-muted">tail 300 · refreshes every 3 s · pulled live from the client — nothing is stored on the server</div>
    </Modal>
  );
}

export default function ManagedEngines({ clientId, clientName, online, onClose }: {
  clientId: string;
  clientName: string;
  online: boolean;
  onClose: () => void;
}) {
  const qc = useQueryClient();
  const q = useQuery({
    queryKey: ["managed", clientId],
    queryFn: () => api.get<{ managed: ManagedEntry[] }>(`/api/clients/${clientId}/managed`),
    refetchInterval: 5000,
  });
  const invalidate = () => qc.invalidateQueries({ queryKey: ["managed", clientId] });

  const [editing, setEditing] = useState<{ id: string; form: FormState; isNew: boolean } | null>(null);
  const [logsFor, setLogsFor] = useState<{ id: string; name: string } | null>(null);
  const [deleting, setDeleting] = useState<ManagedEntry | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const act = useMutation({
    mutationFn: async ({ path, body }: { path: string; body?: unknown }) => {
      if (body !== undefined) return api.post(path, body);
      return api.post(path, {});
    },
    onSuccess: invalidate,
    onError: (e) => setErr(e instanceof Error ? e.message : String(e)),
  });

  const openEdit = (e?: ManagedEntry) => {
    setErr(null);
    if (!e) {
      setEditing({ id: crypto.randomUUID(), form: { ...emptyForm }, isNew: true });
      return;
    }
    const m = e.managed;
    setEditing({
      id: e.backend_id,
      isNew: false,
      form: {
        name: e.name ?? "",
        mode: m?.mode ?? "docker",
        model: m?.model ?? "",
        port: String(m?.port ?? 8000),
        image: m?.image ?? "",
        python: m?.python ?? "",
        gpuUtil: String(m?.gpu_memory_utilization ?? 0.9),
        extraArgs: (m?.extra_args ?? []).join("\n"),
        autostart: m?.autostart ?? true,
        restartPolicy: m?.restart_policy ?? "on-crash",
        hfCache: m?.hf_cache ?? "",
        servedName: m?.served_model_name ?? "",
        depName: e.deployments?.[0]?.name ?? "",
        envText: Object.entries(m?.env ?? {}).map(([k, v]) => `${k}=${v}`).join("\n"),
        gpuIds: (m?.gpu_ids ?? []).join(","),
        maxModelLen: m?.max_model_len ? String(m.max_model_len) : "",
      },
    });
  };

  // Guided creation wizard — the expert form below stays for edits.
  const [wizardOpen, setWizardOpen] = useState(false);
  const [wizardBusy, setWizardBusy] = useState(false);

  const submitWizard = async (wr: WizardResult) => {
    setWizardBusy(true);
    setErr(null);
    try {
      const body: Record<string, unknown> = {
        name: wr.name,
        running: wr.startNow,
        managed: { ...wr.managed },
        deployments: [{
          id: crypto.randomUUID(),
          name: wr.deployment.name.trim() || wr.name,
          model_name: "auto",
          enabled: true,
        }],
      };
      await api.put(`/api/clients/${clientId}/managed/${crypto.randomUUID()}`, body);
      setWizardOpen(false);
      invalidate();
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    } finally {
      setWizardBusy(false);
    }
  };

  const save = async () => {
    if (!editing) return;
    const f = editing.form;
    const port = Number(f.port);
    const gpu = Number(f.gpuUtil);
    if (!f.name.trim() || !f.model.trim()) return setErr("name and model are required");
    if (!Number.isInteger(port) || port < 1 || port > 65535) return setErr("port must be 1-65535");
    if (!(gpu >= 0 && gpu <= 1)) return setErr("gpu utilization must be 0..1");
    const managed: Record<string, unknown> = {
      mode: f.mode,
      autostart: f.autostart,
      model: f.model.trim(),
      port,
      gpu_memory_utilization: gpu,
      restart_policy: f.restartPolicy,
      extra_args: f.extraArgs.split("\n").map((x) => x.trim()).filter(Boolean),
    };
    if (f.mode === "docker") managed.image = f.image.trim();
    if (f.python.trim()) managed.python = f.python.trim();
    if (f.hfCache.trim()) managed.hf_cache = f.hfCache.trim();
    if (f.servedName.trim()) managed.served_model_name = f.servedName.trim();
    // env is authoritative for the map: keys removed here are deleted
    // server-side; masked "•••" values round-trip as "unchanged".
    const env: Record<string, string> = {};
    for (const line of f.envText.split("\n")) {
      const t = line.trim();
      if (!t) continue;
      const eq = t.indexOf("=");
      if (eq < 1) return setErr(`env line without KEY= : "${t}"`);
      env[t.slice(0, eq).trim()] = t.slice(eq + 1);
    }
    managed.env = env;
    const gids = f.gpuIds.split(",").map((x) => x.trim()).filter(Boolean).map(Number);
    if (gids.some((g) => !Number.isInteger(g) || g < 0)) return setErr("gpu ids must be comma-separated integers");
    if (gids.length) managed.gpu_ids = gids;
    const mml = Number(f.maxModelLen);
    if (f.maxModelLen.trim() && Number.isInteger(mml) && mml > 0) managed.max_model_len = mml;
    const served = f.servedName.trim() || f.model.trim();
    const body: Record<string, unknown> = { name: f.name.trim(), managed };
    // Keep the deployment list stable on edit; seed a single deployment on
    // create so the engine is routable without a second step.
    if (editing.isNew) {
      body.deployments = [{
        id: crypto.randomUUID(),
        name: f.depName.trim() || `${f.name.trim()}`,
        model_name: served,
        enabled: true,
      }];
    }
    try {
      await api.put(`/api/clients/${clientId}/managed/${editing.id}`, body);
      setEditing(null);
      invalidate();
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    }
  };

  const entries = q.data?.managed ?? [];

  return (
    <Modal open title={`Managed engines — ${clientName}`} onClose={onClose} wide>
      <div className="space-y-4">
        {!online && (
          <div className="rounded border border-amber-400/30 bg-amber-400/10 px-3 py-2 text-xs text-amber-200">
            Client is offline — changes are queued in desired state and apply on reconnect.
          </div>
        )}
        {err && <div className="rounded border border-rose-400/30 bg-rose-400/10 px-3 py-2 text-xs text-rose-200">{err}</div>}
        {q.isLoading ? <Spinner /> : (
          <>
            {entries.length === 0 && (
              <div className="py-6 text-center text-sm text-muted">
                No managed engines — create one to have the client run vLLM under its own supervision.
              </div>
            )}
            {entries.map((e) => {
              const rt = e.runtime;
              return (
                <div key={e.backend_id} className="rounded border border-white/10 bg-white/[0.02] p-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium">{e.name ?? rt?.phase ? (e.name || "unnamed") : "unnamed"}</span>
                    {e.managed && <Badge tone="muted">{e.managed.mode}</Badge>}
                    {e.managed && <span className="font-mono text-xs text-muted">{e.managed.model}</span>}
                    {rt ? (
                      <Badge tone={phaseTone(rt.phase)}>{rt.phase ?? "unknown"}</Badge>
                    ) : (
                      <Badge tone="muted">no report</Badge>
                    )}
                    {rt?.restart_required && <Badge tone="warn">restart required</Badge>}
                    {e.adoptable && <Badge tone="accent">locally created</Badge>}
                    <span className="flex-1" />
                    {rt?.phase === "running" ? (
                      <button className="btn-secondary px-2 py-0.5 text-xs"
                        onClick={() => act.mutate({ path: `/api/clients/${clientId}/managed/${e.backend_id}/power`, body: { running: false } })}>
                        Stop
                      </button>
                    ) : (
                      <button className="btn-primary px-2 py-0.5 text-xs"
                        onClick={() => act.mutate({ path: `/api/clients/${clientId}/managed/${e.backend_id}/power`, body: { running: true } })}>
                        Start
                      </button>
                    )}
                    <button className="btn-secondary px-2 py-0.5 text-xs"
                      onClick={() => act.mutate({ path: `/api/clients/${clientId}/managed/${e.backend_id}/restart` })}>
                      Restart
                    </button>
                    <button className="btn-secondary px-2 py-0.5 text-xs" onClick={() => setLogsFor({ id: e.backend_id, name: e.name ?? e.backend_id })}>Logs</button>
                    {!e.adoptable && (
                      <button className="btn-secondary px-2 py-0.5 text-xs" onClick={() => openEdit(e)}>Edit</button>
                    )}
                    <button className="btn-danger px-2 py-0.5 text-xs" onClick={() => setDeleting(e)}>Delete</button>
                  </div>
                  {rt && (
                    <div className="mt-2 flex flex-wrap gap-x-4 gap-y-1 text-[11px] text-muted">
                      {rt.pid ? <span>pid {rt.pid}</span> : null}
                      {rt.engine_port ? <span>port {rt.engine_port}</span> : null}
                      {rt.restarts ? <span>restarts {rt.restarts}</span> : null}
                      {rt.reported_at ? <span>reported {fmtAgo(rt.reported_at)}</span> : null}
                      {rt.last_error && (
                        <span className="text-rose-300" title={rt.last_error}>
                          {rt.last_error.length > 120 ? rt.last_error.slice(0, 120) + "…" : rt.last_error}
                        </span>
                      )}
                    </div>
                  )}
                </div>
              );
            })}
            <div>
              <button className="btn-primary" onClick={() => setWizardOpen(true)}>+ New managed engine</button>
            </div>
          </>
        )}
      </div>

      {wizardOpen && (
        <EngineWizard
          open
          onClose={() => setWizardOpen(false)}
          onSubmit={submitWizard}
          busy={wizardBusy}
          initial={{ managed: { port: firstFreePort(entries) } }}
          title="New managed engine"
        />
      )}
      {editing && (
        <Modal open title={editing.isNew ? "New managed engine" : "Edit managed engine"} onClose={() => setEditing(null)}>
          <div className="grid grid-cols-2 gap-3">
            <Field label="Backend name">
              <input className="input" value={editing.form.name}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, name: ev.target.value } })} />
            </Field>
            <Field label="Launch mode">
              <select className="input" value={editing.form.mode}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, mode: ev.target.value as "binary" | "docker" } })}>
                <option value="docker">docker compose</option>
                <option value="binary">binary (venv python)</option>
              </select>
            </Field>
            <Field label="Model (HF id or path)">
              <input className="input font-mono" placeholder="Qwen/Qwen3-32B" value={editing.form.model}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, model: ev.target.value } })} />
            </Field>
            <Field label="Engine port">
              <input className="input font-mono" value={editing.form.port}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, port: ev.target.value } })} />
            </Field>
            {editing.form.mode === "docker" ? (
              <Field label="Image (pinned tag/digest)">
                <input className="input font-mono" value={editing.form.image}
                  onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, image: ev.target.value } })} />
              </Field>
            ) : (
              <Field label="Python (abs path, empty = system)">
                <input className="input font-mono" placeholder="/opt/vllm-venv/bin/python" value={editing.form.python}
                  onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, python: ev.target.value } })} />
              </Field>
            )}
            <Field label="GPU memory utilization (0-1)">
              <input className="input font-mono" value={editing.form.gpuUtil}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, gpuUtil: ev.target.value } })} />
            </Field>
            <Field label="Served model name (optional)">
              <input className="input font-mono" placeholder="defaults to model id" value={editing.form.servedName}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, servedName: ev.target.value } })} />
            </Field>
            <Field label="HF cache dir (optional)">
              <input className="input font-mono" placeholder="~/.cache/huggingface" value={editing.form.hfCache}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, hfCache: ev.target.value } })} />
            </Field>
            <Field label="Restart policy">
              <select className="input" value={editing.form.restartPolicy}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, restartPolicy: ev.target.value } })}>
                <option value="on-crash">on-crash</option>
                <option value="always">always</option>
                <option value="never">never</option>
              </select>
            </Field>
            {editing.isNew && (
              <Field label="Deployment name">
                <input className="input" placeholder="defaults to backend name" value={editing.form.depName}
                  onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, depName: ev.target.value } })} />
              </Field>
            )}
            <Field label="GPU ids (comma-sep, empty = all)">
              <input className="input font-mono" placeholder="0,1" value={editing.form.gpuIds}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, gpuIds: ev.target.value } })} />
            </Field>
            <Field label="Max model len (empty = engine default)">
              <input className="input font-mono" placeholder="1048576" value={editing.form.maxModelLen}
                onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, maxModelLen: ev.target.value } })} />
            </Field>
            <div className="col-span-2">
              <Field label="Extra vLLM args (one per line, shell-style quoting)">
                <textarea className="input font-mono text-xs" rows={3} placeholder="--enable-prefix-caching" value={editing.form.extraArgs}
                  onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, extraArgs: ev.target.value } })} />
              </Field>
            </div>
            <div className="col-span-2">
              <Field label="Environment (KEY=VALUE per line — secrets show as ••• and stay unchanged unless edited)">
                <textarea className="input font-mono text-xs" rows={3} placeholder={"HF_TOKEN=hf_…\nVLLM_USE_RUST_FRONTEND=1"} value={editing.form.envText}
                  onChange={(ev) => setEditing({ ...editing, form: { ...editing.form, envText: ev.target.value } })} />
              </Field>
            </div>
            <div className="col-span-2 flex items-center gap-2">
              <Toggle checked={editing.form.autostart}
                onChange={(v) => setEditing({ ...editing, form: { ...editing.form, autostart: v } })} />
              <span className="text-sm">Autostart with client</span>
            </div>
          </div>
          <div className="mt-4 flex justify-end gap-2">
            <button className="btn-secondary" onClick={() => setEditing(null)}>Cancel</button>
            <button className="btn-primary" onClick={save}>
              {editing.isNew ? "Create" : "Save"}
            </button>
          </div>
        </Modal>
      )}

      <ConfirmModal
        open={!!deleting}
        title="Delete managed engine"
        danger
        body={`The client stops the engine and removes the backend "${deleting?.name ?? deleting?.backend_id ?? ""}" with all its deployments. This applies on the client's next config sync.`}
        confirmLabel="Delete"
        onConfirm={async () => {
          if (!deleting) return;
          await api.del(`/api/clients/${clientId}/managed/${deleting.backend_id}`);
          setDeleting(null);
          invalidate();
        }}
        onClose={() => setDeleting(null)}
      />
    </Modal>
  );
}
