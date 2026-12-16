import { describe, expect, it } from "vitest";
import { parseEnvText, parseGpuIds, parseExtraArgs, validateWizardModel } from "./EngineWizard";
import type { WizardResult } from "./EngineWizard";

function wizModel(managed: Partial<WizardResult["managed"]>): WizardResult {
  return {
    name: "x",
    managed: {
      mode: "docker",
      autostart: true,
      model: "Qwen/Qwen3-32B",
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
      ...managed,
    },
    deployment: { name: "x", max_concurrent: 4, local_reserve: 1, tier2_max: 2, sharing_mode: "shared" },
    startNow: true,
  };
}

describe("parseEnvText", () => {
  it("parses KEY=VALUE lines", () => {
    expect(parseEnvText("HF_TOKEN=hf_abc\nVLLM_X=1")).toEqual({ HF_TOKEN: "hf_abc", VLLM_X: "1" });
  });
  it("keeps values containing = signs intact", () => {
    expect(parseEnvText("OPTS=a=b=c")).toEqual({ OPTS: "a=b=c" });
  });
  it("skips blanks and malformed lines", () => {
    expect(parseEnvText("A=1\n\n  \nNOEQ\nB=2")).toEqual({ A: "1", B: "2" });
  });
  it("does not trim inside values beyond edges", () => {
    expect(parseEnvText("A= x y ")).toEqual({ A: "x y" });
  });
});

describe("parseGpuIds", () => {
  it("parses comma separated ids", () => {
    expect(parseGpuIds("0,1, 3")).toEqual([0, 1, 3]);
  });
  it("empty means all gpus", () => {
    expect(parseGpuIds("")).toEqual([]);
    expect(parseGpuIds("  ")).toEqual([]);
  });
  it("drops garbage and negatives", () => {
    expect(parseGpuIds("0,x,-1,2")).toEqual([0, 2]);
  });
});

describe("parseExtraArgs", () => {
  it("one per line, blanks dropped", () => {
    expect(parseExtraArgs("--kv-cache-dtype nvfp4\n\n--enable-prefix-caching")).toEqual([
      "--kv-cache-dtype nvfp4",
      "--enable-prefix-caching",
    ]);
  });
  it("keeps quoted json arguments intact as single lines", () => {
    expect(parseExtraArgs("--speculative-config '{\"method\":\"mtp\"}'")).toEqual([
      "--speculative-config '{\"method\":\"mtp\"}'",
    ]);
  });
});

describe("validateWizardModel", () => {
  it("accepts a valid docker config", () => {
    expect(validateWizardModel(wizModel({}))).toBe("");
  });
  it("rejects unpinned and latest images", () => {
    expect(validateWizardModel(wizModel({ image: "vllm/vllm-openai" }))).toContain("pinned");
    expect(validateWizardModel(wizModel({ image: "vllm/vllm-openai:latest" }))).toContain("pinned");
  });
  it("accepts digest-pinned images", () => {
    expect(validateWizardModel(wizModel({ image: "vllm/vllm-openai:qwen4@sha256:abc" }))).toBe("");
  });
  it("rejects relative python paths in binary mode", () => {
    expect(validateWizardModel(wizModel({ mode: "binary", python: "venv/bin/python" }))).toContain("absolute");
  });
  it("rejects empty model", () => {
    expect(validateWizardModel(wizModel({ model: "" }))).toContain("model id");
  });
});
