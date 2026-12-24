//! Native Rust handlers for local model serving hardware probe, model catalog
//! recommendations, and managed deployment status reads
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `lib/local_serve/{_probe,_catalog,_plan}.py`):
//! - `GET` / `HEAD` `/api/v4/local-serve/hardware`
//! - `GET` / `HEAD` `/api/v4/local-serve/recommendations`
//! - `GET` / `HEAD` `/api/v4/local-serve/deployments` (personal-mode ledger and
//!   live process and model endpoint evidence).

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use crate::routes::{
    http_client, is_personal_deployment, query_param, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_not_found, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
#[path = "local_serve_reconcile.rs"]
mod reconcile;

use std::path::Path;
use std::process::Command;

const GIB: f64 = (1u64 << 30) as f64;
const WEIGHT_OVERHEAD: f64 = 1.2;
const CAPABLE_PARAMS_B: f64 = 7.0;
const LOCAL_MODELS_TIMEOUT_SECS: u64 = 2;
const LOCAL_MODELS_MAX_BYTES: usize = 65_536;
const LOCAL_DEPLOYMENT_LOG_TAIL_BYTES: u64 = 4_000;

struct CatalogEntry {
    id: &'static str,
    display: &'static str,
    params_b: f64,
    tags: &'static [&'static str],
    context: i64,
    hf_repo: &'static str,
    gguf_repo: &'static str,
    note: &'static str,
    modelscope: Option<&'static str>,
}

const LOCAL_MODEL_CATALOG: &[CatalogEntry] = &[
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

#[derive(Clone)]
struct GpuInfo {
    index: i64,
    name: String,
    vram_total_bytes: u64,
    vram_free_bytes: u64,
    driver: String,
    compute_cap: String,
}

#[derive(Clone)]
struct HardwareSnapshot {
    gpus: Vec<GpuInfo>,
    ram_total_bytes: Option<u64>,
    ram_available_bytes: Option<u64>,
    ram_source: &'static str,
    disk_free_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    disk_path: Option<String>,
    cpu_count: usize,
    ollama_num_parallel: Option<String>,
}

impl HardwareSnapshot {
    fn to_json(&self) -> Value {
        let gpus: Vec<Value> = self
            .gpus
            .iter()
            .map(|g| {
                json!({
                    "index": g.index,
                    "name": g.name,
                    "vram_total_bytes": g.vram_total_bytes,
                    "vram_free_bytes": g.vram_free_bytes,
                    "driver": g.driver,
                    "compute_cap": g.compute_cap,
                })
            })
            .collect();
        let mut obj = serde_json::Map::new();
        obj.insert("gpus".to_owned(), Value::Array(gpus));
        obj.insert(
            "ram_total_bytes".to_owned(),
            self.ram_total_bytes.map(Value::from).unwrap_or(Value::Null),
        );
        obj.insert(
            "ram_available_bytes".to_owned(),
            self.ram_available_bytes
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "source".to_owned(),
            Value::String(self.ram_source.to_owned()),
        );
        obj.insert(
            "disk_free_bytes".to_owned(),
            self.disk_free_bytes.map(Value::from).unwrap_or(Value::Null),
        );
        obj.insert(
            "disk_total_bytes".to_owned(),
            self.disk_total_bytes
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        if let Some(dp) = &self.disk_path {
            obj.insert("disk_path".to_owned(), Value::String(dp.clone()));
        }
        obj.insert("cpu_count".to_owned(), Value::from(self.cpu_count as u64));
        obj.insert(
            "ollama_env".to_owned(),
            json!({
                "OLLAMA_NUM_PARALLEL": self.ollama_num_parallel,
            }),
        );
        Value::Object(obj)
    }
}

fn read_first_int(paths: &[&str]) -> Option<u64> {
    for p in paths {
        if let Ok(text) = std::fs::read_to_string(p) {
            if let Ok(val) = text.trim().parse::<u64>() {
                return Some(val);
            }
        }
    }
    None
}

fn probe_ram() -> (Option<u64>, Option<u64>, &'static str) {
    let limit = read_first_int(&[
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ])
    .filter(|&v| v > 0 && v < (1u64 << 62));
    let usage = read_first_int(&[
        "/sys/fs/cgroup/memory.current",
        "/sys/fs/cgroup/memory/memory.usage_in_bytes",
    ]);
    if let Some(lim) = limit {
        return (
            Some(lim),
            Some(lim.saturating_sub(usage.unwrap_or(0))),
            "cgroup",
        );
    }
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        let mut total_kb: u64 = 0;
        let mut avail_kb: u64 = 0;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                if let Some(tok) = rest.split_whitespace().next() {
                    total_kb = tok.parse().unwrap_or(0);
                }
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                if let Some(tok) = rest.split_whitespace().next() {
                    avail_kb = tok.parse().unwrap_or(0);
                }
            }
        }
        if total_kb > 0 {
            return (
                Some(total_kb.saturating_mul(1024)),
                Some(avail_kb.saturating_mul(1024)),
                "procfs",
            );
        }
    }
    (None, None, "unknown")
}

const GPU_QUERY: &[&str] = &[
    "--query-gpu=index,name,memory.total,memory.free,driver_version,compute_cap",
    "--format=csv,noheader,nounits",
];

fn probe_gpus() -> Vec<GpuInfo> {
    probe_gpus_with(
        "nvidia-smi",
        std::time::Duration::from_secs(LOCAL_MODELS_TIMEOUT_SECS),
    )
}

fn probe_gpus_with(program: &str, timeout: std::time::Duration) -> Vec<GpuInfo> {
    let mut cmd = Command::new(program);
    cmd.args(GPU_QUERY);
    let Some(output) = crate::routes::update::run_command_bounded_with_cap(
        &mut cmd,
        timeout,
        LOCAL_MODELS_MAX_BYTES,
        "routes::local_serve::nvidia_smi",
    ) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_gpu_report(&output.stdout)
}

fn parse_gpu_report(stdout: &[u8]) -> Vec<GpuInfo> {
    let stdout = String::from_utf8_lossy(stdout);
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 6 {
            continue;
        }
        let (Ok(index), Ok(total_mb), Ok(free_mb)) = (
            parts[0].parse::<i64>(),
            parts[2].parse::<f64>(),
            parts[3].parse::<f64>(),
        ) else {
            continue;
        };
        gpus.push(GpuInfo {
            index,
            name: parts[1].to_owned(),
            vram_total_bytes: (total_mb.max(0.0) as u64).saturating_mul(1024 * 1024),
            vram_free_bytes: (free_mb.max(0.0) as u64).saturating_mul(1024 * 1024),
            driver: parts[4].to_owned(),
            compute_cap: parts[5].to_owned(),
        });
    }
    gpus
}

#[cfg(target_os = "linux")]
pub(super) async fn observe_home_resources(
    selection: &tofu_resource_fabric::observations::ObservationSelection<'_>,
    data_dir: &Path,
) -> tofu_resource_fabric::observations::LocalObservation {
    use std::collections::BTreeMap;
    use tofu_resource_fabric::{
        discovery::{AcceleratorFact, ComputeFacts, ToolchainFact},
        observations::{Dimension, LocalObservation, StorageObservation, StorageScope},
        toolchain_discovery::{find_program, TOOLCHAINS},
    };

    let (compute, memory_source) = if selection.wants(Dimension::Compute) {
        let gpus = crate::spawn_blocking(probe_gpus).await.unwrap_or_default();
        let mut groups = BTreeMap::new();
        for gpu in gpus {
            *groups
                .entry((gpu.name, gpu.vram_total_bytes))
                .or_insert(0u32) += 1;
        }
        let (total, _, source) = probe_ram();
        let compute = ComputeFacts {
            cpu_cores: std::thread::available_parallelism()
                .ok()
                .and_then(|cpu| u32::try_from(cpu.get()).ok()),
            memory_gib: total.map(|bytes| bytes as f64 / GIB),
            accelerators: groups
                .into_iter()
                .map(|((name, bytes), count)| AcceleratorFact {
                    kind: "gpu".into(),
                    model: Some(name),
                    count,
                    memory_gib_per_device: Some(bytes as f64 / GIB),
                })
                .collect(),
        };
        (Some(compute), total.map(|_| source))
    } else {
        (None, None)
    };
    let storage = selection
        .wants(Dimension::Storage)
        .then(|| {
            rustix::fs::statvfs(data_dir)
                .ok()
                .map(|stat| StorageObservation {
                    scope: StorageScope::HomeDataVolume,
                    disk_total_gib: Some(stat.f_blocks as f64 * stat.f_frsize as f64 / GIB),
                    disk_free_gib: Some(stat.f_bavail as f64 * stat.f_frsize as f64 / GIB),
                })
        })
        .flatten();
    let runtimes = selection.wants(Dimension::Runtime).then(|| {
        TOOLCHAINS
            .iter()
            .filter(|(_, names, _)| names.iter().any(|name| find_program(name, None).is_some()))
            .map(|(name, _, _)| {
                (
                    (*name).to_owned(),
                    ToolchainFact {
                        available: true,
                        version: None,
                    },
                )
            })
            .collect()
    });
    LocalObservation {
        observed_at: crate::routes::now_millis() as f64 / 1000.0,
        compute,
        memory_source,
        storage,
        runtimes,
    }
}

fn probe_disk_usage(target: &Path) -> (Option<u64>, Option<u64>, Option<String>) {
    probe_disk_usage_with(
        "df",
        target,
        std::time::Duration::from_secs(LOCAL_MODELS_TIMEOUT_SECS),
    )
}

fn probe_disk_usage_with(
    program: &str,
    target: &Path,
    timeout: std::time::Duration,
) -> (Option<u64>, Option<u64>, Option<String>) {
    let target_str = target.to_string_lossy().into_owned();
    let mut cmd = Command::new(program);
    cmd.args(["-B1", "-P", "--"]).arg(target);
    let Some(output) = crate::routes::update::run_command_bounded_with_cap(
        &mut cmd,
        timeout,
        LOCAL_MODELS_MAX_BYTES,
        "routes::local_serve::df",
    ) else {
        return (None, None, None);
    };
    if !output.status.success() {
        return (None, None, None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().nth(1) else {
        return (None, None, None);
    };
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return (None, None, None);
    }
    let (Ok(total), Ok(avail)) = (cols[1].parse::<u64>(), cols[3].parse::<u64>()) else {
        return (None, None, None);
    };
    (Some(avail), Some(total), Some(target_str))
}

fn probe_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .max(1)
}

fn probe_hardware(data_dir: &Path) -> HardwareSnapshot {
    let (ram_total_bytes, ram_available_bytes, ram_source) = probe_ram();
    let (disk_free_bytes, disk_total_bytes, disk_path) = probe_disk_usage(data_dir);
    let gpus = probe_gpus();
    let cpu_count = probe_cpu_count();
    let ollama_num_parallel = std::env::var("OLLAMA_NUM_PARALLEL").ok();
    HardwareSnapshot {
        gpus,
        ram_total_bytes,
        ram_available_bytes,
        ram_source,
        disk_free_bytes,
        disk_total_bytes,
        disk_path,
        cpu_count,
        ollama_num_parallel,
    }
}

fn tier_rank(tier: &str) -> u8 {
    match tier {
        "comfortable" => 0,
        "tight" => 1,
        "extreme" => 2,
        "cpu" => 3,
        _ => 4,
    }
}

fn compute_tier(weight_bytes: u64, vram_total: u64) -> Option<&'static str> {
    let need = (weight_bytes as f64) * WEIGHT_OVERHEAD;
    let vram = vram_total as f64;
    if need <= vram * 0.70 {
        Some("comfortable")
    } else if need <= vram * 0.92 {
        Some("tight")
    } else if need <= vram * 1.00 {
        Some("extreme")
    } else {
        None
    }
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

fn download_hint(entry: &CatalogEntry, opt: &FitOption) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("hf_repo".to_owned(), Value::String(opt.repo.to_owned()));
    obj.insert(
        "hf_cmd".to_owned(),
        Value::String(format!("huggingface-cli download {}", opt.repo)),
    );
    if let Some(ms) = entry.modelscope {
        if opt.kind == "hf" {
            obj.insert(
                "modelscope_cmd".to_owned(),
                Value::String(format!("modelscope download --model {ms}")),
            );
        }
    }
    Value::Object(obj)
}

fn option_to_json(entry: &CatalogEntry, opt: &FitOption) -> Value {
    json!({
        "variant": opt.variant,
        "kind": opt.kind,
        "engine": opt.engine,
        "tier": opt.tier,
        "accel": opt.accel,
        "weight_bytes": opt.weight_bytes,
        "repo": opt.repo,
        "download": download_hint(entry, opt),
    })
}

fn evaluate_hardware(hw: &HardwareSnapshot, purpose: &str) -> (Vec<Value>, Option<Value>) {
    let best_gpu = hw.gpus.iter().max_by_key(|g| g.vram_free_bytes);
    let ram_avail = hw.ram_available_bytes;
    let tag = match purpose.trim() {
        "chat" => Some("chat"),
        "coding" => Some("coding"),
        "reasoning" => Some("reasoning"),
        "vision" => Some("vision"),
        "multilingual" => Some("multilingual"),
        _ => None,
    };
    let filtered: Vec<&CatalogEntry> = if let Some(t) = tag {
        let matches: Vec<&CatalogEntry> = LOCAL_MODEL_CATALOG
            .iter()
            .filter(|e| e.tags.contains(&t))
            .collect();
        if matches.is_empty() {
            LOCAL_MODEL_CATALOG.iter().collect()
        } else {
            matches
        }
    } else {
        LOCAL_MODEL_CATALOG.iter().collect()
    };

    struct RankedCandidate {
        tier: &'static str,
        params_b: f64,
        json: Value,
    }

    let mut ranked = Vec::new();
    for entry in filtered {
        let variants = [
            (
                "BF16",
                "hf",
                (entry.params_b * 2.0 * GIB) as u64,
                entry.hf_repo,
            ),
            (
                "Q4_K_M",
                "gguf",
                (entry.params_b * 0.62 * GIB) as u64,
                entry.gguf_repo,
            ),
        ];
        let mut options = Vec::new();
        for (label, kind, weight, repo) in variants {
            if let Some(gpu) = best_gpu {
                let budget = gpu.vram_total_bytes.min(gpu.vram_free_bytes);
                let tier = if weight > 0 {
                    compute_tier(weight, budget)
                } else {
                    Some("comfortable")
                };
                if let Some(t) = tier {
                    options.push(FitOption {
                        variant: label,
                        kind,
                        engine: if kind == "hf" { "vllm" } else { "llamacpp" },
                        tier: t,
                        accel: "gpu",
                        weight_bytes: weight,
                        repo,
                    });
                }
            }
            if kind == "gguf" {
                if let Some(ram) = ram_avail {
                    if ram > 0 && (weight as f64) * 1.1 <= (ram as f64) * 0.8 {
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
        if options.is_empty() {
            continue;
        }
        let best_idx = options
            .iter()
            .enumerate()
            .min_by_key(|(_, o)| (tier_rank(o.tier), u8::from(o.kind != "hf")))
            .map(|(i, _)| i)
            .unwrap_or(0);
        let best = &options[best_idx];
        let alternatives: Vec<Value> = options
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != best_idx)
            .map(|(_, o)| option_to_json(entry, o))
            .collect();
        let tags: Vec<Value> = entry
            .tags
            .iter()
            .map(|t| Value::String((*t).to_owned()))
            .collect();
        ranked.push(RankedCandidate {
            tier: best.tier,
            params_b: entry.params_b,
            json: json!({
                "id": entry.id,
                "display": entry.display,
                "params_b": entry.params_b,
                "tags": tags,
                "context": entry.context,
                "note": entry.note,
                "tier": best.tier,
                "best": option_to_json(entry, best),
                "alternatives": alternatives,
            }),
        });
    }
    ranked.sort_by(|a, b| {
        tier_rank(a.tier).cmp(&tier_rank(b.tier)).then_with(|| {
            b.params_b
                .partial_cmp(&a.params_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    ranked.truncate(6);

    let cloud_alt = if let Some(top) = ranked.first() {
        if tier_rank(top.tier) <= tier_rank("tight") && top.params_b >= CAPABLE_PARAMS_B {
            None
        } else {
            Some(json!({
                "kind": "cloud_api",
                "template_key": "deepseek",
                "model_id": "deepseek-flash",
                "display": "DeepSeek V4.1 Flash",
                "reason": "本机只能勉强运行 7B 以下的小模型，日常问答与 Agent 任务的体验会明显受限",
                "pricing": {
                    "input": 0.15,
                    "output": 0.60,
                    "currency": "USD",
                    "unit": "per_million_tokens",
                    "cache_read_mul": 0.02,
                },
            }))
        }
    } else {
        Some(json!({
            "kind": "cloud_api",
            "template_key": "deepseek",
            "model_id": "deepseek-flash",
            "display": "DeepSeek V4.1 Flash",
            "reason": "当前硬件（无可用 NVIDIA GPU 或内存不足）无法运行目录中的任何模型",
            "pricing": {
                "input": 0.15,
                "output": 0.60,
                "currency": "USD",
                "unit": "per_million_tokens",
                "cache_read_mul": 0.02,
            },
        }))
    };

    let candidates: Vec<Value> = ranked.into_iter().map(|r| r.json).collect();
    (candidates, cloud_alt)
}

#[cfg(unix)]
fn open_deployment_log_file(root: &Path, id: &str) -> Option<File> {
    use rustix::fs::{open, openat, Mode, OFlags};

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let serve = open(root.join("local_serve"), dir_flags, Mode::empty()).ok()?;
    let logs = openat(&serve, "logs", dir_flags, Mode::empty()).ok()?;
    let file = openat(
        &logs,
        format!("{id}.log"),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    Some(File::from(file))
}

#[cfg(not(unix))]
fn open_deployment_log_file(root: &Path, id: &str) -> Option<File> {
    let serve = root.join("local_serve");
    let serve_meta = std::fs::symlink_metadata(&serve).ok()?;
    if serve_meta.file_type().is_symlink() || !serve_meta.is_dir() {
        return None;
    }
    let logs = serve.join("logs");
    let logs_meta = std::fs::symlink_metadata(&logs).ok()?;
    if logs_meta.file_type().is_symlink() || !logs_meta.is_dir() {
        return None;
    }
    let log_path = logs.join(format!("{id}.log"));
    let log_meta = std::fs::symlink_metadata(&log_path).ok()?;
    if log_meta.file_type().is_symlink() || !log_meta.is_file() {
        return None;
    }
    File::open(log_path).ok()
}

fn deployment_log_tail(root: &Path, id: &str) -> Option<String> {
    if !id.starts_with("ls_")
        || !id
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return None;
    }
    let mut file = open_deployment_log_file(root, id)?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    file.seek(SeekFrom::Start(
        metadata
            .len()
            .saturating_sub(LOCAL_DEPLOYMENT_LOG_TAIL_BYTES),
    ))
    .ok()?;
    let mut bytes = Vec::new();
    file.take(LOCAL_DEPLOYMENT_LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn deployment_rows(ledger_path: &Path, data_root: &Path, owner_id: i64) -> io::Result<Vec<Value>> {
    let raw = match read_regular_nofollow_bounded(ledger_path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(raw) => raw,
        Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
        Err(error @ (BoundedReadError::Symlink | BoundedReadError::NotRegularFile)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                error.to_string(),
            ));
        }
        Err(error @ BoundedReadError::TooLarge { .. }) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                error.to_string(),
            ));
        }
        Err(BoundedReadError::Io(error)) => return Err(error),
    };
    let mut ledger: Value = serde_json::from_slice(&raw)?;
    let rows = ledger
        .get_mut("instances")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid deployment ledger"))?;
    let mut owned = Vec::new();
    for mut row in rows.drain(..) {
        let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let ownership = reconcile::evaluate_row_owner(&row, owner_id);
        if ownership["action"] == "deny" {
            continue;
        }
        let tail = deployment_log_tail(data_root, id).unwrap_or_default();
        if ownership["action"] == "stamp" {
            row["owner_user_id"] = json!(owner_id);
        }
        let alive = row["pid"]
            .as_i64()
            .is_some_and(reconcile::pid_is_alive_native);
        if reconcile::status_reconcile(&row, alive)["reconcile_stopped"] == true {
            row["status"] = json!("stopped");
            row["pid"] = Value::Null;
        }
        row["ok"] = Value::Bool(true);
        row["pid_alive"] = Value::Bool(alive);
        row["serving"] = Value::Bool(false);
        row["log_tail"] = Value::String(tail);
        let mut status = reconcile::reconcile_deployment_status(&row, false);
        owned.push(status["status"].take());
    }
    Ok(owned)
}

async fn probe_managed_model(row: &Value) -> bool {
    let Some(port) = row["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
    else {
        return false;
    };
    let url = format!("http://127.0.0.1:{port}/v1/models");
    let probe = http_client::request_bytes(
        "GET",
        &url,
        &[],
        None,
        LOCAL_MODELS_TIMEOUT_SECS,
        false,
        LOCAL_MODELS_MAX_BYTES,
    );
    let Ok(Ok(response)) = tokio::time::timeout(
        std::time::Duration::from_secs(LOCAL_MODELS_TIMEOUT_SECS),
        probe,
    )
    .await
    else {
        return false;
    };
    if response.status != 200 {
        return false;
    }
    let served_name = row["served_name"].as_str().unwrap_or_default();
    if served_name.is_empty() {
        return true;
    }
    serde_json::from_slice::<Value>(&response.body)
        .ok()
        .is_some_and(|body| {
            body["data"]
                .as_array()
                .is_some_and(|models| models.iter().any(|model| model["id"] == served_name))
        })
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    match path {
        "/api/v4/local-serve/hardware" => {
            let data_dir = routes.data_dir();
            let Ok(hw) = crate::spawn_blocking(move || probe_hardware(&data_dir)).await else {
                return Some(v4_internal_error(
                    method,
                    "Failed to probe local serving hardware",
                    path,
                    request_id,
                ));
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "hardware": hw.to_json() }),
                request_id,
            ))
        }
        "/api/v4/local-serve/recommendations" => {
            let purpose = query_param(query, "purpose")
                .unwrap_or_default()
                .trim()
                .to_owned();
            let data_dir = routes.data_dir();
            let Ok(hw) = crate::spawn_blocking(move || probe_hardware(&data_dir)).await else {
                return Some(v4_internal_error(
                    method,
                    "Failed to probe local serving hardware",
                    path,
                    request_id,
                ));
            };
            let (candidates, cloud_alt) = evaluate_hardware(&hw, &purpose);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "hardware": hw.to_json(),
                    "purpose": purpose,
                    "candidates": candidates,
                    "cloud_alternative": cloud_alt,
                }),
                request_id,
            ))
        }
        "/api/v4/local-serve/deployments" => {
            let owner = principal.and_then(|p| p.owner_user_id);
            let Some(owner_id) = owner.filter(|id| *id > 0) else {
                return Some(v4_not_found(
                    method,
                    "local serve deployments",
                    path,
                    request_id,
                ));
            };
            if !is_personal_deployment() || owner_id != PERSONAL_USER_ID {
                return Some(v4_forbidden(
                    method,
                    "Local model serving is only available in personal deployments",
                    path,
                    request_id,
                ));
            }
            let ledger = routes.config_dir().join("local_serve.json");
            let data = routes.data_dir();
            let read =
                crate::spawn_blocking(move || deployment_rows(&ledger, &data, owner_id)).await;
            let Ok(Ok(mut rows)) = read else {
                return Some(v4_internal_error(
                    method,
                    "Managed deployment ledger unavailable",
                    path,
                    request_id,
                ));
            };
            for row in &mut rows {
                if row["status"] == "running" && row["pid_alive"] == true {
                    row["serving"] = Value::Bool(probe_managed_model(row).await);
                }
            }
            let mut result = reconcile::list_deployments_response(&Value::Array(rows));
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "instances": result["instances"].take(),
                    "engines": result["engines"].take(),
                }),
                request_id,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;

    #[cfg(unix)]
    fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                script.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        script
    }

    #[cfg(unix)]
    #[test]
    fn probe_disk_usage_passes_double_dash_and_times_out_hanging_stub() {
        let temp = tempfile::tempdir().unwrap();
        let args_file = temp.path().join("args.txt");
        let df_stub = write_stub(
            temp.path(),
            "fake-df.sh",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf 'Filesystem 1024-blocks Used Available Capacity Mounted on\\n/dev/sda1 4096 1024 3072 25%% /\\n'",
                args_file.display()
            ),
        );
        let (avail, total, path) = probe_disk_usage_with(
            df_stub.to_str().unwrap(),
            Path::new("-leading-dash"),
            Duration::from_secs(5),
        );
        assert_eq!(
            (avail, total, path.as_deref()),
            (Some(3072), Some(4096), Some("-leading-dash"))
        );
        let recorded: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(recorded, vec!["-B1", "-P", "--", "-leading-dash"]);

        let pid_file = temp.path().join("df-hang.pid");
        let hang_stub = write_stub(
            temp.path(),
            "hang-df.sh",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let stub_str = hang_stub.to_str().unwrap().to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(probe_disk_usage_with(
                &stub_str,
                Path::new("/"),
                Duration::from_millis(150),
            ));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
            let _ = handle.join();
            panic!("probe_disk_usage_with did not time out hanging stub promptly");
        }
        let _ = handle.join();
        assert_eq!(outcome.unwrap(), (None, None, None));
    }

    #[cfg(unix)]
    #[test]
    fn probe_gpus_times_out_hanging_stub() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("gpu-hang.pid");
        let hang_stub = write_stub(
            temp.path(),
            "hang-smi.sh",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let stub_str = hang_stub.to_str().unwrap().to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(probe_gpus_with(&stub_str, Duration::from_millis(150)).len());
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
            let _ = handle.join();
            panic!("probe_gpus_with did not time out hanging stub promptly");
        }
        let _ = handle.join();
        assert_eq!(outcome.unwrap(), 0);
    }

    #[test]
    fn deployment_rows_preserves_owner_filter_and_not_found_and_rejects_oversized_symlink_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();

        let missing = tmp.path().join("missing.json");
        assert!(deployment_rows(&missing, &data, 1).unwrap().is_empty());

        let ledger = tmp.path().join("local_serve.json");
        std::fs::write(
            &ledger,
            serde_json::to_vec(&json!({
                "instances": [
                    { "id": "ls_mine", "owner_user_id": 1, "status": "stopped" },
                    { "id": "ls_other", "owner_user_id": 2, "status": "stopped" },
                    { "id": "ls_unowned", "status": "stopped" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let rows = deployment_rows(&ledger, &data, 1).unwrap();
        let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
        assert_eq!(ids, vec!["ls_mine", "ls_unowned"]);
        assert_eq!(rows[1]["owner_user_id"], json!(1));

        let oversized_json = tmp.path().join("oversized.json");
        let prefix = r#"{"instances":["#;
        let suffix = "]}";
        let pad = " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&oversized_json, format!("{prefix}{pad}{suffix}")).unwrap();
        let over_err = deployment_rows(&oversized_json, &data, 1)
            .expect_err("oversized valid JSON ledger must be rejected");
        assert_eq!(over_err.kind(), io::ErrorKind::InvalidData);

        let sparse = tmp.path().join("sparse.json");
        let sparse_file = File::create(&sparse).unwrap();
        sparse_file
            .set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
            .unwrap();
        let sparse_err = deployment_rows(&sparse, &data, 1)
            .expect_err("oversized sparse ledger must be rejected");
        assert_eq!(sparse_err.kind(), io::ErrorKind::InvalidData);
        assert!(sparse_err.to_string().contains("maximum size"));

        let dir = tmp.path().join("dir.json");
        std::fs::create_dir(&dir).unwrap();
        let dir_err = deployment_rows(&dir, &data, 1).expect_err("directory must be rejected");
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(&ledger, &link).unwrap();
            let link_err = deployment_rows(&link, &data, 1).expect_err("symlink must be rejected");
            assert_eq!(link_err.kind(), io::ErrorKind::InvalidInput);

            let fifo = tmp.path().join("pipe.json");
            crate::test_fs_helpers::make_fifo(&fifo);
            let fifo_clone = fifo.clone();
            let data_clone = data.clone();
            let kind = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "deployment_rows FIFO",
                move || {
                    deployment_rows(&fifo_clone, &data_clone, 1)
                        .expect_err("FIFO must be rejected")
                        .kind()
                },
            );
            assert_eq!(kind, io::ErrorKind::InvalidInput);
        }
    }
}
