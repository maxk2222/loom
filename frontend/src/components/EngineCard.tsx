import { Pause, Play, RotateCcw, ScrollText, Trash2 } from "lucide-react";
import { Badge, Card } from "./ui";
import { fmtUptime } from "../lib/format";

// Card for a LOOM-managed engine in the client UI — power controls are the
// primary action, everything else secondary. Deliberately large targets:
// this is the "quickly free the GPU / get it back" surface.

export interface EngineCardData {
  id: string;
  name: string;
  managed: {
    mode: string;
    model: string;
    port: number;
    gpu_ids: number[];
    restart_policy: string;
    autostart: boolean;
  };
  process?: {
    phase: string;
    pid?: number | null;
    restarts: number;
    last_error: string;
    started_at_ms?: number | null;
    restart_required: boolean;
  };
  deployments: {
    id: string;
    name: string;
    model_name: string;
    enabled: boolean;
    sharing_mode: string;
    max_concurrent: number;
  }[];
  enabled: boolean;
}

export const PHASE_TONE: Record<string, "ok" | "warn" | "err" | "muted"> = {
  running: "ok",
  starting: "warn",
  backoff: "warn",
  stopped: "muted",
  crashed: "err",
  quarantined: "err",
};

export function EngineCard({
  e,
  busy,
  onPower,
  onLogs,
  onEdit,
  onDelete,
  onExpert,
}: {
  e: EngineCardData;
  busy?: boolean;
  onPower: (action: "start" | "stop" | "restart") => void;
  onLogs: () => void;
  onEdit: () => void;
  onDelete: () => void;
  onExpert?: () => void;
}) {
  const phase = e.process?.phase ?? "stopped";
  const up = ["running", "starting", "backoff"].includes(phase);
  const down = ["stopped", "crashed", "quarantined"].includes(phase);
  return (
    <Card className="space-y-3 border-accent/25">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-sm font-semibold">{e.name}</span>
            <Badge tone={PHASE_TONE[phase] ?? "muted"}>
              {phase}
              {phase === "running" && e.process?.started_at_ms ? ` · ${fmtUptime(e.process.started_at_ms)}` : ""}
            </Badge>
            {e.process?.restart_required && <Badge tone="warn">restart required</Badge>}
            {!e.enabled && <Badge tone="err">disabled</Badge>}
            {(e.process?.restarts ?? 0) > 0 && <span className="text-[10px] text-muted">↻{e.process!.restarts}</span>}
          </div>
          <div className="mt-0.5 truncate font-mono text-xs text-muted">{e.managed.model}</div>
          <div className="mt-1 flex flex-wrap gap-x-3 gap-y-0.5 text-[10px] text-muted">
            <span>{e.managed.mode}</span>
            <span>port {e.managed.port}</span>
            <span>{e.managed.gpu_ids.length ? `gpu ${e.managed.gpu_ids.join(",")}` : "all gpus"}</span>
            {e.managed.autostart && <span>autostart</span>}
            {e.process?.pid ? <span>pid {e.process.pid}</span> : null}
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {down && (
            <button
              className="flex items-center gap-1.5 rounded-md bg-ok/15 px-3 py-1.5 text-xs font-medium text-ok transition-colors hover:bg-ok/25 disabled:opacity-40"
              disabled={busy}
              onClick={() => onPower("start")}
            >
              <Play size={13} /> Start
            </button>
          )}
          {up && (
            <button
              className="flex items-center gap-1.5 rounded-md bg-err/15 px-3 py-1.5 text-xs font-medium text-err transition-colors hover:bg-err/25 disabled:opacity-40"
              disabled={busy}
              onClick={() => onPower("stop")}
            >
              <Pause size={13} /> Stop
            </button>
          )}
          {["running", "starting"].includes(phase) && (
            <button
              className="btn-ghost px-2 py-1.5 text-xs"
              title="Restart engine"
              disabled={busy}
              onClick={() => onPower("restart")}
            >
              <RotateCcw size={14} />
            </button>
          )}
          <button className="btn-ghost px-2 py-1.5 text-xs" title="Engine logs" onClick={onLogs}>
            <ScrollText size={14} />
          </button>
        </div>
      </div>

      {e.process?.last_error && ["crashed", "quarantined", "backoff"].includes(phase) && (
        <div className="rounded-lg bg-err/10 px-3 py-2 text-xs text-err">{e.process.last_error}</div>
      )}

      <div className="flex items-center justify-between border-t border-border/40 pt-2.5">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-muted">
          {e.deployments.map((d) => (
            <span key={d.id} className="flex items-center gap-1.5">
              <span className={`h-1.5 w-1.5 rounded-full ${d.enabled ? "bg-ok" : "bg-err"}`} />
              <span className="font-mono">{d.name}</span>
              <span>· {d.sharing_mode} · max {d.max_concurrent}</span>
            </span>
          ))}
          {e.deployments.length === 0 && <span className="text-warn">no deployment — the engine serves nothing</span>}
        </div>
        <div className="flex items-center gap-1">
          <button className="btn-ghost px-2 py-1 text-xs" onClick={onEdit}>Edit</button>
          {onExpert && (
            <button className="btn-ghost px-1.5 py-1 text-[10px] text-muted" title="expert editing — full backend + deployment settings" onClick={onExpert}>expert</button>
          )}
          <button className="btn-ghost px-2 py-1 text-xs text-err" onClick={onDelete}>
            <Trash2 size={13} />
          </button>
        </div>
      </div>
    </Card>
  );
}
