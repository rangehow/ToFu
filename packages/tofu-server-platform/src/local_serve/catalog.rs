#![forbid(unsafe_code)]
//! Pure-Rust curated open-model catalog and hardware fit (`lib/local_serve/_catalog.py`).

use crate::local_serve::plan::{pick_gpu, tier, value_as_f64, GIB_F64};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;

const CAPABLE_PARAMS_B: f64 = 7.0;
const CLOUD_MODEL_ID: &str = "deepseek-flash";
const CLOUD_TEMPLATE_KEY: &str = "deepseek";

struct CatalogEntry {
    id: &'static str,
    display: &'static str,
    params_b: f64,
    tags: &'static [&'static str],
    context: u64,
    hf_repo: &'static str,
    gguf_repo: &'static str,
    note: &'static str,
    modelscope: Option<&'static str>,
}

const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "qwen3-1.7b",
        display: "Qwen3-1.7B",
        params_b: 1.7,
        tags: &["chat", "multilingual"],
        context: 32768,
        hf_repo: "Qwen/Qwen3-1.7B",
        gguf_repo: "Qwen/Qwen3-1.7B-GGUF",
        note: "最小的 Qwen3：树莓派级硬件也能跑，适合体验流程",
        modelscope: Some("Qwen/Qwen3-1.7B"),
    },
    CatalogEntry {
        id: "qwen3-4b-instruct",
        display: "Qwen3-4B-Instruct-2507",
        params_b: 4.0,
        tags: &["chat", "multilingual"],
        context: 262144,
        hf_repo: "Qwen/Qwen3-4B-Instruct-2507",
        gguf_repo: "Qwen/Qwen3-4B-Instruct-2507-GGUF",
        note: "4B 档位口碑最好的通用指令模型，256k 上下文",
        modelscope: Some("Qwen/Qwen3-4B-Instruct-2507"),
    },
    CatalogEntry {
        id: "qwen3-4b-thinking",
        display: "Qwen3-4B-Thinking-2507",
        params_b: 4.0,
        tags: &["reasoning"],
        context: 262144,
        hf_repo: "Qwen/Qwen3-4B-Thinking-2507",
        gguf_repo: "Qwen/Qwen3-4B-Thinking-2507-GGUF",
        note: "小参数推理模型，数学/逻辑任务明显强于同尺寸指令版",
        modelscope: Some("Qwen/Qwen3-4B-Thinking-2507"),
    },
    CatalogEntry {
        id: "gemma-3-4b-it",
        display: "Gemma 3 4B IT",
        params_b: 4.0,
        tags: &["chat", "vision", "multilingual"],
        context: 131072,
        hf_repo: "google/gemma-3-4b-it",
        gguf_repo: "google/gemma-3-4b-it-qat-q4_0-gguf",
        note: "多模态（图文）小模型；HF 需先接受 Gemma 许可",
        modelscope: None,
    },
    CatalogEntry {
        id: "qwen3-8b",
        display: "Qwen3-8B",
        params_b: 8.0,
        tags: &["chat", "multilingual"],
        context: 32768,
        hf_repo: "Qwen/Qwen3-8B",
        gguf_repo: "Qwen/Qwen3-8B-GGUF",
        note: "8B 通用主力，消费级显卡的甜点位",
        modelscope: Some("Qwen/Qwen3-8B"),
    },
    CatalogEntry {
        id: "llama-3.1-8b",
        display: "Llama 3.1 8B Instruct",
        params_b: 8.0,
        tags: &["chat"],
        context: 131072,
        hf_repo: "meta-llama/Llama-3.1-8B-Instruct",
        gguf_repo: "unsloth/Meta-Llama-3.1-8B-Instruct-GGUF",
        note: "英文生态最成熟；HF 需先接受 Meta 许可",
        modelscope: None,
    },
    CatalogEntry {
        id: "deepseek-r1-distill-7b",
        display: "DeepSeek-R1-Distill-Qwen-7B",
        params_b: 7.0,
        tags: &["reasoning"],
        context: 131072,
        hf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-7B",
        gguf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-7B-GGUF",
        note: "R1 蒸馏推理模型，7B 即可体验思维链",
        modelscope: Some("deepseek-ai/DeepSeek-R1-Distill-Qwen-7B"),
    },
    CatalogEntry {
        id: "qwen3-14b",
        display: "Qwen3-14B",
        params_b: 14.0,
        tags: &["chat", "multilingual"],
        context: 32768,
        hf_repo: "Qwen/Qwen3-14B",
        gguf_repo: "Qwen/Qwen3-14B-GGUF",
        note: "14B 通用模型，12G 显存可用 Q4 量化流畅运行",
        modelscope: Some("Qwen/Qwen3-14B"),
    },
    CatalogEntry {
        id: "deepseek-r1-distill-14b",
        display: "DeepSeek-R1-Distill-Qwen-14B",
        params_b: 14.0,
        tags: &["reasoning"],
        context: 131072,
        hf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-14B",
        gguf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-14B-GGUF",
        note: "14B 推理蒸馏，中端显卡上的推理上限",
        modelscope: Some("deepseek-ai/DeepSeek-R1-Distill-Qwen-14B"),
    },
    CatalogEntry {
        id: "gemma-3-12b-it",
        display: "Gemma 3 12B IT",
        params_b: 12.0,
        tags: &["chat", "vision", "multilingual"],
        context: 131072,
        hf_repo: "google/gemma-3-12b-it",
        gguf_repo: "google/gemma-3-12b-it-qat-q4_0-gguf",
        note: "多模态中杯；HF 需先接受 Gemma 许可",
        modelscope: None,
    },
    CatalogEntry {
        id: "qwen3-coder-30b-a3b",
        display: "Qwen3-Coder-30B-A3B-Instruct",
        params_b: 30.0,
        tags: &["coding"],
        context: 262144,
        hf_repo: "Qwen/Qwen3-Coder-30B-A3B-Instruct",
        gguf_repo: "Qwen/Qwen3-Coder-30B-A3B-Instruct-GGUF",
        note: "MoE 编程模型：30B 总量仅 3B 激活，Q4 量化在 24G 显卡上飞快",
        modelscope: Some("Qwen/Qwen3-Coder-30B-A3B-Instruct"),
    },
    CatalogEntry {
        id: "qwen3-30b-a3b-instruct",
        display: "Qwen3-30B-A3B-Instruct-2507",
        params_b: 30.0,
        tags: &["chat", "coding", "multilingual"],
        context: 262144,
        hf_repo: "Qwen/Qwen3-30B-A3B-Instruct-2507",
        gguf_repo: "Qwen/Qwen3-30B-A3B-Instruct-2507-GGUF",
        note: "MoE 通用模型：3B 激活速度 + 30B 级知识，24G 显卡甜点",
        modelscope: Some("Qwen/Qwen3-30B-A3B-Instruct-2507"),
    },
    CatalogEntry {
        id: "qwen3-32b",
        display: "Qwen3-32B",
        params_b: 32.0,
        tags: &["chat", "multilingual"],
        context: 32768,
        hf_repo: "Qwen/Qwen3-32B",
        gguf_repo: "Qwen/Qwen3-32B-GGUF",
        note: "稠密 32B，Q4 量化需要约 24G 显存",
        modelscope: Some("Qwen/Qwen3-32B"),
    },
    CatalogEntry {
        id: "deepseek-r1-distill-32b",
        display: "DeepSeek-R1-Distill-Qwen-32B",
        params_b: 32.0,
        tags: &["reasoning"],
        context: 131072,
        hf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B",
        gguf_repo: "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B-GGUF",
        note: "32B 推理蒸馏，单卡 24G 的推理天花板",
        modelscope: Some("deepseek-ai/DeepSeek-R1-Distill-Qwen-32B"),
    },
    CatalogEntry {
        id: "gemma-3-27b-it",
        display: "Gemma 3 27B IT",
        params_b: 27.0,
        tags: &["chat", "vision", "multilingual"],
        context: 131072,
        hf_repo: "google/gemma-3-27b-it",
        gguf_repo: "google/gemma-3-27b-it-qat-q4_0-gguf",
        note: "多模态大杯；HF 需先接受 Gemma 许可",
        modelscope: None,
    },
];

fn bf16_bytes(params_b: f64) -> u64 {
    ((params_b * 2.0) * GIB_F64) as u64
}

fn q4km_bytes(params_b: f64) -> u64 {
    ((params_b * 0.62) * GIB_F64) as u64
}

fn tier_rank(t: &str) -> u8 {
    match t {
        "comfortable" => 0,
        "tight" => 1,
        "extreme" => 2,
        "cpu" => 3,
        _ => 4,
    }
}

fn purpose_tag(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "chat" => Some("chat"),
        "coding" => Some("coding"),
        "reasoning" => Some("reasoning"),
        "vision" => Some("vision"),
        "multilingual" => Some("multilingual"),
        _ => None,
    }
}

pub fn catalog_data() -> Value {
    let entries: Vec<Value> = CATALOG
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "display": e.display,
                "params_b": e.params_b,
                "tags": e.tags,
                "context": e.context,
                "note": e.note,
                "modelscope": e.modelscope,
                "variants": [
                    {
                        "kind": "hf",
                        "label": "BF16",
                        "weight_bytes": bf16_bytes(e.params_b),
                        "repo": e.hf_repo,
                    },
                    {
                        "kind": "gguf",
                        "label": "Q4_K_M",
                        "weight_bytes": q4km_bytes(e.params_b),
                        "repo": e.gguf_repo,
                    },
                ],
            })
        })
        .collect();
    json!({
        "LOCAL_MODEL_CATALOG": entries,
        "PURPOSE_TAGS": {
            "chat": "chat",
            "coding": "coding",
            "reasoning": "reasoning",
            "vision": "vision",
            "multilingual": "multilingual",
        },
    })
}

#[derive(Clone)]
struct FitOption {
    variant: &'static str,
    kind: &'static str,
    engine: &'static str,
    tier: &'static str,
    accel: &'static str,
    weight_bytes: u64,
    repo: &'static str,
}

impl FitOption {
    fn to_json_with_download(&self, entry: &CatalogEntry) -> Value {
        let mut download = Map::new();
        download.insert("hf_repo".into(), Value::String(self.repo.to_string()));
        download.insert(
            "hf_cmd".into(),
            Value::String(format!("huggingface-cli download {}", self.repo)),
        );
        if let Some(ms) = entry.modelscope {
            if self.kind == "hf" {
                download.insert(
                    "modelscope_cmd".into(),
                    Value::String(format!("modelscope download --model {ms}")),
                );
            }
        }
        json!({
            "variant": self.variant,
            "kind": self.kind,
            "engine": self.engine,
            "tier": self.tier,
            "accel": self.accel,
            "weight_bytes": self.weight_bytes,
            "repo": self.repo,
            "download": download,
        })
    }
}

fn fit_options(
    entry: &CatalogEntry,
    gpu: Option<&Value>,
    ram_available: Option<f64>,
) -> Vec<FitOption> {
    let variants = [
        ("hf", "BF16", bf16_bytes(entry.params_b), entry.hf_repo),
        (
            "gguf",
            "Q4_K_M",
            q4km_bytes(entry.params_b),
            entry.gguf_repo,
        ),
    ];
    let mut options = Vec::new();
    for (kind, label, weight, repo) in variants {
        if let Some(g) = gpu {
            let total = value_as_f64(g.get("vram_total_bytes")).unwrap_or(0.0);
            let free = value_as_f64(g.get("vram_free_bytes")).unwrap_or(0.0);
            let budget = total.min(free);
            let t = if weight != 0 {
                tier(weight as f64, budget)
            } else {
                Some("comfortable")
            };
            if let Some(resolved_tier) = t {
                options.push(FitOption {
                    variant: label,
                    kind,
                    engine: if kind == "hf" { "vllm" } else { "llamacpp" },
                    tier: resolved_tier,
                    accel: "gpu",
                    weight_bytes: weight,
                    repo,
                });
            }
        }
        if kind == "gguf" {
            if let Some(ram) = ram_available.filter(|&r| r > 0.0) {
                if (weight as f64) * 1.1 <= ram * 0.8 {
                    options.push(FitOption {
                        variant: label,
                        kind: "gguf",
                        engine: "llamacpp",
                        tier: "cpu",
                        accel: "cpu",
                        weight_bytes: weight,
                        repo,
                    });
                }
            }
        }
    }
    options
}

fn best_option_index(options: &[FitOption]) -> usize {
    let key = |o: &FitOption| (tier_rank(o.tier), if o.kind == "hf" { 0u8 } else { 1u8 });
    let mut best_idx = 0;
    let mut best_key = key(&options[0]);
    for (idx, opt) in options.iter().enumerate().skip(1) {
        let k = key(opt);
        if k < best_key {
            best_idx = idx;
            best_key = k;
        }
    }
    best_idx
}

pub fn evaluate_hardware(hardware: &Value, purpose: Option<&str>, limit: i64) -> Value {
    let gpu = pick_gpu(hardware);
    let ram_available = value_as_f64(hardware.get("ram_available_bytes"));
    let tag = purpose.and_then(purpose_tag);

    let filtered: Vec<&CatalogEntry> = if let Some(t) = tag {
        let matches: Vec<&CatalogEntry> = CATALOG.iter().filter(|e| e.tags.contains(&t)).collect();
        if matches.is_empty() {
            CATALOG.iter().collect()
        } else {
            matches
        }
    } else {
        CATALOG.iter().collect()
    };

    let mut candidates: Vec<(u8, f64, Value)> = Vec::new();
    for entry in filtered {
        let options = fit_options(entry, gpu, ram_available);
        if options.is_empty() {
            continue;
        }
        let best_idx = best_option_index(&options);
        let best = &options[best_idx];
        let alternatives: Vec<Value> = options
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != best_idx)
            .map(|(_, opt)| opt.to_json_with_download(entry))
            .collect();
        let rank = tier_rank(best.tier);
        let cand = json!({
            "id": entry.id,
            "display": entry.display,
            "params_b": entry.params_b,
            "tags": entry.tags,
            "context": entry.context,
            "note": entry.note,
            "tier": best.tier,
            "best": best.to_json_with_download(entry),
            "alternatives": alternatives,
        });
        candidates.push((rank, entry.params_b, cand));
    }

    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal))
    });

    let take_n = limit.max(1) as usize;
    Value::Array(
        candidates
            .into_iter()
            .take(take_n)
            .map(|(_, _, c)| c)
            .collect(),
    )
}

pub fn cloud_alternative(candidates: &Value, pricing: &Value) -> Value {
    let reason = if let Some(arr) = candidates.as_array().filter(|a| !a.is_empty()) {
        let top = &arr[0];
        let top_tier = top.get("tier").and_then(Value::as_str).unwrap_or("");
        let top_params = value_as_f64(top.get("params_b")).unwrap_or(0.0);
        if tier_rank(top_tier) <= tier_rank("tight") && top_params >= CAPABLE_PARAMS_B {
            return Value::Null;
        }
        format!(
            "本机只能勉强运行 {}B 以下的小模型，日常问答与 Agent 任务的体验会明显受限",
            CAPABLE_PARAMS_B as i64
        )
    } else {
        "当前硬件（无可用 NVIDIA GPU 或内存不足）无法运行目录中的任何模型".to_string()
    };

    let p_obj = pricing.as_object();
    json!({
        "kind": "cloud_api",
        "template_key": CLOUD_TEMPLATE_KEY,
        "model_id": CLOUD_MODEL_ID,
        "display": "DeepSeek V4.1 Flash",
        "reason": reason,
        "pricing": {
            "input": p_obj.and_then(|o| o.get("input")).cloned().unwrap_or(Value::Null),
            "output": p_obj.and_then(|o| o.get("output")).cloned().unwrap_or(Value::Null),
            "currency": "USD",
            "unit": "per_million_tokens",
            "cache_read_mul": p_obj.and_then(|o| o.get("cacheReadMul")).cloned().unwrap_or(Value::Null),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_serve::plan::GIB;

    fn hw(gpu_gib: Option<u64>, ram_gib: u64) -> Value {
        let gpus = match gpu_gib {
            Some(v) => vec![json!({
                "index": 0,
                "name": "TestGPU",
                "vram_free_bytes": v * GIB,
                "vram_total_bytes": v * GIB,
            })],
            None => vec![],
        };
        json!({
            "gpus": gpus,
            "ram_available_bytes": ram_gib * GIB,
            "ram_total_bytes": ram_gib * GIB,
        })
    }

    #[test]
    fn strong_gpu_ranks_comfortable_first_and_suppresses_cloud() {
        let cands = evaluate_hardware(&hw(Some(24), 64), None, 6);
        let arr = cands.as_array().unwrap();
        assert!(!arr.is_empty());
        assert_eq!(arr[0]["tier"], "comfortable");
        assert!(cloud_alternative(&cands, &json!({})).is_null());
    }

    #[test]
    fn cpu_only_triggers_cloud_alternative() {
        let cands = evaluate_hardware(&hw(None, 64), None, 6);
        let arr = cands.as_array().unwrap();
        assert!(!arr.is_empty());
        assert!(arr.iter().all(|c| c["tier"] == "cpu"));
        let alt = cloud_alternative(
            &cands,
            &json!({"input": 0.14, "output": 0.28, "cacheReadMul": 0.1}),
        );
        assert_eq!(alt["model_id"], "deepseek-flash");
        assert_eq!(alt["pricing"]["cache_read_mul"], 0.1);
    }

    #[test]
    fn tiny_ram_no_gpu_yields_empty() {
        let cands = evaluate_hardware(&hw(None, 1), None, 6);
        assert_eq!(cands.as_array().unwrap().len(), 0);
    }
}
