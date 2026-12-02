#![forbid(unsafe_code)]
//! Pure-Rust failure diagnosis and shared OOM signatures (`lib/local_serve/_diagnose.py`).

use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub const OOM_PATTERN_STRINGS: &[&str] = &[
    r"CUDA out of memory",
    r"OutOfMemoryError",
    r"insufficient (?:GPU )?memory",
    r"failed to allocate.*(?:kv|buffer|vram)",
    r"no available memory for the block pools",
    r"llama_kv_cache_init.*failed",
    r"ggml_backend_alloc_ctx_tensors_from_buft failed",
];

fn compile_ci(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|p| Regex::new(&format!("(?i){p}")).expect("static regex must compile"))
        .collect()
}

fn oom_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_ci(OOM_PATTERN_STRINGS))
}

fn cuda_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_ci(&[
            r"libcuda\.so",
            r"cuInit",
            r"no CUDA-capable device",
            r"CUDA driver version",
            r"CUDA error",
            r"found no NVIDIA driver",
            r"compute capability .+ is not compatible",
            r"The detected CUDA version",
            r"was compiled with CUDA",
        ])
    })
}

fn arch_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_ci(&[
            r"is not supported",
            r"does not support",
            r"unsupported model",
            r"Unrecognized configuration",
            r"architectures .+ not",
            r"Failed to (?:load|create) (?:the )?model",
        ])
    })
}

fn disk_full_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_ci(&[r"No space left on device"]))
}

fn port_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_ci(&[r"Address already in use", r"attempting to bind"]))
}

fn network_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_ci(&[
            r"timed? ?out",
            r"Connection (?:refused|reset|aborted)",
            r"Failed to fetch",
            r"Temporary failure in name resolution",
            r"Network is unreachable",
            r"SSLError",
            r"Could not resolve",
        ])
    })
}

fn any_match(patterns: &[Regex], text: &str) -> bool {
    !text.is_empty() && patterns.iter().any(|re| re.is_match(text))
}

pub(crate) fn matches_oom(text: &str) -> bool {
    any_match(oom_regexes(), text)
}

fn value_to_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

fn diag(kind: &str, summary: impl Into<String>, suggestions: &[&str], retryable: bool) -> Value {
    json!({
        "kind": kind,
        "summary": summary.into(),
        "suggestions": suggestions,
        "retryable": retryable,
    })
}

pub fn diagnose_failure(record: Option<&Value>, log_tail: Option<&Value>) -> Value {
    let rec_obj = record.and_then(Value::as_object);
    let err = value_to_str(rec_obj.and_then(|o| o.get("last_error")));
    let tail = value_to_str(log_tail);
    let engine = value_to_str(rec_obj.and_then(|o| o.get("engine")));

    // ── install stage ────────────────────────────────────────────────
    if err.contains("No space left on device") || any_match(disk_full_regexes(), &tail) {
        return diag(
            "disk_full",
            "磁盘已写满，安装或模型加载中断",
            &["清理数据盘（模型权重与引擎环境都很占空间）后重新部署"],
            true,
        );
    }
    if err.contains("无法准备 uv") {
        return diag(
            "installer_missing",
            "缺少 uv 安装器且自动引导失败",
            &["手动安装 uv（https://docs.astral.sh/uv/）后重新部署"],
            true,
        );
    }
    if err.contains("预编译包") || err.contains("解包后未找到") {
        return diag(
            "platform",
            format!("当前平台没有可用的 {engine} 预编译包"),
            &[
                "手动安装该引擎后通过「接入已有端点」使用",
                "或改选 llama.cpp / Ollama 路线（GGUF 模型）",
            ],
            false,
        );
    }
    if err.contains("无法查询 llama.cpp 发布信息") {
        return diag(
            "network",
            "无法访问 GitHub 查询 llama.cpp 发布信息",
            &[
                "在 设置→网络 配置可用代理后重新部署",
                "或改用 Ollama（安装源不同）",
            ],
            true,
        );
    }
    if (err.contains("安装失败") || err.contains("创建隔离环境失败"))
        && any_match(network_regexes(), &err)
    {
        return diag(
            "network",
            "引擎安装包下载失败（网络问题）",
            &["在 设置→网络 配置可用代理，或为 uv 配置镜像源后重新部署"],
            true,
        );
    }

    // ── run stage ────────────────────────────────────────────────────
    if matches_oom(&tail) || err.contains("显存不足") {
        return diag(
            "oom_exhausted",
            "显存不足，且自动降级链已用尽",
            &[
                "关闭其它占用显存的程序后直接重新部署（重试零成本）",
                "换更小的量化版本（如 Q4_K_M → IQ4_XS）或 GGUF 模型",
                "换参数更小的模型（让 Agent 重新推荐）",
                "硬件确实不够时改用 DeepSeek V4 Flash 等低价 API",
            ],
            true,
        );
    }
    if any_match(cuda_regexes(), &tail) || any_match(cuda_regexes(), &err) {
        return diag(
            "cuda_driver",
            "NVIDIA 驱动 / CUDA 运行时异常",
            &[
                "运行 nvidia-smi 确认驱动可见显卡；不可见则安装或更新驱动",
                "驱动过旧时升级到引擎要求的最低版本后重新部署",
                "无法解决时改走 llama.cpp CPU 路线（GGUF 模型）",
            ],
            false,
        );
    }
    if any_match(arch_regexes(), &tail) {
        let label = if engine.is_empty() {
            "当前引擎"
        } else {
            &engine
        };
        return diag(
            "arch_unsupported",
            format!("{label} 不支持该模型架构"),
            &[
                "换引擎重新部署（vLLM ↔ SGLang 支持面不同）",
                "或改用该模型的 GGUF 量化版走 llama.cpp / Ollama",
            ],
            false,
        );
    }
    if any_match(port_regexes(), &tail) {
        return diag(
            "port_conflict",
            "托管端口被其它进程占用",
            &[
                "用 local_serve_list 检查是否有残留实例并停止",
                "若不是托管实例占用，找到占用进程关闭后重新部署",
            ],
            true,
        );
    }
    if err.starts_with("初始化命令失败") {
        return diag(
            "ollama_setup",
            "Ollama 模型导入（ollama create）失败",
            &[
                "GGUF 文件可能损坏或不完整，重新下载后部署",
                "或改用 llama.cpp 直接加载该 GGUF（无需导入）",
            ],
            false,
        );
    }
    if err.contains("等待就绪超时") {
        return diag(
            "start_timeout",
            "服务在就绪超时内没有起来（常见于大模型 + 慢磁盘）",
            &[
                "调大 TOFU_LOCAL_SERVE_READY_TIMEOUT_SEC 后重新部署",
                "反复超时时把日志尾部贴给 Agent 进一步分析",
            ],
            true,
        );
    }
    if err.contains("Tofu 服务重启导致部署中断") {
        return diag(
            "interrupted",
            "部署被 Tofu 服务重启打断，并非模型或硬件问题",
            &["直接重新调用 local_serve_deploy 即可"],
            true,
        );
    }
    diag(
        "unknown",
        "启动失败，未匹配到已知模式",
        &[
            "把完整日志尾部转述给用户，由 Agent 结合日志进一步分析",
            "确认模型文件完整（下载中断的权重常表现为奇怪报错）",
        ],
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_known_kinds_and_null_inputs() {
        let cases = [
            (
                "",
                "torch.cuda.OutOfMemoryError: CUDA out of memory",
                "oom_exhausted",
                true,
            ),
            (
                "",
                "OSError: libcuda.so.1: cannot open",
                "cuda_driver",
                false,
            ),
            (
                "",
                "ValueError: The model architecture qwen99 is not supported",
                "arch_unsupported",
                false,
            ),
            ("No space left on device", "", "disk_full", true),
            ("", "OSError: Address already in use", "port_conflict", true),
            (
                "创建隔离环境失败：Connection timed out",
                "",
                "network",
                true,
            ),
            ("等待就绪超时", "", "start_timeout", true),
            ("Tofu 服务重启导致部署中断", "", "interrupted", true),
            ("unrecognized", "garbage", "unknown", false),
        ];
        for (err, tail, kind, retryable) in cases {
            let rec = json!({"last_error": err, "engine": "vllm"});
            let d = diagnose_failure(Some(&rec), Some(&Value::String(tail.to_string())));
            assert_eq!(d["kind"], kind);
            assert_eq!(d["retryable"], retryable);
        }
        let d_null = diagnose_failure(None, None);
        assert_eq!(d_null["kind"], "unknown");
    }
}
