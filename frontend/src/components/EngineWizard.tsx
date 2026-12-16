import { useEffect, useMemo, useRef, useState } from "react";
import { ChevronDown, ChevronRight, Loader2 } from "lucide-react";
import { Field, Modal, Select, Toggle } from "./ui";

// Shared managed-engine wizard — used by the client UI (local API, live
// detect + HF probe) and the server admin UI (remote desired-state write).
// The submit adapter differs per context; the guided flow is identical.

export interface WizardManaged {
  mode: string;
  autostart: boolean;
  model: string;
  served_model_name: string;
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

export interface WizardResult {
  name: string;
  managed: WizardManaged;
  deployment: {
    name: string;
    max_concurrent: number;
    local_reserve: number;
    tier2_max: number;
    sharing_mode: string;
  };
  startNow: boolean;
}

export interface WizardDetect {
  supported: boolean;
  reason: string;
  docker_compose: boolean;
  docker_accessible: boolean;
  docker_error: string;
  vllm_binary: boolean;
  python3: boolean;
  default_image: string;
  free_port?: number;
  gpu?: { name: string; mem_total_bytes?: number | null } | null;
}

export interface HfInfo {
  ok: boolean;
  error?: string;
  gated?: boolean;
  weights_bytes?: number | null;
  note?: string;
}

const DEFAULTS: WizardResult = {
  name: "",
  managed: {
    mode: "docker",
    autostart: true,
    model: "",
    served_model_name: "",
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
  },
  deployment: { name: "", max_concurrent: 4, local_reserve: 1, tier2_max: 2, sharing_mode: "shared" },
  startNow: true,
};

const inp = "input font-mono";

// ---- pure serialization helpers (unit-tested — payload correctness is the
// failure-prone part; rendering is typechecked) ----
export function parseEnvText(envText: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const line of envText.split("\n")) {
    const t = line.trim();
    if (!t) continue;
    const eq = t.indexOf("=");
    if (eq < 1) continue;
    env[t.slice(0, eq).trim()] = t.slice(eq + 1).trim();
  }
  return env;
}

export function parseGpuIds(gpuText: string): number[] {
  return gpuText.split(",").map((x) => parseInt(x.trim(), 10)).filter((n) => !isNaN(n) && n >= 0);
}

export function parseExtraArgs(argsText: string): string[] {
  return argsText.split("\n").map((x) => x.trim()).filter(Boolean);
}

export function validateWizardModel(r: WizardResult): string {
  if (!r.name.trim()) return "engine name required";
  if (!r.managed.model.trim()) return "model id required (e.g. Qwen/Qwen3-32B)";
  if (r.managed.mode === "docker") {
    if (!r.managed.image.trim()) return "docker image required";
    const ref = r.managed.image.trim().split("/").pop() ?? "";
    const tagged = ref.includes(":") || ref.includes("@");
    const isLatest = ref.endsWith(":latest");
    if (!tagged || isLatest) return "image must be pinned by tag or digest — never latest/untagged";
  }
  if (r.managed.mode === "binary" && r.managed.python.trim() && !r.managed.python.trim().startsWith("/"))
    return "python path must be absolute";
  return "";
}

function deriveName(model: string): string {
  const tail = model.split("/").pop() ?? "";
  return tail.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40);
}

function deriveServed(model: string): string {
  return deriveName(model);
}

export function EngineWizard({
  open,
  onClose,
  onSubmit,
  busy,
  initial,
  detect,
  hfProbe,
  title,
}: {
  open: boolean;
  onClose: () => void;
  onSubmit: (r: WizardResult) => void;
  busy?: boolean;
  initial?: (Partial<Omit<WizardResult, "managed" | "deployment">> & {
    managed?: Partial<WizardManaged>;
    deployment?: Partial<WizardResult["deployment"]>;
  }) | null;
  detect?: WizardDetect | null;
  hfProbe?: (model: string) => Promise<HfInfo>;
  title?: string;
}) {
  const [step, setStep] = useState(1);
  const [r, setR] = useState<WizardResult>(DEFAULTS);
  const [argsText, setArgsText] = useState("");
  const [envText, setEnvText] = useState("");
  const [gpuText, setGpuText] = useState("");
  const [advOpen, setAdvOpen] = useState(false);
  const [err, setErr] = useState("");
  const [hf, setHf] = useState<HfInfo | null>(null);
  const [hfBusy, setHfBusy] = useState(false);
  // tracks the model id the auto-derived names were generated from — names
  // the user typed manually are never overwritten
  const lastAutoModel = useRef("");

  // (re)seed when opened
  useEffect(() => {
    if (!open) return;
    const merged: WizardResult = {
      ...DEFAULTS,
      ...initial,
      managed: { ...DEFAULTS.managed, ...(initial?.managed ?? {}) },
      deployment: { ...DEFAULTS.deployment, ...(initial?.deployment ?? {}) },
    } as WizardResult;
    if (!initial) {
      if (detect?.free_port) merged.managed.port = detect.free_port;
      if (detect?.default_image) merged.managed.image = detect.default_image;
    }
    setR(merged);
    setArgsText((merged.managed.extra_args ?? []).join("\n"));
    setEnvText(Object.entries(merged.managed.env ?? {}).map(([k, v]) => `${k}=${v}`).join("\n"));
    setGpuText((merged.managed.gpu_ids ?? []).join(","));
    setStep(1);
    setErr("");
    setHf(null);
    setAdvOpen(false);
  }, [open]);

  // debounced HF probe of the model id (client context only)
  const modelId = r.managed.model.trim();
  useEffect(() => {
    if (!hfProbe || !modelId.includes("/")) { setHf(null); return; }
    let dead = false;
    setHfBusy(true);
    const t = setTimeout(async () => {
      try {
        const info = await hfProbe(modelId);
        if (!dead) setHf(info);
      } catch { if (!dead) setHf({ ok: false, error: "probe failed" }); }
      finally { if (!dead) setHfBusy(false); }
    }, 500);
    return () => { dead = true; clearTimeout(t); };
  }, [modelId, hfProbe]);

  // auto-derive names while the user has not overridden them
  const autoName = useMemo(() => deriveName(modelId), [modelId]);
  useEffect(() => {
    if (!autoName) return;
    const prevAuto = deriveName(lastAutoModel.current);
    lastAutoModel.current = modelId;
    setR((p) => ({
      ...p,
      name: p.name === "" || p.name === prevAuto ? autoName : p.name,
      managed: {
        ...p.managed,
        served_model_name:
          p.managed.served_model_name === "" || p.managed.served_model_name === prevAuto
            ? deriveServed(modelId)
            : p.managed.served_model_name,
      },
      deployment: {
        ...p.deployment,
        name: p.deployment.name === "" || p.deployment.name === prevAuto ? autoName : p.deployment.name,
      },
    }));
  }, [autoName]);

  const gpuBytes = detect?.gpu?.mem_total_bytes ?? null;
  const weightsGb = hf?.weights_bytes ? hf.weights_bytes / 1e9 : null;
  const vramTone = (() => {
    if (!weightsGb || !gpuBytes) return null;
    const gpuGb = gpuBytes / 1e9;
    const budget = gpuGb * (r.managed.gpu_memory_utilization || 0.9);
    const ratio = weightsGb / budget;
    if (ratio < 0.55) return { tone: "text-ok", label: `fits comfortably — ${weightsGb.toFixed(0)} GB weights of ~${budget.toFixed(0)} GB budget on ${detect?.gpu?.name ?? "the GPU"}` };
    if (ratio < 0.85) return { tone: "text-warn", label: `tight — ${weightsGb.toFixed(0)} GB weights of ~${budget.toFixed(0)} GB budget; KV cache and activations come on top` };
    return { tone: "text-err", label: `likely too large — ${weightsGb.toFixed(0)} GB weights exceed the ~${budget.toFixed(0)} GB working budget` };
  })();

  const validateStep = (): string => {
    if (step === 1) {
      return validateWizardModel({ ...r, managed: { ...r.managed, model: modelId } });
    }
    if (step === 2) {
      if (!(r.managed.port >= 1 && r.managed.port <= 65535)) return "port must be 1-65535";
      if (r.managed.gpu_memory_utilization < 0 || r.managed.gpu_memory_utilization > 1) return "gpu memory utilization must be 0..1";
      for (const line of envText.split("\n")) {
        const t = line.trim();
        if (t && t.indexOf("=") < 1) return `env line without KEY= : "${t}"`;
      }
    }
    return "";
  };

  const next = () => {
    const e = validateStep();
    if (e) return setErr(e);
    setErr("");
    setStep(step + 1);
  };

  const submit = () => {
    const e = validateStep();
    if (e) return setErr(e);
    const out: WizardResult = {
      ...r,
      name: r.name.trim(),
      managed: {
        ...r.managed,
        model: modelId,
        port: Math.trunc(r.managed.port),
        gpu_ids: parseGpuIds(gpuText),
        extra_args: parseExtraArgs(argsText),
        env: parseEnvText(envText),
      },
    };
    onSubmit(out);
  };

  const stepDot = (n: number, label: string) => (
    <div className="flex items-center gap-1.5">
      <span className={`flex h-5 w-5 items-center justify-center rounded-full text-[10px] font-semibold ${
        step === n ? "bg-accent text-white" : step > n ? "bg-ok/20 text-ok" : "bg-panel2 text-muted"
      }`}>{n}</span>
      <span className={step === n ? "text-text" : "text-muted"}>{label}</span>
    </div>
  );

  return (
    <Modal open={open} title={title ?? (initial ? "Edit engine" : "New engine")} onClose={onClose} wide>
      <div className="space-y-4">
        <div className="flex items-center gap-4 text-xs">
          {stepDot(1, "Model")}
          <span className="h-px w-4 bg-border" />
          {stepDot(2, "Resources")}
          <span className="h-px w-4 bg-border" />
          {stepDot(3, "Review")}
        </div>

        {detect && !detect.supported && (
          <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{detect.reason || "managed engines unsupported on this machine"}</div>
        )}
        {detect?.docker_compose && !detect.docker_accessible && r.managed.mode === "docker" && (
          <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">
            docker CLI present but daemon unreachable: {detect.docker_error}
          </div>
        )}

        {step === 1 && (
          <div className="space-y-3">
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <Field label="Engine name">
                <input className="input" value={r.name} onChange={(e) => setR({ ...r, name: e.target.value })} placeholder="qwen4-35b" />
              </Field>
              <Field label="Launch mode">
                <Select
                  value={r.managed.mode}
                  onChange={(v) => setR({ ...r, managed: { ...r.managed, mode: v } })}
                  options={[
                    { value: "docker", label: `docker compose${detect && !detect.docker_compose ? " — not available" : ""}` },
                    { value: "binary", label: `binary (venv)${detect && !detect.vllm_binary && !detect.python3 ? " — no python found" : ""}` },
                  ]}
                />
              </Field>
            </div>
            <Field label="Model" hint="HuggingFace repo id or local path">
              <div className="relative">
                <input className={inp + " w-full"} value={r.managed.model}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, model: e.target.value } })}
                  placeholder="Qwen/Qwen3-32B" />
                {hfBusy && <Loader2 className="absolute right-2.5 top-2.5 h-4 w-4 animate-spin text-muted" />}
              </div>
            </Field>
            {hf && hfProbe && (
              <div className={`rounded-lg px-3 py-2 text-xs ${hf.ok ? "bg-panel2" : "bg-warn/10 text-warn"}`}>
                {hf.ok ? (
                  <div className="space-y-1">
                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                      <span className="text-ok">repo found</span>
                      {weightsGb && <span className="text-muted">weights ≈ {weightsGb.toFixed(1)} GB</span>}
                      {hf.gated && <span className="text-warn">gated — HF_TOKEN required (add in Resources → advanced)</span>}
                    </div>
                    {vramTone && <div className={vramTone.tone}>{vramTone.label}</div>}
                    {weightsGb && !gpuBytes && <div className="text-muted">weights ≈ {weightsGb.toFixed(1)} GB — plus KV cache and activations at runtime</div>}
                  </div>
                ) : (
                  <span>{hf.error ?? "not found on huggingface.co"} — check the id, or ignore for local paths</span>
                )}
              </div>
            )}
            {r.managed.mode === "docker" ? (
              <Field label="Image" hint="pinned tag or digest — never latest">
                <input className={inp} value={r.managed.image}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, image: e.target.value } })} />
              </Field>
            ) : (
              <Field label="Python interpreter" hint="absolute path inside a venv with vllm — empty = PATH">
                <input className={inp} value={r.managed.python}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, python: e.target.value } })} placeholder="/opt/vllm-venv/bin/python" />
              </Field>
            )}
            <Field label="Served model name" hint="the name API consumers use — empty = model id">
              <input className={inp} value={r.managed.served_model_name}
                onChange={(e) => setR({ ...r, managed: { ...r.managed, served_model_name: e.target.value } })} />
            </Field>
          </div>
        )}

        {step === 2 && (
          <div className="space-y-3">
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <Field label="Port" hint={detect?.free_port ? `suggested free port prefilled` : "host port for the engine"}>
                <input className="input" type="number" min={1} max={65535} value={r.managed.port}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, port: +e.target.value } })} />
              </Field>
              <Field label="GPU ids" hint="comma-separated, empty = all">
                <input className={inp} value={gpuText} onChange={(e) => setGpuText(e.target.value)} placeholder="0,1" />
              </Field>
              <Field label="GPU memory utilization" hint="fraction of VRAM the engine may claim">
                <input className="input" type="number" min={0} max={1} step={0.05} value={r.managed.gpu_memory_utilization}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, gpu_memory_utilization: +e.target.value } })} />
              </Field>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <Field label="Max model len" hint="0 = engine default">
                <input className="input" type="number" min={0} value={r.managed.max_model_len}
                  onChange={(e) => setR({ ...r, managed: { ...r.managed, max_model_len: +e.target.value } })} />
              </Field>
              <Field label="Max concurrent">
                <input className="input" type="number" min={1} value={r.deployment.max_concurrent}
                  onChange={(e) => setR({ ...r, deployment: { ...r.deployment, max_concurrent: +e.target.value } })} />
              </Field>
              <Field label="Tier-2 slots">
                <input className="input" type="number" min={0} value={r.deployment.tier2_max}
                  onChange={(e) => setR({ ...r, deployment: { ...r.deployment, tier2_max: +e.target.value } })} />
              </Field>
            </div>
            <button className="flex items-center gap-1 text-xs text-muted hover:text-text" onClick={() => setAdvOpen(!advOpen)}>
              {advOpen ? <ChevronDown size={13} /> : <ChevronRight size={13} />} advanced
            </button>
            {advOpen && (
              <div className="space-y-3 rounded-lg border border-border/60 p-3">
                <Field label="Extra engine args" hint="one per line, shell-style quoting">
                  <textarea className={inp + " text-xs"} rows={3} value={argsText} onChange={(e) => setArgsText(e.target.value)}
                    placeholder={"--kv-cache-dtype nvfp4\n--enable-prefix-caching"} />
                </Field>
                <Field label="Environment" hint="KEY=VALUE per line — HF_TOKEN=hf_… for gated models">
                  <textarea className={inp + " text-xs"} rows={2} value={envText} onChange={(e) => setEnvText(e.target.value)} />
                </Field>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                  <Field label="HF cache dir" hint="empty = host default">
                    <input className={inp} value={r.managed.hf_cache}
                      onChange={(e) => setR({ ...r, managed: { ...r.managed, hf_cache: e.target.value } })} placeholder="~/.cache/huggingface" />
                  </Field>
                  <Field label="Restart policy">
                    <Select value={r.managed.restart_policy}
                      onChange={(v) => setR({ ...r, managed: { ...r.managed, restart_policy: v } })}
                      options={[
                        { value: "on-crash", label: "on-crash" },
                        { value: "always", label: "always" },
                        { value: "never", label: "never" },
                      ]} />
                  </Field>
                </div>
                <Toggle checked={r.managed.autostart} onChange={(v) => setR({ ...r, managed: { ...r.managed, autostart: v } })}
                  label="start with the client (autostart)" />
              </div>
            )}
          </div>
        )}

        {step === 3 && (
          <div className="space-y-3">
            <div className="rounded-lg border border-border/60 p-3 text-xs">
              <div className="grid grid-cols-2 gap-x-4 gap-y-1.5">
                <span className="text-muted">engine</span><span className="font-medium">{r.name}</span>
                <span className="text-muted">model</span><span className="font-mono">{modelId}</span>
                <span className="text-muted">served as</span><span className="font-mono">{r.managed.served_model_name || modelId}</span>
                <span className="text-muted">mode</span><span>{r.managed.mode}{r.managed.mode === "docker" ? ` — ${r.managed.image}` : ""}</span>
                <span className="text-muted">port</span><span className="font-mono">{r.managed.port}</span>
                <span className="text-muted">gpus</span><span>{gpuText.trim() || "all"} · util {r.managed.gpu_memory_utilization}</span>
                {r.managed.max_model_len > 0 && (<><span className="text-muted">max len</span><span>{r.managed.max_model_len}</span></>)}
                <span className="text-muted">capacity</span><span>max {r.deployment.max_concurrent} concurrent · {r.deployment.tier2_max} tier-2 slots</span>
              </div>
            </div>
            {weightsGb && (
              <div className="rounded-lg bg-warn/10 px-3 py-2 text-xs text-warn">
                first start downloads ≈{weightsGb.toFixed(0)} GB of weights — the engine stays in "starting" until
                the download and kernel compilation finish. Watch progress via the Logs button.
              </div>
            )}
            <Toggle checked={r.startNow} onChange={(v) => setR({ ...r, startNow: v })} label="start the engine right away" />
          </div>
        )}

        {err && <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{err}</div>}

        <div className="flex justify-between pt-1">
          <button className="btn-ghost text-xs" onClick={() => (step === 1 ? onClose() : (setErr(""), setStep(step - 1)))}>
            {step === 1 ? "Cancel" : "Back"}
          </button>
          {step < 3 ? (
            <button className="btn-primary" onClick={next}>Continue</button>
          ) : (
            <button className="btn-primary" disabled={busy} onClick={submit}>
              {busy ? "Saving…" : initial ? "Save engine" : r.startNow ? "Create & start" : "Create engine"}
            </button>
          )}
        </div>
      </div>
    </Modal>
  );
}
