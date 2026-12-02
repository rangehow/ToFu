#![forbid(unsafe_code)]
//! Pure-Rust model-path inspection (HF dir + binary GGUF v2/v3) and GPU CSV probing
//! (`lib/local_serve/_probe.py`).

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const GGUF_ATTENTION_FIELDS: &[&str] = &[
    "block_count",
    "embedding_length",
    "attention.head_count",
    "attention.head_count_kv",
    "attention.key_length",
    "attention.value_length",
];

fn gguf_scalar_size(vtype: u32) -> Option<u64> {
    match vtype {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

fn gguf_file_type_label(ft: u64) -> Option<&'static str> {
    match ft {
        0 => Some("F32"),
        1 => Some("F16"),
        2 => Some("Q4_0"),
        3 => Some("Q4_1"),
        7 => Some("Q8_0"),
        10 => Some("Q2_K"),
        11 => Some("Q3_K_S"),
        12 => Some("Q3_K_M"),
        13 => Some("Q3_K_L"),
        14 => Some("Q4_K_S"),
        15 => Some("Q4_K_M"),
        16 => Some("Q5_K_S"),
        17 => Some("Q5_K_M"),
        18 => Some("Q6_K"),
        19 => Some("IQ2_XXS"),
        20 => Some("IQ2_XS"),
        21 => Some("Q2_K_S"),
        22 => Some("IQ3_XS"),
        23 => Some("IQ3_XXS"),
        24 => Some("IQ1_S"),
        25 => Some("IQ4_NL"),
        26 => Some("IQ3_S"),
        27 => Some("IQ3_M"),
        28 => Some("IQ2_S"),
        29 => Some("IQ2_M"),
        30 => Some("IQ4_XS"),
        31 => Some("IQ1_M"),
        32 => Some("BF16"),
        38 => Some("MXFP4"),
        _ => None,
    }
}

// ─────────────────────────── HF directory ───────────────────────────

fn dtype_size(dtype: &str) -> u64 {
    match dtype.to_ascii_lowercase().as_str() {
        "float16" | "fp16" | "bfloat16" | "bf16" | "float16_e5m10" => 2,
        "float64" | "fp64" | "double" => 8,
        "float8_e4m3fn" | "float8_e5m2" | "fp8" => 1,
        _ => 4,
    }
}

fn parse_total_size(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|&f| f > 0.0 && f.is_finite())
                    .map(|f| f as u64)
            }),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn hf_weight_bytes(dir: &Path) -> (u64, &'static str) {
    let index_path = dir.join("model.safetensors.index.json");
    if let Ok(raw) = fs::read_to_string(&index_path) {
        if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
            if let Some(total) = parsed
                .get("metadata")
                .and_then(|m| m.get("total_size"))
                .and_then(parse_total_size)
            {
                if total > 0 {
                    return (total, "safetensors-index");
                }
            }
        }
    }
    let mut total: u64 = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.ends_with(".safetensors")
                || name_str.ends_with(".bin")
                || name_str.ends_with(".pt")
                || name_str.ends_with(".pth")
            {
                if let Ok(meta) = fs::metadata(entry.path()) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    (total, "shard-files")
}

fn json_truthy_string(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Bool(false)) => None,
        Some(Value::Bool(true)) => Some("True".to_string()),
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) => None,
        Some(Value::Array(a)) if a.is_empty() => None,
        Some(Value::Object(o)) if o.is_empty() => None,
        Some(other) => Some(other.to_string()),
    }
}

fn basename_norm(path: &str) -> String {
    let stripped = path.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return String::new();
    }
    Path::new(stripped)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

fn inspect_hf_dir(path: &str) -> Value {
    let dir = Path::new(path);
    let cfg_path = dir.join("config.json");
    if !cfg_path.is_file() {
        return json!({
            "format": "unknown",
            "path": path,
            "error": "目录中没有 config.json（既不是 HF 模型目录，也不是 .gguf 文件）",
        });
    }
    let raw = match fs::read_to_string(&cfg_path) {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "format": "unknown",
                "path": path,
                "error": format!("config.json 解析失败: {e}"),
            });
        }
    };
    let cfg_val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "format": "unknown",
                "path": path,
                "error": format!("config.json 解析失败: {e}"),
            });
        }
    };
    let Some(cfg) = cfg_val.as_object() else {
        return json!({
            "format": "unknown",
            "path": path,
            "error": "config.json 不是 JSON 对象",
        });
    };
    let text = cfg.get("text_config").and_then(Value::as_object);

    let field = |names: &[&str]| -> Value {
        for &n in names {
            if let Some(v) = cfg.get(n) {
                if !v.is_null() {
                    return v.clone();
                }
            }
            if let Some(t) = text {
                if let Some(v) = t.get(n) {
                    if !v.is_null() {
                        return v.clone();
                    }
                }
            }
        }
        Value::Null
    };

    let arch = cfg
        .get("architectures")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Null);

    let dtype_raw = match field(&["torch_dtype", "dtype"]) {
        Value::Null => String::new(),
        Value::String(s) => s.to_lowercase(),
        other => other.to_string().to_lowercase(),
    };
    let (weight_bytes, weight_src) = hf_weight_bytes(dir);
    let quant = cfg
        .get("quantization_config")
        .and_then(Value::as_object)
        .map(|qc| {
            json_truthy_string(qc.get("quant_method"))
                .or_else(|| json_truthy_string(qc.get("fmt")))
                .unwrap_or_else(|| "quantized".to_string())
        });

    let mut out = Map::new();
    out.insert("format".into(), Value::String("hf".into()));
    out.insert("path".into(), Value::String(path.to_string()));
    out.insert("architecture".into(), arch);
    out.insert("model_type".into(), field(&["model_type"]));
    out.insert(
        "max_context".into(),
        field(&["max_position_embeddings", "max_sequence_length"]),
    );
    out.insert("hidden_size".into(), field(&["hidden_size"]));
    out.insert("num_hidden_layers".into(), field(&["num_hidden_layers"]));
    out.insert(
        "dtype".into(),
        if dtype_raw.is_empty() {
            Value::Null
        } else {
            Value::String(dtype_raw.clone())
        },
    );
    out.insert(
        "quantization".into(),
        quant.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert(
        "weight_bytes".into(),
        if weight_bytes > 0 {
            Value::from(weight_bytes)
        } else {
            Value::Null
        },
    );
    out.insert("weight_source".into(), Value::String(weight_src.into()));
    out.insert("served_name".into(), Value::String(basename_norm(path)));

    let dsz = dtype_size(&dtype_raw);
    if weight_bytes > 0 && dsz > 0 {
        out.insert(
            "param_count_estimate".into(),
            Value::from(weight_bytes / dsz),
        );
    }
    if weight_bytes == 0 {
        out.insert(
            "error".into(),
            Value::String("未找到权重文件（*.safetensors / *.bin），目录可能不完整".into()),
        );
    }
    Value::Object(out)
}

// ─────────────────────────── GGUF binary header ───────────────────────────

struct GgufReader {
    reader: BufReader<File>,
    pos: u64,
    file_end: u64,
}

impl GgufReader {
    fn open(path: &str) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let file_end = file.metadata().map_err(|e| e.to_string())?.len();
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, file),
            pos: 0,
            file_end,
        })
    }

    fn require_bytes(&self, count: u128) -> Result<(), String> {
        let remaining = u128::from(self.file_end.saturating_sub(self.pos));
        if count > remaining {
            return Err("unexpected EOF".to_string());
        }
        Ok(())
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.require_bytes(buf.len() as u128)?;
        self.reader
            .read_exact(buf)
            .map_err(|_| "unexpected EOF".to_string())?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn skip_bytes(&mut self, count: u128) -> Result<(), String> {
        self.require_bytes(count)?;
        if count == 0 {
            return Ok(());
        }
        let delta = i64::try_from(count).map_err(|_| "unexpected EOF".to_string())?;
        self.reader
            .seek_relative(delta)
            .map_err(|e| e.to_string())?;
        self.pos += count as u64;
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let mut b = [0u8; 1];
        self.read_exact_bytes(&mut b)?;
        Ok(b[0])
    }

    fn read_i8(&mut self) -> Result<i8, String> {
        Ok(self.read_u8()? as i8)
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read_exact_bytes(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_i16(&mut self) -> Result<i16, String> {
        let mut b = [0u8; 2];
        self.read_exact_bytes(&mut b)?;
        Ok(i16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut b = [0u8; 4];
        self.read_exact_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        let mut b = [0u8; 4];
        self.read_exact_bytes(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read_exact_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        let mut b = [0u8; 8];
        self.read_exact_bytes(&mut b)?;
        Ok(i64::from_le_bytes(b))
    }

    fn read_f32(&mut self) -> Result<f32, String> {
        let mut b = [0u8; 4];
        self.read_exact_bytes(&mut b)?;
        Ok(f32::from_le_bytes(b))
    }

    fn read_f64(&mut self) -> Result<f64, String> {
        let mut b = [0u8; 8];
        self.read_exact_bytes(&mut b)?;
        Ok(f64::from_le_bytes(b))
    }

    fn read_string(&mut self) -> Result<String, String> {
        let count = u128::from(self.read_u64()?);
        self.require_bytes(count)?;
        let len = usize::try_from(count).map_err(|_| "unexpected EOF".to_string())?;
        let mut buf = vec![0u8; len];
        self.read_exact_bytes(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn read_scalar(&mut self, vtype: u32) -> Result<Value, String> {
        match vtype {
            0 => Ok(Value::from(self.read_u8()?)),
            1 => Ok(Value::from(self.read_i8()?)),
            2 => Ok(Value::from(self.read_u16()?)),
            3 => Ok(Value::from(self.read_i16()?)),
            4 => Ok(Value::from(self.read_u32()?)),
            5 => Ok(Value::from(self.read_i32()?)),
            6 => {
                let f = f64::from(self.read_f32()?);
                Ok(serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null))
            }
            7 => Ok(Value::Bool(self.read_u8()? != 0)),
            10 => Ok(Value::from(self.read_u64()?)),
            11 => Ok(Value::from(self.read_i64()?)),
            12 => {
                let f = self.read_f64()?;
                Ok(serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null))
            }
            _ => Err(format!("bad value type: {vtype}")),
        }
    }

    fn skip_value(&mut self, vtype: u32) -> Result<(), String> {
        let mut pending: Vec<(u32, u64)> = vec![(vtype, 1)];
        while let Some((value_type, remaining)) = pending.pop() {
            if value_type == 8 {
                let min_bytes = u128::from(remaining)
                    .checked_mul(8)
                    .ok_or_else(|| "unexpected EOF".to_string())?;
                self.require_bytes(min_bytes)?;
                for _ in 0..remaining {
                    let len = u128::from(self.read_u64()?);
                    self.skip_bytes(len)?;
                }
            } else if value_type == 9 {
                let min_bytes = u128::from(remaining)
                    .checked_mul(12)
                    .ok_or_else(|| "unexpected EOF".to_string())?;
                self.require_bytes(min_bytes)?;
                if remaining == 0 {
                    continue;
                }
                let element_type = self.read_u32()?;
                let count = self.read_u64()?;
                if gguf_scalar_size(element_type).is_none()
                    && element_type != 8
                    && element_type != 9
                {
                    return Err(format!("bad array elem type: {element_type}"));
                }
                if remaining > 1 {
                    pending.push((value_type, remaining - 1));
                }
                pending.push((element_type, count));
            } else {
                let Some(size) = gguf_scalar_size(value_type) else {
                    return Err(format!("bad value type: {value_type}"));
                };
                let total = u128::from(size)
                    .checked_mul(u128::from(remaining))
                    .ok_or_else(|| "unexpected EOF".to_string())?;
                self.skip_bytes(total)?;
            }
        }
        Ok(())
    }
}

fn is_wanted_gguf_key(key: &str) -> bool {
    if key == "general.architecture" || key == "general.file_type" {
        return true;
    }
    if key.ends_with(".context_length") {
        return true;
    }
    GGUF_ATTENTION_FIELDS.iter().any(|field| {
        key.len() > field.len()
            && key.ends_with(field)
            && key.as_bytes()[key.len() - field.len() - 1] == b'.'
    })
}

fn inspect_gguf(path: &str) -> Value {
    let parsed = (|| -> Result<(HashMap<String, Value>, u64), Value> {
        let mut r = GgufReader::open(path).map_err(|e| {
            json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
        })?;
        let mut magic = [0u8; 4];
        if r.read_exact_bytes(&mut magic).is_err() || &magic != b"GGUF" {
            return Err(json!({
                "format": "unknown",
                "path": path,
                "error": "文件不是 GGUF（magic 不匹配）",
            }));
        }
        let version = r.read_u32().map_err(|e| {
            json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
        })?;
        if version != 2 && version != 3 {
            return Err(json!({
                "format": "unknown",
                "path": path,
                "error": format!("不支持的 GGUF 版本: {version}"),
            }));
        }
        let _tensor_count = r.read_u64().map_err(|e| {
            json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
        })?;
        let kv_count = r.read_u64().map_err(|e| {
            json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
        })?;
        let min_kv_bytes = u128::from(kv_count)
            .checked_mul(13)
            .ok_or_else(|| json!({"format": "unknown", "path": path, "error": "GGUF 头解析失败: unexpected EOF"}))?;
        r.require_bytes(min_kv_bytes).map_err(|e| {
            json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
        })?;

        let mut meta: HashMap<String, Value> = HashMap::new();
        for _ in 0..kv_count {
            let key = r.read_string().map_err(|e| {
                json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
            })?;
            let vtype = r.read_u32().map_err(|e| {
                json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
            })?;
            if is_wanted_gguf_key(&key) {
                if vtype == 8 {
                    let s = r.read_string().map_err(|e| {
                        json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
                    })?;
                    meta.insert(key, Value::String(s));
                } else if gguf_scalar_size(vtype).is_some() {
                    let v = r.read_scalar(vtype).map_err(|e| {
                        json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
                    })?;
                    meta.insert(key, v);
                } else {
                    r.skip_value(vtype).map_err(|e| {
                        json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
                    })?;
                }
            } else {
                r.skip_value(vtype).map_err(|e| {
                    json!({"format": "unknown", "path": path, "error": format!("GGUF 头解析失败: {e}")})
                })?;
            }
        }
        Ok((meta, r.file_end))
    })();

    let (meta, file_size) = match parsed {
        Ok(res) => res,
        Err(err_val) => return err_val,
    };

    let arch_val = meta
        .get("general.architecture")
        .cloned()
        .unwrap_or(Value::Null);
    let arch_str = match &arch_val {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };

    let ctx = arch_str
        .as_ref()
        .and_then(|a| meta.get(&format!("{a}.context_length")).cloned())
        .unwrap_or(Value::Null);

    let attention_dimensions = if let Some(ref a) = arch_str {
        let mut dims = Map::new();
        for &field in GGUF_ATTENTION_FIELDS {
            dims.insert(
                field.to_string(),
                meta.get(&format!("{a}.{field}"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        Value::Object(dims)
    } else {
        json!({})
    };

    let quantization = match meta.get("general.file_type") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                if let Some(label) = gguf_file_type_label(u) {
                    Value::String(label.to_string())
                } else {
                    Value::String(format!("FT{u}"))
                }
            } else {
                Value::String(format!("FT{n}"))
            }
        }
        Some(Value::String(s)) => Value::String(format!("FT{s}")),
        Some(other) => Value::String(format!("FT{other}")),
    };

    let base = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let served_name = match base.rfind('.') {
        Some(idx) if idx > 0 => &base[..idx],
        _ => base,
    };

    json!({
        "format": "gguf",
        "path": path,
        "architecture": arch_val,
        "model_type": arch_val,
        "attention_dimensions": attention_dimensions,
        "max_context": ctx,
        "quantization": quantization,
        "weight_bytes": file_size,
        "served_name": served_name,
    })
}

pub fn inspect_model_path(raw_path: &str, resolved_path: &str, root_sep: &str) -> Value {
    if resolved_path.is_empty() || resolved_path == root_sep {
        return json!({
            "format": "unknown",
            "path": raw_path,
            "error": "路径为空",
        });
    }
    let p = Path::new(resolved_path);
    if !p.exists() {
        return json!({
            "format": "unknown",
            "path": resolved_path,
            "error": format!("路径不存在: {resolved_path}"),
        });
    }
    if p.is_dir() {
        return inspect_hf_dir(resolved_path);
    }
    if resolved_path.to_ascii_lowercase().ends_with(".gguf") {
        return inspect_gguf(resolved_path);
    }
    json!({
        "format": "unknown",
        "path": resolved_path,
        "error": "无法识别的模型格式：请提供 HF 模型目录（含 config.json）或 .gguf 文件",
    })
}

// ─────────────────────────── GPU probing ───────────────────────────

pub(crate) fn parse_nvidia_smi_csv(stdout: &str) -> Vec<Value> {
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 6 {
            continue;
        }
        let Ok(index) = parts[0].parse::<i64>() else {
            continue;
        };
        let Ok(total_mib) = parts[2].parse::<f64>() else {
            continue;
        };
        let Ok(free_mib) = parts[3].parse::<f64>() else {
            continue;
        };
        if !total_mib.is_finite() || !free_mib.is_finite() {
            continue;
        }
        gpus.push(json!({
            "index": index,
            "name": parts[1],
            "vram_total_bytes": (total_mib as i64) * 1024 * 1024,
            "vram_free_bytes": (free_mib as i64) * 1024 * 1024,
            "driver": parts[4],
            "compute_cap": parts[5],
        }));
    }
    gpus
}

pub fn probe_gpus(timeout_secs: f64) -> Value {
    let timeout = if timeout_secs.is_finite() && timeout_secs > 0.0 {
        Duration::from_secs_f64(timeout_secs)
    } else {
        Duration::from_secs(5)
    };
    let mut child = match Command::new("nvidia-smi")
        .args([
            "--query-gpu=index,name,memory.total,memory.free,driver_version,compute_cap",
            "--format=csv=noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Value::Array(Vec::new()),
    };

    let stdout_pipe = child.stdout.take();
    let reader_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let Some(st) = status else {
        let _ = reader_handle.join();
        return Value::Array(Vec::new());
    };
    let stdout = reader_handle.join().unwrap_or_default();
    if !st.success() {
        return Value::Array(Vec::new());
    }
    Value::Array(parse_nvidia_smi_csv(&stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("tofu_ls_probe_{tag}_{pid}_{nanos}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_gguf(path: &Path, kvs: &[(&str, Value)]) {
        let mut out = Vec::new();
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for (k, v) in kvs {
            let kb = k.as_bytes();
            out.extend_from_slice(&(kb.len() as u64).to_le_bytes());
            out.extend_from_slice(kb);
            if let Some(s) = v.as_str() {
                out.extend_from_slice(&8u32.to_le_bytes());
                let sb = s.as_bytes();
                out.extend_from_slice(&(sb.len() as u64).to_le_bytes());
                out.extend_from_slice(sb);
            } else {
                out.extend_from_slice(&4u32.to_le_bytes());
                out.extend_from_slice(&(v.as_u64().unwrap() as u32).to_le_bytes());
            }
        }
        let mut f = File::create(path).unwrap();
        f.write_all(&out).unwrap();
    }

    #[test]
    fn hf_dir_with_text_config_and_index() {
        let dir = tmp_dir("hf");
        fs::write(
            dir.join("config.json"),
            r#"{"architectures":["Gemma3"],"model_type":"gemma3","torch_dtype":"bfloat16","text_config":{"max_position_embeddings":131072,"hidden_size":2560},"quantization_config":{"quant_method":"awq"}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("model.safetensors.index.json"),
            r#"{"metadata":{"total_size":8000000000},"weight_map":{}}"#,
        )
        .unwrap();
        let res = inspect_model_path(dir.to_str().unwrap(), dir.to_str().unwrap(), "/");
        assert_eq!(res["format"], "hf");
        assert_eq!(res["max_context"], 131072);
        assert_eq!(res["hidden_size"], 2560);
        assert_eq!(res["quantization"], "awq");
        assert_eq!(res["param_count_estimate"], 4_000_000_000u64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gguf_late_architecture_and_overflow_eof() {
        let dir = tmp_dir("gguf");
        let p = dir.join("model.gguf");
        write_gguf(
            &p,
            &[
                ("qwen3.block_count", json!(32)),
                ("qwen3.embedding_length", json!(4096)),
                ("qwen3.attention.head_count", json!(32)),
                ("qwen3.attention.head_count_kv", json!(8)),
                ("general.file_type", json!(15)),
                ("general.architecture", json!("qwen3")),
            ],
        );
        let res = inspect_model_path(p.to_str().unwrap(), p.to_str().unwrap(), "/");
        assert_eq!(res["format"], "gguf");
        assert_eq!(res["quantization"], "Q4_K_M");
        assert_eq!(res["attention_dimensions"]["block_count"], 32);
        assert_eq!(res["attention_dimensions"]["attention.head_count_kv"], 8);

        let trunc = dir.join("trunc.gguf");
        let mut bad = Vec::new();
        bad.extend_from_slice(b"GGUF");
        bad.extend_from_slice(&3u32.to_le_bytes());
        bad.extend_from_slice(&0u64.to_le_bytes());
        bad.extend_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&trunc, bad).unwrap();
        let r2 = inspect_model_path(trunc.to_str().unwrap(), trunc.to_str().unwrap(), "/");
        assert_eq!(r2["format"], "unknown");
        assert!(r2["error"].as_str().unwrap().contains("EOF"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_nvidia_smi_csv() {
        let csv = "0, NVIDIA GeForce RTX 4090, 24564, 20000, 560.35, 8.9\nbad,line\n";
        let gpus = parse_nvidia_smi_csv(csv);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0]["index"], 0);
        assert_eq!(gpus[0]["name"], "NVIDIA GeForce RTX 4090");
        assert_eq!(gpus[0]["vram_total_bytes"], 24564i64 * 1024 * 1024);
    }
}
