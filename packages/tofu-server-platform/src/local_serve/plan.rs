#![forbid(unsafe_code)]
//! Pure-Rust deterministic engine selection and launch policy (`lib/local_serve/_plan.py`).

use serde_json::{json, Map, Value};

pub const GIB: u64 = 1 << 30;
pub const GIB_I128: i128 = 1 << 30;
pub const GIB_F64: f64 = (1u64 << 30) as f64;
pub const MANAGED_PORT_BASE: i64 = 18100;
const WEIGHT_OVERHEAD: f64 = 1.2;

#[derive(Debug, Clone, Copy)]
pub(crate) struct EngineSpec {
    pub id: &'static str,
    pub display: &'static str,
    pub install_kind: &'static str,
    pub packages: &'static [&'static str],
    pub uv_args: &'static [&'static str],
    pub disk_need_bytes: u64,
    pub needs_nvidia: bool,
}

pub(crate) const ENGINE_SPEC_LIST: &[EngineSpec] = &[
    EngineSpec {
        id: "vllm",
        display: "vLLM",
        install_kind: "uv_venv",
        packages: &["vllm==0.28.*"],
        uv_args: &["--torch-backend", "auto"],
        disk_need_bytes: 9 * GIB,
        needs_nvidia: true,
    },
    EngineSpec {
        id: "sglang",
        display: "SGLang",
        install_kind: "uv_venv",
        packages: &["sglang[all]==0.5.*"],
        uv_args: &[],
        disk_need_bytes: 9 * GIB,
        needs_nvidia: true,
    },
    EngineSpec {
        id: "ollama",
        display: "Ollama",
        install_kind: "ollama_installer",
        packages: &[],
        uv_args: &[],
        disk_need_bytes: 2 * GIB,
        needs_nvidia: false,
    },
    EngineSpec {
        id: "llamacpp",
        display: "llama.cpp",
        install_kind: "github_release",
        packages: &[],
        uv_args: &[],
        disk_need_bytes: GIB,
        needs_nvidia: false,
    },
];

pub(crate) fn find_engine_spec(engine: &str) -> Option<&'static EngineSpec> {
    ENGINE_SPEC_LIST.iter().find(|spec| spec.id == engine)
}

pub fn engine_specs_json() -> Value {
    let mut map = Map::new();
    for spec in ENGINE_SPEC_LIST {
        map.insert(
            spec.id.to_string(),
            json!({
                "display": spec.display,
                "install_kind": spec.install_kind,
                "packages": spec.packages,
                "uv_args": spec.uv_args,
                "disk_need_bytes": spec.disk_need_bytes,
                "needs_nvidia": spec.needs_nvidia,
            }),
        );
    }
    Value::Object(map)
}

pub fn plan_constants() -> Value {
    json!({
        "MANAGED_PORT_BASE": MANAGED_PORT_BASE,
        "ENGINE_SPECS": engine_specs_json(),
    })
}

fn engine_order(fmt: &str, has_gpu: bool) -> &'static [&'static str] {
    match (fmt, has_gpu) {
        ("hf", true) => &["vllm", "sglang"],
        ("hf", false) => &[],
        ("gguf", true) | ("gguf", false) => &["llamacpp", "ollama"],
        _ => &[],
    }
}

fn gib(n: f64) -> f64 {
    n / GIB_F64
}

pub(crate) fn strict_int(v: Option<&Value>) -> Option<i128> {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

pub(crate) fn value_as_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

fn value_as_i128_or_zero(v: Option<&Value>) -> i128 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .or_else(|| n.as_f64().map(|f| f as i128))
            .unwrap_or(0),
        _ => 0,
    }
}

fn gpu_index_str(gpu: &Value) -> String {
    match gpu.get("index") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => "0".to_string(),
    }
}

fn sanitize_name(raw: &str) -> String {
    let source = if raw.is_empty() { "model" } else { raw }.trim();
    let mut out = String::with_capacity(source.len());
    for ch in source.chars() {
        if ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    let chosen = if trimmed.is_empty() { "model" } else { trimmed };
    chosen.chars().take(64).collect()
}

pub(crate) fn pick_gpu(hardware: &Value) -> Option<&Value> {
    let gpus = hardware.get("gpus").and_then(Value::as_array)?;
    let mut best: Option<(&Value, f64)> = None;
    for gpu in gpus {
        let free = value_as_f64(gpu.get("vram_free_bytes")).unwrap_or(0.0);
        match best {
            None => best = Some((gpu, free)),
            Some((_, best_free)) if free > best_free => best = Some((gpu, free)),
            _ => {}
        }
    }
    best.map(|(g, _)| g)
}

pub(crate) fn tier(weight_bytes: f64, vram_total: f64) -> Option<&'static str> {
    let need = weight_bytes * WEIGHT_OVERHEAD;
    if need <= vram_total * 0.70 {
        Some("comfortable")
    } else if need <= vram_total * 0.92 {
        Some("tight")
    } else if need <= vram_total * 1.00 {
        Some("extreme")
    } else {
        None
    }
}

fn ctx_cap(model_ctx: Option<&Value>, cap: i64) -> i64 {
    if let Some(v) = strict_int(model_ctx) {
        if v > 0 {
            return (v.min(i128::from(cap))) as i64;
        }
    }
    cap
}

pub(crate) fn weight_offload_gib(weight_bytes: i128, free_vram: i128, hardware: &Value) -> i128 {
    let Some(available_ram) = strict_int(hardware.get("ram_available_bytes")) else {
        return 0;
    };
    if available_ram <= 0 {
        return 0;
    }
    let needed_f = ((weight_bytes as f64) * WEIGHT_OVERHEAD - (free_vram as f64) * 0.90) / GIB_F64;
    let needed = (needed_f.ceil() as i128).max(0);
    needed.min(available_ram / GIB_I128)
}

fn u128_to_json(v: u128) -> Value {
    if let Ok(u) = u64::try_from(v) {
        Value::from(u)
    } else {
        Value::String(v.to_string())
    }
}

fn i128_to_json(v: i128) -> Value {
    if let Ok(i) = i64::try_from(v) {
        Value::from(i)
    } else if let Ok(u) = u64::try_from(v) {
        Value::from(u)
    } else {
        Value::String(v.to_string())
    }
}

fn plan_hf_engine(insp: &Value, gpu: &Value, hardware: &Value, port: i64, engine: &str) -> Value {
    let weight = value_as_i128_or_zero(insp.get("weight_bytes"));
    let total = value_as_i128_or_zero(gpu.get("vram_total_bytes"));
    let free = match gpu.get("vram_free_bytes") {
        None | Some(Value::Null) => total,
        other => value_as_i128_or_zero(other),
    };
    let estimated_tier = if weight != 0 {
        tier(weight as f64, (total.min(free)) as f64)
    } else {
        Some("comfortable")
    };
    let resolved_tier = estimated_tier.unwrap_or("extreme");
    let served_raw = insp
        .get("served_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("model");
    let name = sanitize_name(served_raw);
    let model_path = insp.get("path").and_then(Value::as_str).unwrap_or("");
    let port_str = port.to_string();

    let (mut argv, mut degrade): (Vec<String>, Vec<Value>) = if engine == "vllm" {
        (
            vec![
                "vllm".into(),
                "serve".into(),
                model_path.into(),
                "--served-model-name".into(),
                name.clone(),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port_str,
                "--gpu-memory-utilization".into(),
                "0.90".into(),
                "--max-model-len".into(),
                "auto".into(),
            ],
            vec![
                json!({"note": "OOM 降级：关闭 CUDA graph", "append": ["--enforce-eager"]}),
                json!({"note": "OOM 降级：量化 KV cache", "append": ["--kv-cache-dtype", "fp8"]}),
            ],
        )
    } else {
        (
            vec![
                "python".into(),
                "-m".into(),
                "sglang.launch_server".into(),
                "--model-path".into(),
                model_path.into(),
                "--served-model-name".into(),
                name.clone(),
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port_str,
            ],
            vec![
                json!({"note": "OOM 降级：关闭 CUDA graph", "append": ["--disable-cuda-graph"]}),
                json!({"note": "OOM 降级：量化 KV cache", "append": ["--kv-cache-dtype", "fp8_e4m3"]}),
            ],
        )
    };

    let mut notes: Vec<String> = Vec::new();
    if estimated_tier.is_none() {
        notes.push("估算显存偏紧：尝试实际加载，由引擎报告内存分配结果".to_string());
        let offload = weight_offload_gib(weight, free, hardware);
        if offload > 0 {
            argv.push("--cpu-offload-gb".to_string());
            argv.push(offload.to_string());
            notes.push(format!(
                "按可用 RAM 估算，将最多 {offload} GiB 权重卸载到 CPU；速度取决于互连"
            ));
        }
    }
    if (free as f64) < (total as f64) * 0.9 {
        notes.push(format!(
            "该 GPU 已被占用一部分显存：当前可用 {:.1} / {:.1} GiB",
            gib(free as f64),
            gib(total as f64),
        ));
    }
    degrade.push(json!({
        "note": "实际加载仍 OOM：请更换量化、卸载或分片配置",
        "terminal": true,
    }));

    json!({
        "ok": true,
        "tier": resolved_tier,
        "argv": argv,
        "env": {"CUDA_VISIBLE_DEVICES": gpu_index_str(gpu)},
        "served_name": name,
        "notes": notes,
        "degrade": degrade,
        "setup_steps": [],
    })
}

fn plan_llamacpp(insp: &Value, gpu: Option<&Value>, hardware: &Value, port: i64) -> Value {
    let weight = value_as_i128_or_zero(insp.get("weight_bytes"));
    let served_raw = insp
        .get("served_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("model");
    let name = sanitize_name(served_raw);
    let model_path = insp.get("path").and_then(Value::as_str).unwrap_or("");
    let port_str = port.to_string();

    let mut notes: Vec<String> = Vec::new();
    let mut degrade: Vec<Value> = Vec::new();
    let (resolved_tier, argv, env): (&str, Vec<String>, Map<String, Value>) = if let Some(gpu) = gpu
    {
        let total = value_as_i128_or_zero(gpu.get("vram_total_bytes"));
        let free = match gpu.get("vram_free_bytes") {
            None | Some(Value::Null) => total,
            other => value_as_i128_or_zero(other),
        };
        let t = if weight != 0 {
            tier(weight as f64, (total.min(free)) as f64).unwrap_or("extreme")
        } else {
            "comfortable"
        };
        let cap = if t == "comfortable" || t == "tight" {
            8192
        } else {
            4096
        };
        let ctx = ctx_cap(insp.get("max_context"), cap);
        let mut argv = vec![
            "llama-server".into(),
            "-m".into(),
            model_path.into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port_str,
            "--alias".into(),
            name.clone(),
            "-ngl".into(),
            "999".into(),
            "-fa".into(),
            "on".into(),
            "-c".into(),
            ctx.to_string(),
        ];
        let mut env = Map::new();
        env.insert(
            "CUDA_VISIBLE_DEVICES".to_string(),
            Value::String(gpu_index_str(gpu)),
        );
        if t == "tight" || t == "extreme" {
            argv.extend([
                "--cache-type-k".into(),
                "q8_0".into(),
                "--cache-type-v".into(),
                "q8_0".into(),
            ]);
            notes.push(format!("显存偏紧：KV cache 量化 q8_0，上下文 {ctx}"));
        }
        if t == "extreme" {
            notes.push("显存极限：若启动失败会自动把部分层卸载到内存".to_string());
            degrade.push(json!({
                "note": "OOM 降级：上下文降到 2048",
                "replace": {"-c": "2048"},
            }));
            degrade.push(json!({
                "note": "OOM 降级：一半层卸载到内存（速度会明显下降）",
                "replace": {"-ngl": "20"},
            }));
        }
        degrade.push(json!({
            "note": "仍 OOM：请选更小的量化（如 Q4_K_M → IQ4_XS）",
            "terminal": true,
        }));
        (t, argv, env)
    } else {
        let cpu_raw = value_as_i128_or_zero(hardware.get("cpu_count"));
        let threads = cpu_raw.max(1);
        let ctx = ctx_cap(insp.get("max_context"), 4096);
        let argv = vec![
            "llama-server".into(),
            "-m".into(),
            model_path.into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port_str,
            "--alias".into(),
            name.clone(),
            "-ngl".into(),
            "0".into(),
            "--threads".into(),
            threads.to_string(),
            "-c".into(),
            ctx.to_string(),
        ];
        notes.push(format!(
            "纯 CPU 推理：线程 {threads}，上下文 {ctx}；生成速度较慢属预期"
        ));
        degrade.push(json!({
            "note": "内存不足降级：上下文降到 2048",
            "replace": {"-c": "2048"},
        }));
        ("cpu", argv, Map::new())
    };

    json!({
        "ok": true,
        "tier": resolved_tier,
        "argv": argv,
        "env": env,
        "served_name": name,
        "notes": notes,
        "degrade": degrade,
        "setup_steps": [],
    })
}

pub(crate) fn ollama_parallelism(
    insp: &Value,
    hardware: &Value,
    gpu: Option<&Value>,
    context: i64,
) -> Value {
    if let Some(explicit) = hardware
        .get("ollama_env")
        .and_then(|v| v.get("OLLAMA_NUM_PARALLEL"))
        .and_then(Value::as_str)
    {
        if !explicit.is_empty() {
            let valid_u64 = explicit.is_ascii()
                && explicit.bytes().all(|b| b.is_ascii_digit())
                && explicit.parse::<u64>().is_ok();
            let requested = if valid_u64 {
                explicit.parse::<u64>().unwrap_or(1)
            } else {
                1
            };
            return json!({
                "parallel_requests": requested.max(1),
                "source": "operator_override",
                "env_value": explicit,
            });
        }
    }

    let evidence = || {
        json!({
            "parallel_requests": 1,
            "source": "unknown_attention_layout",
        })
    };

    let arch = insp.get("architecture").and_then(Value::as_str);
    if !matches!(arch, Some("llama" | "qwen2" | "qwen3")) {
        return evidence();
    }
    let Some(dims) = insp.get("attention_dimensions").and_then(Value::as_object) else {
        return evidence();
    };
    let layers = strict_int(dims.get("block_count"));
    let heads = strict_int(dims.get("attention.head_count"));
    let kv_heads = match dims.get("attention.head_count_kv") {
        None | Some(Value::Null) => heads,
        other => strict_int(other),
    };
    let embedding = strict_int(dims.get("embedding_length"));

    let (Some(layers), Some(heads), Some(kv_heads), Some(embedding)) =
        (layers, heads, kv_heads, embedding)
    else {
        return evidence();
    };
    if layers <= 0 || heads <= 0 || kv_heads <= 0 || embedding <= 0 {
        return evidence();
    }
    if kv_heads > heads || embedding % heads != 0 {
        return evidence();
    }

    let default_width = embedding / heads;
    let key_width = match dims.get("attention.key_length") {
        None | Some(Value::Null) => Some(default_width),
        other => strict_int(other),
    };
    let value_width = match dims.get("attention.value_length") {
        None | Some(Value::Null) => Some(default_width),
        other => strict_int(other),
    };
    let (Some(key_width), Some(value_width)) = (key_width, value_width) else {
        return evidence();
    };
    if key_width <= 0 || value_width <= 0 || key_width % 32 != 0 || value_width % 32 != 0 {
        return evidence();
    }

    if context <= 0 {
        return evidence();
    }
    let blocks = match (key_width + value_width) / 32 {
        b if b > 0 => b as u128,
        _ => return evidence(),
    };
    let Some(kv_bytes_per_request) = (layers as u128)
        .checked_mul(kv_heads as u128)
        .and_then(|v| v.checked_mul(context as u128))
        .and_then(|v| v.checked_mul(blocks))
        .and_then(|v| v.checked_mul(34))
    else {
        return evidence();
    };
    if kv_bytes_per_request == 0 {
        return evidence();
    }

    let weight_bytes = strict_int(insp.get("weight_bytes"));
    let free_bytes = match gpu {
        Some(g) => strict_int(g.get("vram_free_bytes")),
        None => strict_int(hardware.get("ram_available_bytes")),
    };
    let (Some(weight_bytes), Some(free_bytes)) = (weight_bytes, free_bytes) else {
        return evidence();
    };
    if weight_bytes <= 0 || free_bytes <= 0 {
        return evidence();
    }

    let workspace_bytes = ((weight_bytes as f64) * WEIGHT_OVERHEAD).ceil() as i128;
    let avail_after = free_bytes - workspace_bytes;
    let parallel: u128 = if avail_after <= 0 {
        1
    } else {
        ((avail_after as u128) / kv_bytes_per_request).max(1)
    };

    json!({
        "parallel_requests": u128_to_json(parallel),
        "source": "dense_q8_0_resource_estimate",
        "kv_bytes_per_request": u128_to_json(kv_bytes_per_request),
        "available_bytes": i128_to_json(free_bytes),
        "weight_workspace_bytes": i128_to_json(workspace_bytes),
    })
}

fn plan_ollama(insp: &Value, gpu: Option<&Value>, hardware: &Value, port: i64) -> Value {
    let weight = value_as_i128_or_zero(insp.get("weight_bytes"));
    let served_raw = insp
        .get("served_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("model");
    let name = sanitize_name(served_raw).to_lowercase();
    let ctx = ctx_cap(
        insp.get("max_context"),
        if gpu.is_some() { 8192 } else { 4096 },
    );
    let parallelism = ollama_parallelism(insp, hardware, gpu, ctx);
    let parallel_requests = parallelism
        .get("parallel_requests")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let env_parallel = parallelism
        .get("env_value")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| parallel_requests.to_string());

    let mut env = Map::new();
    env.insert(
        "OLLAMA_HOST".into(),
        Value::String(format!("127.0.0.1:{port}")),
    );
    env.insert("OLLAMA_KV_CACHE_TYPE".into(), Value::String("q8_0".into()));
    env.insert("OLLAMA_FLASH_ATTENTION".into(), Value::String("1".into()));
    env.insert("OLLAMA_NUM_PARALLEL".into(), Value::String(env_parallel));
    env.insert(
        "OLLAMA_CONTEXT_LENGTH".into(),
        Value::String(ctx.to_string()),
    );
    if let Some(g) = gpu {
        env.insert(
            "CUDA_VISIBLE_DEVICES".into(),
            Value::String(gpu_index_str(g)),
        );
    }

    let mut notes = vec!["KV cache q8_0 + flash-attn：官方推荐的小显存组合".to_string()];
    if let Some(g) = gpu {
        let free = value_as_f64(g.get("vram_free_bytes")).unwrap_or(0.0);
        if weight != 0 && (weight as f64) * WEIGHT_OVERHEAD > free {
            notes.push(
                "模型大于剩余显存：Ollama 会自动把部分层卸载到内存，生成速度会明显下降".to_string(),
            );
        }
    }

    let mut degrade: Vec<Value> = Vec::new();
    let mut reduced_parallel = parallel_requests;
    while reduced_parallel > 1 {
        reduced_parallel = (reduced_parallel / 2).max(1);
        degrade.push(json!({
            "note": format!("OOM 降级：并行降到 {reduced_parallel}"),
            "env_replace": {"OLLAMA_NUM_PARALLEL": reduced_parallel.to_string()},
        }));
    }
    let lower_ctx = ctx.min(4096);
    degrade.push(json!({
        "note": format!("OOM 降级：上下文降到 {lower_ctx}"),
        "env_replace": {"OLLAMA_CONTEXT_LENGTH": lower_ctx.to_string()},
    }));
    degrade.push(json!({
        "note": "仍 OOM：请选更小的量化版本",
        "terminal": true,
    }));

    let model_path = insp.get("path").and_then(Value::as_str).unwrap_or("");
    let modelfile = format!("FROM {model_path}\n");

    json!({
        "ok": true,
        "tier": if gpu.is_some() { "comfortable" } else { "cpu" },
        "parallelism": parallelism,
        "argv": ["ollama", "serve"],
        "env": env,
        "served_name": name,
        "notes": notes,
        "degrade": degrade,
        "setup_steps": [
            {"kind": "write_file", "name": "modelfile", "content": modelfile},
            {"kind": "run", "argv": ["ollama", "create", name, "-f", "{modelfile}"], "timeout": 600},
        ],
    })
}

pub fn plan_launch(inspection: &Value, hardware: &Value, engine: Option<&str>, port: i64) -> Value {
    let fmt = inspection.get("format").and_then(Value::as_str);
    if !matches!(fmt, Some("hf" | "gguf")) {
        let err = inspection
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("无法识别的模型格式");
        return json!({"ok": false, "error": err});
    }
    let fmt = fmt.unwrap();
    let gpu = pick_gpu(hardware);
    let order = engine_order(fmt, gpu.is_some());
    if order.is_empty() {
        return json!({
            "ok": false,
            "error": "未检测到 NVIDIA GPU，HF 格式模型无法在本机直接推理。建议下载该模型的 GGUF 量化版（Q4_K_M 起），或在有 GPU 的机器上部署后通过 API 接入。",
        });
    }

    let chosen = if let Some(eng) = engine.filter(|s| !s.is_empty()) {
        let Some(spec) = find_engine_spec(eng) else {
            return json!({"ok": false, "error": format!("未知引擎: {eng}")});
        };
        if !order.contains(&eng) {
            let compat = if fmt == "hf" {
                "vLLM / SGLang"
            } else {
                "llama.cpp / Ollama"
            };
            return json!({
                "ok": false,
                "error": format!("引擎 {} 不支持 {} 格式模型；该格式可用: {}", spec.display, fmt, compat),
            });
        }
        eng
    } else {
        order[0]
    };

    let spec = find_engine_spec(chosen).expect("chosen engine exists in ENGINE_SPEC_LIST");
    if spec.needs_nvidia && gpu.is_none() {
        return json!({"ok": false, "error": format!("{} 需要 NVIDIA GPU", spec.display)});
    }

    let mut plan = match chosen {
        "vllm" => plan_hf_engine(
            inspection,
            gpu.expect("gpu checked"),
            hardware,
            port,
            "vllm",
        ),
        "sglang" => plan_hf_engine(
            inspection,
            gpu.expect("gpu checked"),
            hardware,
            port,
            "sglang",
        ),
        "llamacpp" => plan_llamacpp(inspection, gpu, hardware, port),
        _ => plan_ollama(inspection, gpu, hardware, port),
    };

    if !plan.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return plan;
    }

    let alternatives: Vec<&str> = order.iter().copied().filter(|&e| e != chosen).collect();
    if let Some(obj) = plan.as_object_mut() {
        obj.insert("engine".into(), Value::String(chosen.to_string()));
        obj.insert(
            "engine_display".into(),
            Value::String(spec.display.to_string()),
        );
        obj.insert(
            "install_kind".into(),
            Value::String(spec.install_kind.to_string()),
        );
        obj.insert("disk_need_bytes".into(), Value::from(spec.disk_need_bytes));
        obj.insert("port".into(), Value::from(port));
        obj.insert(
            "base_url".into(),
            Value::String(format!("http://127.0.0.1:{port}/v1")),
        );
        obj.insert("alternatives".into(), json!(alternatives));
        obj.insert("format".into(), Value::String(fmt.to_string()));
        obj.insert(
            "model_path".into(),
            inspection.get("path").cloned().unwrap_or(Value::Null),
        );

        if let Some(g) = gpu {
            let free = value_as_f64(g.get("vram_free_bytes")).unwrap_or(0.0);
            let total = value_as_f64(g.get("vram_total_bytes")).unwrap_or(0.0);
            if free < total * 0.9 {
                let g_name = g.get("name").and_then(Value::as_str).unwrap_or("?");
                let note = format!(
                    "GPU{}（{}）已被占用 {:.1}/{:.1} GiB，按剩余显存规划",
                    gpu_index_str(g),
                    g_name,
                    gib(total - free),
                    gib(total),
                );
                if let Some(notes) = obj.get_mut("notes").and_then(Value::as_array_mut) {
                    notes.insert(0, Value::String(note));
                }
            }
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(total_gib: u64, free_gib: u64, index: u64) -> Value {
        json!({
            "index": index,
            "name": "Test GPU",
            "vram_total_bytes": total_gib * GIB,
            "vram_free_bytes": free_gib * GIB,
        })
    }

    fn hw(gpus: Vec<Value>, ram_gib: u64, cpu: u64) -> Value {
        json!({
            "gpus": gpus,
            "ram_available_bytes": ram_gib * GIB,
            "cpu_count": cpu,
        })
    }

    #[test]
    fn vllm_tiers_and_offload() {
        let insp = json!({
            "format": "hf",
            "path": "/models/Qwen3-8B",
            "served_name": "Qwen3-8B",
            "weight_bytes": 24 * GIB,
            "max_context": 40960,
        });
        let p = plan_launch(
            &insp,
            &hw(vec![gpu(24, 4, 0)], 64, 8),
            None,
            MANAGED_PORT_BASE,
        );
        assert_eq!(p["ok"], true);
        assert_eq!(p["engine"], "vllm");
        assert_eq!(p["tier"], "extreme");
        let argv = p["argv"].as_array().unwrap();
        let idx = argv.iter().position(|v| v == "--cpu-offload-gb").unwrap();
        assert_eq!(argv[idx + 1], "26");
    }

    #[test]
    fn ollama_parallelism_scales_and_respects_override() {
        let insp = json!({
            "format": "gguf",
            "path": "/models/q.gguf",
            "architecture": "qwen3",
            "served_name": "Qwen3-8B",
            "weight_bytes": 5 * GIB,
            "max_context": 40960,
            "attention_dimensions": {
                "block_count": 32,
                "embedding_length": 4096,
                "attention.head_count": 32,
                "attention.head_count_kv": 8,
            }
        });
        let p = plan_launch(
            &insp,
            &hw(vec![gpu(24, 24, 0)], 64, 8),
            Some("ollama"),
            18100,
        );
        let kv: u64 = 32 * 8 * 8192 * 8 * 34;
        let expected = (24 * GIB - 6 * GIB) / kv;
        assert_eq!(p["parallelism"]["kv_bytes_per_request"], kv);
        assert_eq!(p["env"]["OLLAMA_NUM_PARALLEL"], expected.to_string());

        let mut hw_over = hw(vec![gpu(24, 24, 0)], 64, 8);
        hw_over["ollama_env"] = json!({"OLLAMA_NUM_PARALLEL": "0"});
        let p2 = plan_launch(&insp, &hw_over, Some("ollama"), 18100);
        assert_eq!(p2["env"]["OLLAMA_NUM_PARALLEL"], "0");
        assert_eq!(p2["parallelism"]["parallel_requests"], 1);
        assert_eq!(p2["parallelism"]["source"], "operator_override");
    }

    #[test]
    fn ollama_strict_int_rejects_bool_and_float() {
        let insp = json!({
            "format": "gguf",
            "path": "/models/q.gguf",
            "architecture": "qwen3",
            "weight_bytes": 5 * GIB,
            "attention_dimensions": {
                "block_count": true,
                "embedding_length": 4096,
                "attention.head_count": 32,
                "attention.head_count_kv": 8,
            }
        });
        let p = ollama_parallelism(&insp, &hw(vec![gpu(24, 24, 0)], 64, 8), None, 4096);
        assert_eq!(p["source"], "unknown_attention_layout");
        assert_eq!(p["parallel_requests"], 1);
    }
}
