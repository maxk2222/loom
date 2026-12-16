import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Play, PlugZap, Plus, RefreshCw, RotateCcw, ScrollText, Square, Trash2 } from "lucide-react";
import { useState } from "react";
import { api } from "../../lib/api";
import { fmtMs } from "../../lib/format";
import { Badge, Card, ConfirmModal, Empty, Field, Modal, PageHeader, Select, Spinner, Toggle } from "../../components/ui";
import { EngineCard } from "../../components/EngineCard";
import { EngineWizard, WizardResult } from "../../components/EngineWizard";

interface CapsForm {
  vision?: boolean;
  video_input?: boolean;
  tools?: boolean;
  json_mode?: boolean;
  modalities?: string[];
}

interface DepForm {
  auto_load?: boolean;
  id: string;
  name: string;
  model_name: string;
  resolved_model?: string | null;
  max_concurrent: number;
  local_reserve: number;
  tier2_max: number;
  sharing_mode: string;
  enabled: boolean;
  capability_overrides?: boolean;
  capabilities?: CapsForm;
}

interface ManagedForm {
  mode: string;
  autostart: boolean;
  model: string;
  served_model_name?: string;
  port: number;
  host: string;
  python: string;
  image: string;
  gpu_ids: number[];
  gpu_memory_utilization: number;
  max_model_len: number;
  extra_args: string[];
  env: Record<string, string>;
  restart_policy: string;
  hf_cache: string;
}

interface ProcState {
  phase: string;
  desired_running: boolean;
  pid?: number | null;
  container?: string | null;
  started_at_ms?: number | null;
  restarts: number;
  last_error: string;
  restart_required: boolean;
  engine_port: number;
}

interface BackendForm {
  id: string;
  name: string;
  backend_type: string;
  endpoint: string;
  api_key: string;
  has_api_key?: boolean;
  enabled: boolean;
  remote?: boolean;
  api_version?: string;
  health_interval_secs: number;
  deployments: DepForm[];
  detected_models?: { model: string; loaded: boolean }[];
  managed?: ManagedForm | null;
  process?: ProcState;
}

interface DetectInfo {
  supported: boolean;
  reason: string;
  docker_compose: boolean;
  docker_version: string;
  docker_accessible: boolean;
  docker_error: string;
  vllm_binary: boolean;
  python3: boolean;
  default_image: string;
  gpu?: { name: string; mem_total_bytes?: number | null } | null;
}

const EMPTY_MANAGED: ManagedForm = {
  mode: "binary",
  autostart: true,
  model: "",
  port: 8000,
  host: "127.0.0.1",
  python: "",
  image: "vllm/vllm-openai:v0.11.0",
  gpu_ids: [],
  gpu_memory_utilization: 0.9,
  max_model_len: 0,
  extra_args: [],
  env: {},
  restart_policy: "on-crash",
  hf_cache: "",
};

const PHASE_TONE: Record<string, "ok" | "warn" | "err" | "muted" | "accent"> = {
  running: "ok",
  starting: "warn",
  stopping: "warn",
  backoff: "warn",
  stopped: "muted",
  crashed: "err",
  quarantined: "err",
};

function fmtUptime(startedAt?: number | null): string {
  if (!startedAt) return "";
  const secs = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
  if (secs < 60) return `${secs}s`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m`;
  return `${Math.floor(secs / 3600)}h${Math.floor((secs % 3600) / 60)}m`;
}

const EMPTY_DEP: DepForm = {
  id: "",
  name: "",
  model_name: "",
  max_concurrent: 4,
  local_reserve: 1,
  tier2_max: 2,
  sharing_mode: "shared",
  enabled: true,
  auto_load: false,
};

const EMPTY_BACKEND: BackendForm = {
  id: "",
  name: "",
  backend_type: "ollama",
  endpoint: "",
  api_key: "",
  enabled: true,
  remote: false,
  api_version: "2024-10-21",
  health_interval_secs: 15,
  deployments: [{ ...EMPTY_DEP }],
};

const TYPE_OPTS = [
  { value: "ollama", label: "Ollama" },
  { value: "vllm", label: "vLLM" },
  { value: "generic_open_ai", label: "OpenAI-compatible" },
  { value: "llama_cpp", label: "llama.cpp" },
  { value: "azure_open_ai", label: "Azure OpenAI" },
  { value: "anthropic", label: "Anthropic" },
];

// Hosted provider presets: endpoint + type + remote flag only —
// name/key/models stay user-supplied.
const PRESETS = [
  { id: "", label: "custom / self-hosted" },
  { id: "openrouter", label: "OpenRouter", name: "openrouter", endpoint: "https://openrouter.ai/api", backend_type: "generic_open_ai" },
  { id: "groq", label: "Groq", name: "groq", endpoint: "https://api.groq.com/openai", backend_type: "generic_open_ai" },
  { id: "together", label: "Together AI", name: "together", endpoint: "https://api.together.xyz", backend_type: "generic_open_ai" },
  { id: "fireworks", label: "Fireworks AI", name: "fireworks", endpoint: "https://api.fireworks.ai/inference", backend_type: "generic_open_ai" },
  { id: "deepinfra", label: "DeepInfra", name: "deepinfra", endpoint: "https://api.deepinfra.com", backend_type: "generic_open_ai" },
  { id: "openai", label: "OpenAI", name: "openai", endpoint: "https://api.openai.com", backend_type: "generic_open_ai" },
  { id: "azure", label: "Azure OpenAI", name: "azure", endpoint: "https://YOUR-RESOURCE.openai.azure.com", backend_type: "azure_open_ai" },
  { id: "anthropic", label: "Anthropic", name: "anthropic", endpoint: "https://api.anthropic.com", backend_type: "anthropic" },
];
const SHARE_OPTS = [
  { value: "shared", label: "shared" },
  { value: "opportunistic", label: "opportunistic" },
  { value: "private", label: "private" },
];

export default function BackendsPage() {
  const qc = useQueryClient();
  const q = useQuery({
    queryKey: ["client-backends"],
    queryFn: () => api.get<{ backends: (BackendForm & { url?: string; kind?: string })[] }>("/local/api/backends"),
    refetchInterval: 8000,
  });
  const detect = useQuery({
    queryKey: ["managed-detect"],
    queryFn: () => api.get<DetectInfo>("/local/api/managed/detect"),
    staleTime: 60000,
  });
  const [logsFor, setLogsFor] = useState<{ id: string; name: string } | null>(null);
  const procAction = useMutation({
    mutationFn: (p: { id: string; action: "start" | "stop" | "restart" }) =>
      api.post(`/local/api/backends/${p.id}/process/${p.action}`, {}),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["client-backends"] }),
  });
  const [editing, setEditing] = useState<BackendForm | null>(null);
  const [testing, setTesting] = useState<null | { ok?: boolean; error?: string; latency_ms?: number; models?: string[] }>(null);

  // Transient textarea state rides inside the managed object as `_…Text`
  // keys; serializeManaged parses them into canonical shape before save.
  const serializeManaged = (m?: (ManagedForm & { _envText?: string; _argsText?: string; _gpuText?: string }) | null) => {
    if (!m) return null;
    const { _envText, _argsText, _gpuText, ...rest } = m;
    const out: ManagedForm = { ...rest };
    if (_envText !== undefined) {
      const env: Record<string, string> = {};
      for (const line of _envText.split("\n")) {
        const eq = line.indexOf("=");
        if (eq > 0) env[line.slice(0, eq).trim()] = line.slice(eq + 1).trim();
      }
      out.env = env;
    }
    if (_argsText !== undefined) {
      out.extra_args = _argsText.split("\n").map((x) => x.trim()).filter(Boolean);
    }
    if (_gpuText !== undefined) {
      out.gpu_ids = _gpuText.split(",").map((x) => parseInt(x.trim(), 10)).filter((n) => !isNaN(n));
    }
    return out;
  };

  const save = useMutation({
    mutationFn: (b: BackendForm) => {
      const payload = { ...b, managed: serializeManaged(b.managed) };
      return b.id ? api.put(`/local/api/backends/${b.id}`, { backend: payload }) : api.post("/local/api/backends", { backend: payload });
    },
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["client-backends"] });
      setEditing(null);
    },
  });
  const [pendingDel, setPendingDel] = useState<{ id: string; name: string } | null>(null);
  const del = useMutation({
    mutationFn: (id: string) => api.del(`/local/api/backends/${id}`),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["client-backends"] });
      setPendingDel(null);
    },
  });

  // ---- engine wizard (managed vLLM: create + edit share one guided flow) ----
  const [wizardFor, setWizardFor] = useState<null | { mode: "new" } | { mode: "edit"; backend: BackendForm }>(null);
  const [wizardBusy, setWizardBusy] = useState(false);

  const wizardInitial = (b: BackendForm): Partial<WizardResult> => ({
    name: b.name,
    managed: {
      mode: b.managed!.mode,
      autostart: b.managed!.autostart,
      model: b.managed!.model,
      served_model_name: b.managed!.served_model_name ?? "",
      port: b.managed!.port,
      host: b.managed!.host,
      python: b.managed!.python,
      image: b.managed!.image,
      gpu_ids: b.managed!.gpu_ids,
      gpu_memory_utilization: b.managed!.gpu_memory_utilization,
      max_model_len: b.managed!.max_model_len,
      extra_args: b.managed!.extra_args,
      env: b.managed!.env,
      restart_policy: b.managed!.restart_policy,
      hf_cache: b.managed!.hf_cache,
    },
    deployment: b.deployments[0]
      ? {
          name: b.deployments[0].name,
          max_concurrent: b.deployments[0].max_concurrent,
          local_reserve: b.deployments[0].local_reserve,
          tier2_max: b.deployments[0].tier2_max,
          sharing_mode: b.deployments[0].sharing_mode,
        }
      : undefined,
    startNow: false,
  });

  const submitWizard = async (wr: WizardResult) => {
    setWizardBusy(true);
    try {
      const endpoint = `http://${wr.managed.host === "0.0.0.0" ? "127.0.0.1" : wr.managed.host}:${wr.managed.port}`;
      if (wizardFor && wizardFor.mode === "edit") {
        const b = wizardFor.backend;
        const deps = b.deployments.length
          ? [{ ...b.deployments[0], name: wr.deployment.name, max_concurrent: wr.deployment.max_concurrent, local_reserve: wr.deployment.local_reserve, tier2_max: wr.deployment.tier2_max, sharing_mode: wr.deployment.sharing_mode }, ...b.deployments.slice(1)]
          : [{ ...EMPTY_DEP, id: "", name: wr.deployment.name, model_name: "auto" }];
        await api.put(`/local/api/backends/${b.id}`, {
          backend: { ...b, api_key: "", name: wr.name, endpoint, deployments: deps, managed: { ...wr.managed } },
        });
      } else {
        const res = await api.post<{ id?: string }>("/local/api/backends", {
          backend: {
            ...EMPTY_BACKEND,
            id: "",
            name: wr.name,
            backend_type: "vllm",
            endpoint,
            deployments: [{
              ...EMPTY_DEP,
              id: "",
              name: wr.deployment.name || wr.name,
              model_name: "auto",
              max_concurrent: wr.deployment.max_concurrent,
              local_reserve: wr.deployment.local_reserve,
              tier2_max: wr.deployment.tier2_max,
              sharing_mode: wr.deployment.sharing_mode,
            }],
            managed: { ...wr.managed },
          },
        });
        if (wr.startNow && res?.id) {
          // autostart already covers this in most cases — explicit start is
          // still fired so startNow=false+autostart off stays consistent.
          await api.post(`/local/api/backends/${res.id}/process/start`, {}).catch(() => {});
        }
      }
      if (wizardFor && wizardFor.mode === "edit" && wr.startNow) {
        await api.post(`/local/api/backends/${wizardFor.backend.id}/process/start`, {}).catch(() => {});
      }
      qc.invalidateQueries({ queryKey: ["client-backends"] });
      setWizardFor(null);
    } finally {
      setWizardBusy(false);
    }
  };

  const hfProbe = async (model: string) =>
    api.get<{ ok: boolean; error?: string; gated?: boolean; weights_bytes?: number | null; note?: string }>(
      `/local/api/hf-model-info?model=${encodeURIComponent(model)}`,
    );

  // One-click deploy of a detected model: append a deployment with fleet
  // defaults to the backend and save it in place.
  const addModel = useMutation({
    mutationFn: (p: { backend: BackendForm; model: string }) =>
      api.put(`/local/api/backends/${p.backend.id}`, {
        backend: {
          ...p.backend,
          api_key: "",
          deployments: [
            ...p.backend.deployments,
            {
              ...EMPTY_DEP,
              id: "",
              name: p.model === "auto" ? `${p.backend.name}-auto` : p.model,
              model_name: p.model,
            },
          ],
        },
      }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["client-backends"] }),
  });

  const probe = async () => {
    await api.post("/local/api/reprobe");
    qc.invalidateQueries({ queryKey: ["client-backends"] });
  };

  const test = async (b: BackendForm) => {
    setTesting({});
    try {
      const r = await api.post<{ ok?: boolean; error?: string; latency_ms?: number; models?: string[] }>(
        "/local/api/backends/test",
        { endpoint: b.endpoint, api_key: b.api_key, backend_type: b.backend_type, api_version: b.api_version },
      );
      setTesting(r);
    } catch (e: any) {
      setTesting({ ok: false, error: e?.message ?? "request failed" });
    }
  };

  const upd = (b: BackendForm, patch: Partial<BackendForm>) => setEditing({ ...b, ...patch });
  const updCap = (b: BackendForm, i: number, patch: Partial<CapsForm>) => {
    const ds = b.deployments.map((d, j) =>
      j === i ? { ...d, capabilities: { ...(d.capabilities ?? {}), ...patch } } : d,
    );
    upd(b, { deployments: ds });
  };
  const updDep = (b: BackendForm, i: number, patch: Partial<DepForm>) => {
    const ds = b.deployments.map((d, j) => (j === i ? { ...d, ...patch } : d));
    upd(b, { deployments: ds });
  };
  const updManaged = (b: BackendForm, patch: Record<string, unknown>) =>
    upd(b, { managed: { ...(b.managed ?? { ...EMPTY_MANAGED }), ...patch } as ManagedForm });

  const envToText = (env: Record<string, string>) => Object.entries(env).map(([k, v]) => `${k}=${v}`).join("\n");

  const openEdit = (b: BackendForm) => {
    const seeded = { ...b, api_key: "" };
    if (seeded.managed) {
      seeded.managed = {
        ...seeded.managed,
        _envText: envToText(seeded.managed.env ?? {}),
        _argsText: (seeded.managed.extra_args ?? []).join("\n"),
        _gpuText: (seeded.managed.gpu_ids ?? []).join(","),
      } as ManagedForm;
    }
    setEditing(seeded);
  };

  const allBackends = q.data?.backends ?? [];
  const engines = allBackends.filter((b) => b.managed);
  const external = allBackends.filter((b) => !b.managed);

  return (
    <div className="space-y-5">
      <PageHeader
        title="Backends & models"
        desc="Inference backends running on this workstation"
        actions={
          <button className="btn-outline" onClick={probe}>
            <RefreshCw size={15} /> Re-probe
          </button>
        }
      />

      {/* ---------- YOUR ENGINES: LOOM-managed vLLM, the primary surface ---------- */}
      <div className="space-y-3">
        <div className="flex items-center justify-between">
          <div>
            <h2 className="text-sm font-semibold">Your engines</h2>
            <p className="text-xs text-muted">vLLM instances LOOM starts and supervises on this machine</p>
          </div>
          <button className="btn-primary" onClick={() => setWizardFor({ mode: "new" })}>
            <Plus size={15} /> New engine
          </button>
        </div>
        {q.isLoading ? (
          <Spinner />
        ) : engines.length === 0 ? (
          <Card className="border-dashed border-accent/30 py-8 text-center">
            <div className="space-y-3">
              <p className="text-sm text-muted">No engines yet — deploy a model on this machine in three steps.</p>
              <button className="btn-primary mx-auto" onClick={() => setWizardFor({ mode: "new" })}>
                <Plus size={15} /> Deploy your first model
              </button>
            </div>
          </Card>
        ) : (
          <div className="grid grid-cols-1 gap-3 xl:grid-cols-2">
            {engines.map((b) => (
              <EngineCard
                key={b.id}
                e={b as any}
                busy={procAction.isPending}
                onPower={(action) => procAction.mutate({ id: b.id, action })}
                onLogs={() => setLogsFor({ id: b.id, name: b.name })}
                onEdit={() => setWizardFor({ mode: "edit", backend: b })}
                onExpert={() => openEdit(b)}
                onDelete={() => setPendingDel({ id: b.id, name: b.name })}
              />
            ))}
          </div>
        )}
      </div>

      {/* ---------- EXTERNAL BACKENDS: anything already running elsewhere ---------- */}
      <div className="space-y-3">
        <div className="flex items-center justify-between">
          <div>
            <h2 className="text-sm font-semibold text-muted">External backends</h2>
            <p className="text-xs text-muted">ollama, remote providers, or inference you start yourself — LOOM routes but does not supervise</p>
          </div>
          <button className="btn-outline" onClick={() => setEditing({ ...EMPTY_BACKEND, deployments: [{ ...EMPTY_DEP }] })}>
            <Plus size={15} /> Add backend
          </button>
        </div>
      </div>
      {q.isLoading ? (
        <Spinner />
      ) : external.length === 0 && engines.length === 0 ? (
        <Card>
          <Empty msg="No backends configured — deploy an engine above or add an external one." />
        </Card>
      ) : external.length === 0 ? (
        <Card>
          <Empty msg="No external backends." />
        </Card>
      ) : (
        <div className="space-y-4">
          {external.map((b) => (
            <Card key={b.id} className="space-y-3" hover>
              <div className="flex items-center justify-between">
                <div className="flex items-center gap-3">
                  <Badge tone="accent">{b.backend_type}</Badge>
                  {b.remote && <Badge tone="muted">remote</Badge>}
                  {b.managed && <Badge tone="accent">managed</Badge>}
                  <span className="font-mono text-xs text-muted">{b.endpoint}</span>
                  {b.has_api_key && <Badge tone="muted">api key</Badge>}
                  {!b.enabled && <Badge tone="err">disabled</Badge>}
                  {b.managed && b.process && (
                    <>
                      <Badge tone={PHASE_TONE[b.process.phase] ?? "muted"}>
                        {b.process.phase}
                        {b.process.phase === "running" && b.process.started_at_ms ? ` · ${fmtUptime(b.process.started_at_ms)}` : ""}
                      </Badge>
                      {b.process.restart_required && <Badge tone="warn">restart required</Badge>}
                      {b.process.restarts > 0 && <span className="text-[10px] text-muted">↻{b.process.restarts}</span>}
                    </>
                  )}
                </div>
                <div className="flex gap-1">
                  {b.managed && (
                    <>
                      {(!b.process || ["stopped", "crashed", "quarantined"].includes(b.process.phase)) && (
                        <button
                          className="btn-ghost px-2 py-1 text-xs text-ok"
                          title="Start engine"
                          disabled={procAction.isPending}
                          onClick={() => procAction.mutate({ id: b.id, action: "start" })}
                        >
                          <Play size={14} />
                        </button>
                      )}
                      {b.process && ["running", "starting", "backoff"].includes(b.process.phase) && (
                        <button
                          className="btn-ghost px-2 py-1 text-xs text-err"
                          title="Stop engine"
                          disabled={procAction.isPending}
                          onClick={() => procAction.mutate({ id: b.id, action: "stop" })}
                        >
                          <Square size={14} />
                        </button>
                      )}
                      {b.process && ["running", "starting"].includes(b.process.phase) && (
                        <button
                          className="btn-ghost px-2 py-1 text-xs"
                          title="Restart engine"
                          disabled={procAction.isPending}
                          onClick={() => procAction.mutate({ id: b.id, action: "restart" })}
                        >
                          <RotateCcw size={14} />
                        </button>
                      )}
                      <button
                        className="btn-ghost px-2 py-1 text-xs"
                        title="Engine logs"
                        onClick={() => setLogsFor({ id: b.id, name: b.name })}
                      >
                        <ScrollText size={14} />
                      </button>
                    </>
                  )}
                  <button className="btn-ghost px-2 py-1 text-xs" onClick={() => openEdit(b)}>
                    Edit
                  </button>
                  <button
                    className="btn-ghost px-2 py-1 text-xs text-err"
                    onClick={() => setPendingDel({ id: b.id, name: b.name })}
                  >
                    <Trash2 size={14} />
                  </button>
                </div>
              </div>
              <div className="overflow-x-auto"><table className="w-full">
                <thead>
                  <tr>
                    <th className="th">Deployment</th>
                    <th className="th">Model</th>
                    <th className="th">Limits</th>
                    <th className="th">Sharing</th>
                    <th className="th">Enabled</th>
                  </tr>
                </thead>
                <tbody>
                  {b.deployments.map((d) => (
                    <tr key={d.id}>
                      <td className="td">
                        {d.name}
                        {d.capability_overrides && (
                          <span className="ml-1.5 inline-flex gap-1 align-middle">
                            {d.capabilities?.vision && <Badge tone="accent">vision</Badge>}
                            {d.capabilities?.video_input && <Badge tone="accent">video</Badge>}
                            {d.capabilities?.tools && <Badge tone="muted">tools</Badge>}
                            {(d.capabilities?.modalities ?? []).includes("video") && !d.capabilities?.video_input && <Badge tone="muted">video-mod</Badge>}
                          </span>
                        )}
                      </td>
                      <td className="td font-mono text-xs text-muted">
                        {d.model_name === "auto" ? (
                          <>
                            <Badge tone="accent">auto</Badge>{" "}
                            {d.resolved_model ?? "—"}
                          </>
                        ) : (
                          d.model_name
                        )}
                      </td>
                      <td className="td text-xs text-muted">
                        max {d.max_concurrent} · res {d.local_reserve} · t2 {d.tier2_max}
                      </td>
                      <td className="td text-xs text-muted">{d.sharing_mode}</td>
                      <td className="td">{d.enabled ? <Badge tone="ok">on</Badge> : <Badge tone="err">off</Badge>}{d.auto_load && <Badge tone="muted"> · autoload</Badge>}</td>
                    </tr>
                  ))}
                </tbody>
              </table></div>
              {b.process?.last_error && ["crashed", "quarantined", "backoff"].includes(b.process.phase) && (
                <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{b.process.last_error}</div>
              )}
              {(b.detected_models?.length ?? 0) > 0 && (
                <div className="flex flex-wrap items-center gap-2 border-t border-border/40 pt-3">
                  <span className="text-xs text-muted">Detected:</span>
                  {b.detected_models!.map((m) => (
                    <button
                      key={m.model}
                      className="btn-ghost flex items-center gap-1.5 border border-border/60 px-2 py-1 font-mono text-xs"
                      title={m.loaded ? "Loaded — click to add deployment" : "Listed — click to add deployment"}
                      onClick={() => addModel.mutate({ backend: b, model: m.model })}
                    >
                      <span className={m.loaded ? "text-ok" : "text-muted"}>●</span>
                      {m.model}
                      <Plus size={12} />
                    </button>
                  ))}
                  {b.detected_models!.some((m) => m.loaded) &&
                    !b.deployments.some((d) => d.model_name === "auto") && (
                    <button
                      className="btn-ghost flex items-center gap-1 border border-accent/50 px-2 py-1 text-xs text-accent"
                      title="Deployment that always uses the model currently loaded in this backend"
                      onClick={() => addModel.mutate({ backend: b, model: "auto" })}
                    >
                      <Plus size={12} /> auto (current model)
                    </button>
                  )}
                </div>
              )}
            </Card>
          ))}
        </div>
      )}

      {wizardFor && (
        <EngineWizard
          open
          onClose={() => setWizardFor(null)}
          onSubmit={submitWizard}
          busy={wizardBusy}
          initial={wizardFor.mode === "edit" ? wizardInitial(wizardFor.backend) : null}
          detect={detect.data ?? null}
          hfProbe={hfProbe}
        />
      )}

      <Modal open={!!editing} title={editing?.id ? "Edit backend" : "Add backend"} onClose={() => { setEditing(null); setTesting(null); }} wide>
        {editing && (
          <div className="space-y-4">
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <Field label="Name">
                <input className="input" value={editing.name} onChange={(e) => upd(editing, { name: e.target.value })} placeholder="e.g. ollama-main" />
              </Field>
              <Field label="Type">
                <Select value={editing.backend_type} onChange={(v) => upd(editing, { backend_type: v })} options={TYPE_OPTS} />
              </Field>
              <Field label="Preset">
                <Select
                  value=""
                  onChange={(v) => {
                    const p = PRESETS.find(x => x.id === v);
                    if (p?.id) upd(editing, {
                      name: editing.name || p.name!,
                      endpoint: p.endpoint!,
                      backend_type: p.backend_type!,
                      remote: true,
                    });
                  }}
                  options={PRESETS.map(p => ({ value: p.id, label: p.label }))}
                />
              </Field>
            </div>
            {editing.managed ? (
              <div className="rounded-lg bg-panel2 px-3 py-2 text-xs text-muted">
                Endpoint derived from the managed engine: <span className="font-mono text-text">http://{editing.managed.host === "0.0.0.0" ? "127.0.0.1" : editing.managed.host}:{editing.managed.port}</span>
              </div>
            ) : (
              <Field label="Endpoint URL" hint="Base URL, e.g. http://127.0.0.1:11434 or http://gpu-01:8000">
                <input className="input font-mono" value={editing.endpoint} onChange={(e) => upd(editing, { endpoint: e.target.value })} placeholder="http://…" />
              </Field>
            )}
            <div className="flex items-center gap-4">
              <label className="flex cursor-pointer items-center gap-2 text-xs text-text">
                <input
                  type="checkbox"
                  className="accent-accent"
                  checked={!!editing.remote}
                  onChange={(e) => upd(editing, { remote: e.target.checked })}
                />
                remote / hosted provider
                <span className="text-muted">(no local compute — skips auto-load warm-up)</span>
              </label>
              {editing.backend_type === "azure_open_ai" && (
                <Field label="api-version">
                  <input
                    className="input w-36 font-mono"
                    value={editing.api_version ?? "2024-10-21"}
                    onChange={(e) => upd(editing, { api_version: e.target.value })}
                  />
                </Field>
              )}
            </div>
            <div className="flex items-end gap-3">
              <Field label={editing.has_api_key || editing.id ? "API key (blank = keep existing)" : "API key (optional)"}>
                <input
                  className="input font-mono"
                  type="password"
                  value={editing.api_key}
                  onChange={(e) => upd(editing, { api_key: e.target.value })}
                  placeholder={editing.has_api_key ? "••••••••" : "sk-…"}
                  autoComplete="off"
                />
              </Field>
              <button className="btn-outline shrink-0" onClick={() => test(editing)} disabled={!editing.endpoint}>
                <PlugZap size={15} /> Test connection
              </button>
            </div>
            {testing && (
              <div className={`rounded-lg px-3 py-2 text-sm ${testing.ok === undefined ? "bg-panel2 text-muted" : testing.ok ? "bg-ok/10 text-ok" : "bg-err/10 text-err"}`}>
                {testing.ok === undefined
                  ? "Testing…"
                  : testing.ok
                    ? `Connected in ${fmtMs(testing.latency_ms)} — ${testing.models?.length ?? 0} models: ${(testing.models ?? []).slice(0, 6).join(", ")}`
                    : `Failed: ${testing.error ?? `status ${(testing as any).status ?? "?"}`}`}
              </div>
            )}
            {editing.backend_type === "vllm" && !editing.remote && (
              <div className="space-y-3 rounded-lg border border-accent/30 p-3">
                <Toggle
                  checked={!!editing.managed}
                  onChange={(v) => {
                    if (v) {
                      const port = (editing.endpoint.match(/:(\d+)\/?$/)?.[1] ? parseInt(editing.endpoint.match(/:(\d+)\/?$/)![1], 10) : 8000) || 8000;
                      // Wizard convenience: a managed vllm serves exactly one
                      // resident model — seed the "auto" deployment when the
                      // form still holds only blank defaults.
                      const blank = editing.deployments.every((d) => !d.model_name);
                      const deployments = blank
                        ? [{ ...EMPTY_DEP, id: editing.deployments[0]?.id ?? "", name: `${editing.name || "vllm"}-auto`, model_name: "auto" }]
                        : editing.deployments;
                      upd(editing, {
                        deployments,
                        managed: {
                          ...EMPTY_MANAGED,
                          port,
                          image: detect.data?.default_image ?? EMPTY_MANAGED.image,
                          _envText: "",
                          _argsText: "",
                          _gpuText: "",
                        } as ManagedForm,
                      });
                    } else {
                      upd(editing, { managed: null });
                    }
                  }}
                  label="loom manages the engine process on this machine"
                />
                {editing.managed && detect.data && !detect.data.supported && (
                  <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{detect.data.reason || "managed engines unsupported on this machine"}</div>
                )}
                {editing.managed?.mode === "docker" && detect.data?.docker_compose && !detect.data?.docker_accessible && (
                  <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">
                    docker CLI is installed but the daemon socket is not reachable: {detect.data.docker_error}
                  </div>
                )}
                {editing.managed && (
                  <div className="space-y-3">
                    <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                      <Field label="Launch mode">
                        <Select
                          value={editing.managed.mode}
                          onChange={(v) => updManaged(editing, { mode: v })}
                          options={[
                            { value: "binary", label: `binary (venv)${detect.data && !detect.data.vllm_binary && !detect.data.python3 ? " — no python found" : ""}` },
                            { value: "docker", label: `docker compose${detect.data && !detect.data.docker_compose ? " — not available" : ""}` },
                          ]}
                        />
                      </Field>
                      <Field label="Port">
                        <input className="input" type="number" min={1} max={65535} value={editing.managed.port}
                          onChange={(e) => updManaged(editing, { port: +e.target.value })} />
                      </Field>
                      <Field label="Restart policy">
                        <Select
                          value={editing.managed.restart_policy}
                          onChange={(v) => updManaged(editing, { restart_policy: v })}
                          options={[
                            { value: "on-crash", label: "on-crash" },
                            { value: "always", label: "always" },
                            { value: "never", label: "never" },
                          ]}
                        />
                      </Field>
                    </div>
                    <Field label="Model" hint="HuggingFace id or local path — e.g. Qwen/Qwen3-32B">
                      <input className="input font-mono" value={editing.managed.model}
                        onChange={(e) => updManaged(editing, { model: e.target.value })} placeholder="Qwen/Qwen3-32B" />
                    </Field>
                    {editing.managed.mode === "binary" ? (
                      <Field label="Python interpreter" hint="absolute path inside a venv with vllm — empty = vllm/python3 from PATH">
                        <input className="input font-mono" value={editing.managed.python}
                          onChange={(e) => updManaged(editing, { python: e.target.value })} placeholder="/opt/vllm-venv/bin/python" />
                      </Field>
                    ) : (
                      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                        <Field label="Image" hint="pinned tag — never latest">
                          <input className="input font-mono" value={editing.managed.image}
                            onChange={(e) => updManaged(editing, { image: e.target.value })} />
                        </Field>
                        <Field label="HF cache dir" hint="empty = host ~/.cache/huggingface">
                          <input className="input font-mono" value={editing.managed.hf_cache}
                            onChange={(e) => updManaged(editing, { hf_cache: e.target.value })} placeholder="~/.cache/huggingface" />
                        </Field>
                      </div>
                    )}
                    <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                      <Field label="GPU ids" hint="comma-separated, empty = all">
                        <input className="input font-mono"
                          value={(editing.managed as any)._gpuText ?? editing.managed.gpu_ids.join(",")}
                          onChange={(e) => updManaged(editing, { _gpuText: e.target.value, gpu_ids: e.target.value.split(",").map((x) => parseInt(x.trim(), 10)).filter((n) => !isNaN(n)) })}
                          placeholder="0,1" />
                      </Field>
                      <Field label="GPU mem utilization" hint="0 = engine default">
                        <input className="input" type="number" min={0} max={1} step={0.05} value={editing.managed.gpu_memory_utilization}
                          onChange={(e) => updManaged(editing, { gpu_memory_utilization: +e.target.value })} />
                      </Field>
                      <Field label="Max model len" hint="0 = engine default">
                        <input className="input" type="number" min={0} value={editing.managed.max_model_len}
                          onChange={(e) => updManaged(editing, { max_model_len: +e.target.value })} />
                      </Field>
                    </div>
                    <Field label="Extra engine args" hint="one per line, shell-style quoting — e.g. --max-model-len 32768">
                      <textarea className="input font-mono text-xs" rows={3}
                        value={(editing.managed as any)._argsText ?? editing.managed.extra_args.join("\n")}
                        onChange={(e) => updManaged(editing, { _argsText: e.target.value, extra_args: e.target.value.split("\n").map((x) => x.trim()).filter(Boolean) })} />
                    </Field>
                    <Field label="Environment" hint="KEY=VALUE per line — e.g. HF_TOKEN=hf_…">
                      <textarea className="input font-mono text-xs" rows={2}
                        value={(editing.managed as any)._envText ?? envToText(editing.managed.env)}
                        onChange={(e) => updManaged(editing, { _envText: e.target.value })} />
                    </Field>
                    <Toggle checked={editing.managed.autostart} onChange={(v) => updManaged(editing, { autostart: v })} label="start with the client (autostart)" />
                  </div>
                )}
              </div>
            )}
            <div className="space-y-3">
              <div className="flex items-center justify-between">
                <div className="label mb-0">Deployments</div>
                <button
                  className="btn-ghost px-2 py-1 text-xs"
                  onClick={() => upd(editing, { deployments: [...editing.deployments, { ...EMPTY_DEP }] })}
                >
                  <Plus size={13} /> add
                </button>
              </div>
              {editing.deployments.map((d, i) => (
                <div key={i} className="card space-y-2 border-border/70 p-3">
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                    <Field label="Deployment name">
                      <input className="input" value={d.name} onChange={(e) => updDep(editing, i, { name: e.target.value })} placeholder="llama-8b" />
                    </Field>
                    <Field label="Physical model" hint='Use "auto" to always use the model currently loaded in this backend'>
                      <input className="input font-mono" value={d.model_name} onChange={(e) => updDep(editing, i, { model_name: e.target.value })} placeholder='llama3.1:8b or "auto"' />
                    </Field>
                  </div>
                  <div className="grid grid-cols-1 sm:grid-cols-4 gap-2">
                    <Field label="Max">
                      <input className="input" type="number" min={1} value={d.max_concurrent} onChange={(e) => updDep(editing, i, { max_concurrent: +e.target.value })} />
                    </Field>
                    <Field label="Reserve">
                      <input className="input" type="number" min={0} value={d.local_reserve} onChange={(e) => updDep(editing, i, { local_reserve: +e.target.value })} />
                    </Field>
                    <Field label="Tier-2">
                      <input className="input" type="number" min={0} value={d.tier2_max} onChange={(e) => updDep(editing, i, { tier2_max: +e.target.value })} />
                    </Field>
                    <Field label="Sharing">
                      <Select value={d.sharing_mode} onChange={(v) => updDep(editing, i, { sharing_mode: v })} options={SHARE_OPTS} />
                    </Field>
                  </div>
                  <div className="flex items-center justify-between">
                    <div className="flex items-center gap-4">
                      <Toggle checked={d.enabled} onChange={(v) => updDep(editing, i, { enabled: v })} label="enabled" />
                      <Toggle checked={!!d.auto_load} onChange={(v) => updDep(editing, i, { auto_load: v })} label="auto-load" />
                      <Toggle
                        checked={!!d.capability_overrides}
                        onChange={(v) => updDep(editing, i, { capability_overrides: v })}
                        label="capability overrides"
                      />
                    </div>
                    {editing.deployments.length > 1 && (
                      <button
                        className="btn-ghost px-2 py-1 text-xs text-err"
                        onClick={() => upd(editing, { deployments: editing.deployments.filter((_, j) => j !== i) })}
                      >
                        <Trash2 size={13} />
                      </button>
                    )}
                  </div>
                  {d.capability_overrides && (
                    <div className="space-y-2 border-t border-border/50 pt-2">
                      <div className="flex flex-wrap items-center gap-4">
                        <Toggle checked={!!d.capabilities?.vision} onChange={(v) => updCap(editing, i, { vision: v })} label="vision" />
                        <Toggle checked={!!d.capabilities?.video_input} onChange={(v) => updCap(editing, i, { video_input: v })} label="video input" />
                        <Toggle checked={!!d.capabilities?.tools} onChange={(v) => updCap(editing, i, { tools: v })} label="tools" />
                        <Toggle checked={!!d.capabilities?.json_mode} onChange={(v) => updCap(editing, i, { json_mode: v })} label="json mode" />
                      </div>
                      <Field label="Modalities" hint="comma-separated, unioned with probed values — e.g. text,image,video">
                        <input
                          className="input font-mono text-xs"
                          value={(d.capabilities?.modalities ?? []).join(",")}
                          placeholder="text,image,video"
                          onChange={(e) =>
                            updCap(editing, i, {
                              modalities: e.target.value.split(",").map((s) => s.trim()).filter(Boolean),
                            })
                          }
                        />
                      </Field>
                    </div>
                  )}
                </div>
              ))}
            </div>
            <div className="flex items-center justify-between border-t border-border pt-3">
              <Toggle checked={editing.enabled} onChange={(v) => upd(editing, { enabled: v })} label="backend enabled" />
              <div className="flex gap-2">
                <button className="btn-ghost" onClick={() => setEditing(null)}>Cancel</button>
                <button
                  className="btn-primary"
                  disabled={!editing.name || (!editing.managed && !editing.endpoint) || editing.deployments.some((d) => !d.name || !d.model_name) || (!!editing.managed && (!editing.managed.model || !editing.managed.port))}
                  onClick={() => save.mutate(editing)}
                >
                  {editing.id ? "Save" : "Add backend"}
                </button>
              </div>
            </div>
          </div>
        )}
      </Modal>
      <ConfirmModal
        open={pendingDel !== null}
        title="Delete backend"
        danger
        confirmLabel="Delete"
        body={pendingDel ? `Delete backend "${pendingDel.name}" and all its deployments?${(q.data?.backends ?? []).find((x) => x.id === pendingDel.id)?.managed ? " Its managed engine process will be stopped." : ""}` : ""}
        onConfirm={() => pendingDel && del.mutate(pendingDel.id)}
        onClose={() => setPendingDel(null)}
      />
      <LogsModal target={logsFor} onClose={() => setLogsFor(null)} />
    </div>
  );
}

function LogsModal({ target, onClose }: { target: { id: string; name: string } | null; onClose: () => void }) {
  const q = useQuery({
    queryKey: ["proc-logs", target?.id],
    queryFn: () => api.get<{ lines: string[] }>(`/local/api/backends/${target!.id}/process/logs?tail=300`),
    enabled: !!target,
    refetchInterval: 4000,
  });
  return (
    <Modal open={!!target} title={`Engine logs — ${target?.name ?? ""}`} onClose={onClose} wide>
      {q.isLoading ? (
        <Spinner />
      ) : q.isError ? (
        <div className="rounded-lg bg-err/10 px-3 py-2 text-sm text-err">{(q.error as any)?.message ?? "failed to load logs"}</div>
      ) : (q.data?.lines ?? []).length === 0 ? (
        <Empty msg="No log output yet." />
      ) : (
        <pre className="max-h-[60vh] overflow-auto whitespace-pre-wrap break-all rounded-lg bg-panel2 p-3 font-mono text-[11px] leading-relaxed text-text">
          {(q.data?.lines ?? []).join("\n")}
        </pre>
      )}
      <p className="mt-2 text-[11px] text-muted">last 300 lines · refreshes every 4s</p>
    </Modal>
  );
}
