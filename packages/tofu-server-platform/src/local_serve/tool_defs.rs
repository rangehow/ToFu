#![forbid(unsafe_code)]
//! Pure-Rust LLM tool schema definitions (`lib/local_serve/tool_defs.py`).

use serde_json::{json, Value};

pub fn tool_defs_payload() -> Value {
    let tools = json!([
        {
            "type": "function",
            "function": {
                "name": "local_serve_recommend",
                "description": concat!(
                    "Probe this machine's GPU/RAM/disk and rank a curated catalog ",
                    "of open-weight models (Qwen3, DeepSeek-R1-Distill, Llama, ",
                    "Gemma…) against it: each candidate comes with the best variant ",
                    "(BF16 for vLLM / Q4_K_M GGUF for llama.cpp), the fit tier ",
                    "(comfortable/tight/extreme/cpu), and the exact download ",
                    "command. When the hardware cannot comfortably run a capable ",
                    "model, the response includes a cheap cloud API alternative ",
                    "(DeepSeek V4 Flash) instead — offer it honestly rather than ",
                    "pushing a hopeless local install. Read-only. Use this FIRST ",
                    "whenever the user wants a local model but has not picked one ",
                    "yet; once they choose, guide the download, then ",
                    "local_serve_prepare + local_serve_deploy."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "purpose": {
                            "type": "string",
                            "enum": ["chat", "coding", "reasoning", "vision", "multilingual"],
                            "description": concat!(
                                "Optional use-case filter. Omit for a general ",
                                "ranking across all categories."
                            )
                        }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_prepare",
                "description": concat!(
                    "Inspect a local model path (HuggingFace directory or .gguf ",
                    "file), probe this machine's GPU/RAM/disk, and return the ",
                    "recommended engine with exact launch parameters, resource tier, ",
                    "and the OOM degradation ladder. Read-only — run this FIRST and ",
                    "relay the plan to the user before any deployment. Fails with a ",
                    "structured error when the path is missing or not a recognised ",
                    "model (never guess: ask the user for the real path)."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "model_path": {
                            "type": "string",
                            "description": concat!(
                                "Absolute path to the model on THIS machine: a ",
                                "directory containing config.json (HF/transformers ",
                                "layout) or a single .gguf file."
                            )
                        },
                        "engine": {
                            "type": "string",
                            "enum": ["vllm", "sglang", "ollama", "llamacpp"],
                            "description": concat!(
                                "Optional engine override. Omit to let the planner ",
                                "pick the most stable engine for the detected model ",
                                "and hardware."
                            )
                        }
                    },
                    "required": ["model_path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_deploy",
                "description": concat!(
                    "Deploy a local model as a managed server: install the selected ",
                    "engine into an isolated venv (bounded disk budget), launch it ",
                    "on 127.0.0.1 in the managed port band, wait for readiness ",
                    "(retrying with degraded parameters on OOM), and register the ",
                    "endpoint as a selectable model provider. REQUIRES human ",
                    "approval. Returns immediately after the plan is approved — the ",
                    "deployment proceeds in the background; poll local_serve_status ",
                    "with the returned instance_id until status is 'running' or ",
                    "'failed'. Always run local_serve_prepare first and only call ",
                    "this after the user agrees to the plan."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "model_path": {
                            "type": "string",
                            "description": "Same path passed to local_serve_prepare."
                        },
                        "engine": {
                            "type": "string",
                            "enum": ["vllm", "sglang", "ollama", "llamacpp"],
                            "description": "Optional engine override (same as prepare)."
                        }
                    },
                    "required": ["model_path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_status",
                "description": concat!(
                    "Report one managed deployment: phase (planned/installing/",
                    "starting/running/stopped/failed), live pid + /models probe, ",
                    "last error, and a log tail. Use it to poll after ",
                    "local_serve_deploy (deployments can take minutes — model load ",
                    "and first-run engine downloads are slow) and to diagnose a ",
                    "failed start. On 'failed' the response carries a structured ",
                    "diagnosis {kind, summary, suggestions, retryable} — relay the ",
                    "summary and suggestions, then act: retryable=true means ",
                    "re-calling local_serve_deploy is worthwhile (possibly after ",
                    "the user frees VRAM/disk); retryable=false means the model, ",
                    "engine, or driver must change first — offer to pick a smaller ",
                    "model via local_serve_recommend or the cloud alternative."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "instance_id": {
                            "type": "string",
                            "description": "Deployment id returned by local_serve_deploy."
                        }
                    },
                    "required": ["instance_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_list",
                "description": concat!(
                    "List every known managed local deployment with its engine, ",
                    "model path, status, endpoint, and last error. Read-only."
                ),
                "parameters": {"type": "object", "properties": {}}
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_stop",
                "description": concat!(
                    "Stop a running managed deployment (SIGTERM to the server ",
                    "process group). The deployment stays registered as stopped and ",
                    "can be started again with local_serve_deploy. Stopping frees ",
                    "GPU/RAM but any conversation using the model loses it."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "instance_id": {
                            "type": "string",
                            "description": "Deployment id from local_serve_list/status."
                        }
                    },
                    "required": ["instance_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "local_serve_remove",
                "description": concat!(
                    "Remove a managed deployment entirely: stop the server, ",
                    "unregister its provider (the model disappears from the model ",
                    "picker), and delete the ledger row. REQUIRES human approval. ",
                    "The engine venv and the user's model files are NOT deleted."
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "instance_id": {
                            "type": "string",
                            "description": "Deployment id from local_serve_list/status."
                        }
                    },
                    "required": ["instance_id"]
                }
            }
        }
    ]);
    let names = json!([
        "local_serve_recommend",
        "local_serve_prepare",
        "local_serve_deploy",
        "local_serve_status",
        "local_serve_list",
        "local_serve_stop",
        "local_serve_remove",
    ]);
    json!({"tools": tools, "names": names})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_seven_schemas_and_matching_names() {
        let payload = tool_defs_payload();
        let tools = payload["tools"].as_array().unwrap();
        let names = payload["names"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        assert_eq!(names.len(), 7);
        for (tool, name) in tools.iter().zip(names.iter()) {
            assert_eq!(tool["function"]["name"], *name);
        }
    }
}
