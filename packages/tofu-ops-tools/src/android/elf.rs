#![forbid(unsafe_code)]
//! ELF32/ELF64 header and `PT_LOAD`/`PT_INTERP` parser, batch ELF report, and
//! payload component classification.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{RpcError, RpcResult};

use super::req_str;

pub const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
pub const PT_LOAD: u32 = 1;
pub const PT_INTERP: u32 = 3;
pub const PAGE_16K: u64 = 0x4000;

fn read_u16(buf: &[u8], off: usize, little: bool) -> u16 {
    let bytes = [buf[off], buf[off + 1]];
    if little {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    }
}

fn read_u32(buf: &[u8], off: usize, little: bool) -> u32 {
    let bytes = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if little {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    }
}

fn read_u64(buf: &[u8], off: usize, little: bool) -> u64 {
    let bytes = [
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ];
    if little {
        u64::from_le_bytes(bytes)
    } else {
        u64::from_be_bytes(bytes)
    }
}

fn machine_name(e_machine: u16) -> String {
    match e_machine {
        62 => "x86_64".to_string(),
        183 => "aarch64".to_string(),
        40 => "arm".to_string(),
        3 => "i386".to_string(),
        243 => "riscv".to_string(),
        other => format!("e_machine={other}"),
    }
}

fn elf_type_name(e_type: u16) -> String {
    match e_type {
        1 => "rel".to_string(),
        2 => "exec".to_string(),
        3 => "dyn".to_string(),
        4 => "core".to_string(),
        other => format!("e_type={other}"),
    }
}

fn read_up_to(file: &mut File, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    file.take(limit as u64).read_to_end(&mut out)?;
    Ok(out)
}

pub fn inspect_elf_internal(path: &Path) -> RpcResult<Option<Map<String, Value>>> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            RpcError::file_not_found(format!("{}: {e}", path.display()))
        } else {
            RpcError::os_error(format!("{}: {e}", path.display()))
        }
    })?;
    let ident = read_up_to(&mut file, 64)
        .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;
    if ident.len() < 52 || &ident[..4] != ELF_MAGIC {
        return Ok(None);
    }
    let wide = ident[4] == 2;
    let little = ident[5] == 1;
    let e_type = read_u16(&ident, 16, little);
    let e_machine = read_u16(&ident, 18, little);

    let (phoff, phentsize, phnum) = if wide {
        if ident.len() < 58 {
            return Ok(None);
        }
        (
            read_u64(&ident, 32, little),
            usize::from(read_u16(&ident, 54, little)),
            usize::from(read_u16(&ident, 56, little)),
        )
    } else {
        (
            u64::from(read_u32(&ident, 28, little)),
            usize::from(read_u16(&ident, 42, little)),
            usize::from(read_u16(&ident, 44, little)),
        )
    };

    file.seek(SeekFrom::Start(phoff))
        .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;
    let table_len = phentsize.saturating_mul(phnum);
    let table = read_up_to(&mut file, table_len)
        .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;

    let mut aligns: Vec<u64> = Vec::new();
    let mut interpreter: Option<String> = None;
    let min_entry_size = if wide { 56 } else { 32 };

    for index in 0..phnum {
        let base = index.saturating_mul(phentsize);
        if phentsize < min_entry_size || table.len() < base.saturating_add(phentsize) {
            break;
        }
        let p_type = read_u32(&table, base, little);
        let (p_offset, p_filesz, p_align) = if wide {
            (
                read_u64(&table, base + 8, little),
                read_u64(&table, base + 32, little),
                read_u64(&table, base + 48, little),
            )
        } else {
            (
                u64::from(read_u32(&table, base + 4, little)),
                u64::from(read_u32(&table, base + 16, little)),
                u64::from(read_u32(&table, base + 28, little)),
            )
        };
        if p_type == PT_LOAD {
            aligns.push(p_align);
        } else if p_type == PT_INTERP {
            file.seek(SeekFrom::Start(p_offset))
                .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;
            let cap = usize::try_from(p_filesz).unwrap_or(4096).min(1024 * 1024);
            let raw = read_up_to(&mut file, cap)
                .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;
            let trimmed_len = raw.iter().rposition(|&b| b != 0).map_or(0, |pos| pos + 1);
            interpreter = Some(String::from_utf8_lossy(&raw[..trimmed_len]).into_owned());
        }
    }

    let min_load_align = aligns.iter().copied().min();
    let mut map = Map::new();
    map.insert(
        "machine".to_string(),
        Value::String(machine_name(e_machine)),
    );
    map.insert("class".to_string(), json!(if wide { 64 } else { 32 }));
    map.insert("type".to_string(), Value::String(elf_type_name(e_type)));
    map.insert(
        "interpreter".to_string(),
        interpreter.map_or(Value::Null, Value::String),
    );
    map.insert("load_aligns".to_string(), json!(aligns));
    map.insert(
        "min_load_align".to_string(),
        min_load_align.map_or(Value::Null, |v| json!(v)),
    );
    Ok(Some(map))
}

pub fn op_inspect_elf(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    match inspect_elf_internal(Path::new(path))? {
        Some(map) => Ok(Value::Object(map)),
        None => Ok(Value::Null),
    }
}

pub fn op_elf_report(payload: &Value) -> RpcResult<Value> {
    let machine = req_str(payload, "machine")?;
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("entries must be a list"))?;

    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for item in entries {
        let obj = item
            .as_object()
            .ok_or_else(|| RpcError::type_error("entry must be an object"))?;
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        if kind != "file" || size < 52 {
            continue;
        }
        let Some(source) = obj.get("source").and_then(Value::as_str) else {
            continue;
        };
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("entry.path must be a string"))?;
        if let Some(info) = inspect_elf_internal(Path::new(source))? {
            let mut row = Map::new();
            row.insert("path".to_string(), Value::String(path.to_string()));
            for (k, v) in info {
                row.insert(k, v);
            }
            rows.push(row);
        }
    }

    let mut foreign: Vec<Value> = Vec::new();
    let mut below: Vec<Value> = Vec::new();
    let mut histogram: BTreeMap<String, u64> = BTreeMap::new();

    for row in &rows {
        let row_path = row.get("path").and_then(Value::as_str).unwrap_or("");
        let row_machine = row.get("machine").and_then(Value::as_str).unwrap_or("");
        if row_machine != machine {
            foreign.push(Value::String(row_path.to_string()));
        }
        let min_align = row.get("min_load_align").and_then(Value::as_u64);
        if let Some(align) = min_align {
            if align < PAGE_16K {
                below.push(json!({
                    "path": row_path,
                    "min_load_align": format!("{align:#x}"),
                }));
            }
            *histogram.entry(format!("{align:#x}")).or_insert(0) += 1;
        } else {
            *histogram.entry("no-load".to_string()).or_insert(0) += 1;
        }
    }

    let mut hist_map = Map::new();
    for (k, v) in histogram {
        hist_map.insert(k, json!(v));
    }

    Ok(json!({
        "machine": machine,
        "elf_files": rows.len(),
        "foreign_machine": foreign,
        "min_load_align_histogram": Value::Object(hist_map),
        "below_16k": below,
        "files": rows.into_iter().map(Value::Object).collect::<Vec<Value>>(),
    }))
}

pub fn payload_component_internal(path: &str) -> &'static str {
    if path.starts_with("python/lib/python3.12/site-packages/") {
        "site-packages"
    } else if path.starts_with("python/") {
        "python"
    } else if path.starts_with("tofu/static/vite/") {
        "frontend"
    } else if path.starts_with("tofu/") {
        "tofu-source"
    } else if path == "bin/uv" || path == "bin/uvx" {
        "uv"
    } else if path == "bin/tofu-db" || path == "bin/libtofu_db.so" {
        "tofudb"
    } else {
        "launcher"
    }
}

pub fn op_payload_component(payload: &Value) -> RpcResult<Value> {
    if let Some(paths) = payload.get("paths").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            let s = p
                .as_str()
                .ok_or_else(|| RpcError::type_error("path must be a string"))?;
            out.push(Value::String(payload_component_internal(s).to_string()));
        }
        return Ok(Value::Array(out));
    }
    let path = req_str(payload, "path")?;
    Ok(Value::String(payload_component_internal(path).to_string()))
}

pub fn op_verify_tofudb_elfs(payload: &Value) -> RpcResult<Value> {
    let tofudb_path = Path::new(req_str(payload, "tofudb")?);
    let library_name = req_str(payload, "library_name")?;
    let machine = req_str(payload, "machine")?;

    let mut targets = vec![tofudb_path.to_path_buf()];
    if let Some(parent) = tofudb_path.parent() {
        let lib_path = parent.join(library_name);
        if lib_path.is_file() {
            targets.push(lib_path);
        }
    }
    for engine in targets {
        let info = inspect_elf_internal(&engine)?;
        let matches = info
            .as_ref()
            .and_then(|m| m.get("machine"))
            .and_then(Value::as_str)
            == Some(machine);
        if !matches {
            return Err(RpcError::custom(
                "PayloadError",
                format!("{} is not a {machine} ELF file", engine.display()),
            ));
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_synthetic_elf64(machine: u16, align: u64, interp: &str) -> Vec<u8> {
        let mut buf = vec![0u8; 512];
        buf[0..4].copy_from_slice(ELF_MAGIC);
        buf[4] = 2; // 64-bit
        buf[5] = 1; // little-endian
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        buf[56..58].copy_from_slice(&2u16.to_le_bytes()); // e_phnum

        // Program header 0: PT_LOAD
        let ph0 = 64;
        buf[ph0..ph0 + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        buf[ph0 + 48..ph0 + 56].copy_from_slice(&align.to_le_bytes());

        // Program header 1: PT_INTERP
        let ph1 = 64 + 56;
        let interp_off = 256u64;
        let mut interp_bytes = interp.as_bytes().to_vec();
        interp_bytes.push(0);
        buf[ph1..ph1 + 4].copy_from_slice(&PT_INTERP.to_le_bytes());
        buf[ph1 + 8..ph1 + 16].copy_from_slice(&interp_off.to_le_bytes());
        buf[ph1 + 32..ph1 + 40].copy_from_slice(&(interp_bytes.len() as u64).to_le_bytes());
        buf[256..256 + interp_bytes.len()].copy_from_slice(&interp_bytes);
        buf
    }

    #[test]
    fn inspect_elf_and_report_work() {
        let tmp = std::env::temp_dir().join(format!("tofu_ops_elf_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let aarch64_bin = tmp.join("ok.so");
        let x86_bin = tmp.join("bad.so");
        let non_elf = tmp.join("plain.txt");
        fs::write(
            &aarch64_bin,
            make_synthetic_elf64(183, 0x4000, "/lib/ld-linux-aarch64.so.1"),
        )
        .unwrap();
        fs::write(
            &x86_bin,
            make_synthetic_elf64(62, 0x1000, "/lib64/ld-linux-x86-64.so.2"),
        )
        .unwrap();
        fs::write(
            &non_elf,
            b"not an elf file at all, just plain text padding to over 52 bytes!",
        )
        .unwrap();

        let info = inspect_elf_internal(&aarch64_bin).unwrap().unwrap();
        assert_eq!(info["machine"], "aarch64");
        assert_eq!(info["class"], 64);
        assert_eq!(info["type"], "dyn");
        assert_eq!(info["interpreter"], "/lib/ld-linux-aarch64.so.1");
        assert_eq!(info["min_load_align"], 0x4000);
        assert!(inspect_elf_internal(&non_elf).unwrap().is_none());

        let rep = op_elf_report(&json!({
            "machine": "aarch64",
            "entries": [
                {"path": "usr/lib/ok.so", "type": "file", "size": 512, "source": aarch64_bin.to_string_lossy()},
                {"path": "usr/lib/bad.so", "type": "file", "size": 512, "source": x86_bin.to_string_lossy()},
                {"path": "usr/share/plain.txt", "type": "file", "size": 70, "source": non_elf.to_string_lossy()},
            ]
        }))
        .unwrap();
        assert_eq!(rep["elf_files"], 2);
        assert_eq!(rep["foreign_machine"], json!(["usr/lib/bad.so"]));
        assert_eq!(
            rep["below_16k"],
            json!([{"path": "usr/lib/bad.so", "min_load_align": "0x1000"}])
        );
        assert_eq!(
            rep["min_load_align_histogram"],
            json!({"0x1000": 1, "0x4000": 1})
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn payload_component_classification() {
        assert_eq!(
            payload_component_internal("python/lib/python3.12/site-packages/foo.py"),
            "site-packages"
        );
        assert_eq!(payload_component_internal("python/bin/python3"), "python");
        assert_eq!(
            payload_component_internal("tofu/static/vite/manifest.json"),
            "frontend"
        );
        assert_eq!(payload_component_internal("tofu/server.py"), "tofu-source");
        assert_eq!(payload_component_internal("bin/uv"), "uv");
        assert_eq!(payload_component_internal("bin/tofu-db"), "tofudb");
        assert_eq!(
            payload_component_internal("bin/tofu-local-kernel"),
            "launcher"
        );
    }
}
