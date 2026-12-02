//! Pure-Rust port of `lib/project_mod/command_network_probe.py`:
//! bounded HTTP-probe planner (`prepare_network_probe`), single transfer
//! planner (`prepare_file_transfer`), shell stability check
//! (`transfer_environment_stable`), and whole-script in-place transfer
//! hardening (`prepare_file_transfers`).

use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::command_heredoc::{command_admission_view, command_rewrite_text};
use crate::command_setup::{scan, substitution_end};
use crate::shell_lex::{command_segment_discardable_redirect_split, mask_quoted_literals};
use crate::shlex_compat::{byte_to_char_offset, char_to_byte_offset, shlex_split};

pub const CURL_FILE_ENV_PREFIX: &str = "env -u SSLKEYLOGFILE -u QLOGDIR -u CURL_MEMDEBUG ";

const MAX_SOURCE: usize = 16_384;
const MAX_WORDS: usize = 256;
const MAX_DEPTH: usize = 8;

const RESERVED: &[&str] = &[
    "IFS",
    "ENV",
    "BASH_ENV",
    "PATH",
    "CDPATH",
    "HOME",
    "CURL_HOME",
    "XDG_CONFIG_HOME",
    "SHELLOPTS",
    "BASHOPTS",
    "PROMPT_COMMAND",
    "SSLKEYLOGFILE",
    "QLOGDIR",
    "CURL_MEMDEBUG",
];

const PROBE_FLAGS: &[&str] = &[
    "--silent",
    "--show-error",
    "--fail",
    "--fail-with-body",
    "--head",
    "--include",
    "--location",
    "--globoff",
    "--disable",
    "--ipv4",
    "--ipv6",
];
const PROBE_SHORT_FLAGS: &str = "sSfILigq46";

const TRANSFER_EXTRA_FLAGS: &[&str] = &[
    "--insecure",
    "--compressed",
    "--verbose",
    "--get",
    "--no-buffer",
    "--http1.1",
    "--http2",
    "--no-progress-meter",
    "--location-trusted",
    "--fail-early",
    "--path-as-is",
    "--create-dirs",
];
const TRANSFER_SHORT_FLAGS: &str = "sSfILigq46kvGN";

const WGET_FLAGS: &[&str] = &[
    "--quiet",
    "--no-verbose",
    "-nv",
    "--verbose",
    "--server-response",
    "--no-check-certificate",
    "--inet4-only",
    "--inet6-only",
    "--https-only",
    "--no-proxy",
    "--content-on-error",
    "--show-progress",
    "--no-config",
];
const WGET_SHORT_FLAGS: &str = "qvS46";

const CURL_HEADS: &[&str] = &["curl", "/bin/curl", "/usr/bin/curl"];
const WGET_HEADS: &[&str] = &["wget", "/bin/wget", "/usr/bin/wget"];
const COMPOUND_WORDS: &[&str] = &[
    "if", "then", "elif", "else", "do", "while", "until", "!", "{",
];
const STATE_BUILTINS: &[&str] = &[
    "export",
    "declare",
    "typeset",
    "local",
    "readonly",
    "read",
    "mapfile",
    "readarray",
    "getopts",
    "let",
    "unset",
    "set",
    "shopt",
    "alias",
    "enable",
    "hash",
    "builtin",
    "source",
    ".",
    "eval",
    "exec",
    "trap",
    "pushd",
    "popd",
];

fn probe_values_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        HashMap::from([
            ("-H", "header"),
            ("--header", "header"),
            ("-o", "output"),
            ("--output", "output"),
            ("-w", "format"),
            ("--write-out", "format"),
            ("-X", "method"),
            ("--request", "method"),
            ("--url", "url"),
            ("--noproxy", "route"),
            ("-x", "route"),
            ("--proxy", "route"),
            ("--connect-timeout", "number"),
            ("-m", "number"),
            ("--max-time", "number"),
            ("--retry", "number"),
            ("--retry-delay", "number"),
            ("--retry-max-time", "number"),
            ("-A", "header"),
            ("--user-agent", "header"),
            ("-u", "header"),
            ("--user", "header"),
        ])
    })
}

fn transfer_values_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = probe_values_map().clone();
        m.extend([
            ("-d", "data"),
            ("--data", "data"),
            ("--data-raw", "data"),
            ("--data-binary", "data"),
            ("--data-ascii", "data"),
            ("--data-urlencode", "data"),
            ("--json", "data"),
            ("-F", "data"),
            ("--form", "data"),
            ("--form-string", "data"),
            ("-T", "data"),
            ("--upload-file", "data"),
            ("-b", "data"),
            ("--cookie", "data"),
            ("--cacert", "data"),
            ("--capath", "data"),
            ("-E", "data"),
            ("--cert", "data"),
            ("--key", "data"),
            ("-e", "data"),
            ("--referer", "data"),
            ("-r", "data"),
            ("--range", "data"),
            ("--limit-rate", "data"),
            ("--max-redirs", "number"),
            ("-D", "stream"),
            ("--dump-header", "stream"),
            ("-c", "stream"),
            ("--cookie-jar", "stream"),
            ("--trace", "stream"),
            ("--trace-ascii", "stream"),
            ("--stderr", "stream"),
            ("--libcurl", "file"),
            ("--etag-save", "file"),
            ("--hsts", "file"),
            ("--alt-svc", "file"),
            ("--output-dir", "directory"),
        ]);
        m
    })
}

fn wget_values_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        HashMap::from([
            ("-O", "output"),
            ("--output-document", "output"),
            ("-T", "number"),
            ("--timeout", "number"),
            ("-t", "number"),
            ("--tries", "number"),
            ("--read-timeout", "number"),
            ("--connect-timeout", "number"),
            ("--dns-timeout", "number"),
            ("--waitretry", "number"),
            ("--max-redirect", "number"),
            ("--header", "header"),
            ("-U", "header"),
            ("--user-agent", "header"),
            ("--user", "header"),
            ("--password", "header"),
            ("--http-user", "header"),
            ("--http-password", "header"),
            ("--method", "method"),
            ("--post-data", "data"),
            ("--post-file", "data"),
            ("--body-data", "data"),
            ("--body-file", "data"),
            ("--referer", "data"),
            ("--load-cookies", "data"),
            ("--ca-certificate", "data"),
            ("--progress", "data"),
        ])
    })
}

fn name_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").expect("name_full_re"))
}

fn reference_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A\$(?:[A-Za-z_][A-Za-z0-9_]*|\{[A-Za-z_][A-Za-z0-9_]*\})")
            .expect("reference_re")
    })
}

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A\{[A-Za-z_][A-Za-z0-9_]*\}").expect("placeholder_re"))
}

fn assignment_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A([A-Za-z_][A-Za-z0-9_]*)=(.*)\z").expect("assign_full"))
}

fn method_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Z]+\z").expect("method_re"))
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9]+(?:\.[0-9]+)?\z").expect("number_re"))
}

fn curl_hash_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"#[0-9]").expect("curl_hash_ref"))
}

fn printf_allowed_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%%|%[-0-9.]*s|%b").expect("printf_allowed"))
}

fn loop_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;&|(])(?:for|select)\s+(\S+)(?:\s+in\b([^;\n]*))?")
            .expect("loop_header_re")
    })
}

fn function_definition_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;&|(])(?:function\s|[^\s;&|()<>]+\s*\(\s*\))")
            .expect("function_def_re")
    })
}

fn comment_or_arith_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|\s)#|\(\(").expect("comment_or_arith"))
}

fn has_bare_ampersand(masked: &str) -> bool {
    let bytes = masked.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'&' {
            continue;
        }
        let prev_bad = i > 0 && matches!(bytes[i - 1], b'&' | b'>' | b'|' | b'<');
        let next_bad = i + 1 < bytes.len() && matches!(bytes[i + 1], b'&' | b'>');
        if !prev_bad && !next_bad {
            return true;
        }
    }
    false
}

fn ordinary_name(name: &str) -> bool {
    let has_cased = name.chars().any(|c| c.is_alphabetic());
    let is_upper = has_cased && name.chars().all(|c| !c.is_lowercase());
    !is_upper
        && !RESERVED.contains(&name)
        && !name.starts_with("LD_")
        && !name.starts_with("DYLD_")
        && !name.starts_with("GIT_")
        && !name.starts_with("BASH_")
}

fn decode_word(raw: &str, assignment: bool) -> Result<(String, bool), &'static str> {
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let mut output = String::with_capacity(raw.len());
    let mut dynamic = false;
    while index < raw.len() {
        let ch = raw[index..].chars().next().ok_or("eof")?;
        if ch == '\\' && quote != Some('\'') {
            let next_pos = index + 1;
            if next_pos >= raw.len() {
                return Err("Unsupported continuation");
            }
            let nxt = raw[next_pos..].chars().next().ok_or("eof")?;
            if matches!(nxt, '\r' | '\n') {
                return Err("Unsupported continuation");
            }
            let end = next_pos + nxt.len_utf8();
            output.push_str(&raw[index..end]);
            index = end;
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if quote != Some('\'') && ch == '$' {
            let Some(m) = reference_re().find(&raw[index..]) else {
                return Err("Unresolved shell expansion");
            };
            if quote.is_none() && !assignment {
                return Err("Unresolved shell expansion");
            }
            output.push_str("scalar");
            dynamic = true;
            index += m.end();
            continue;
        } else if quote != Some('\'') && ch == '`' {
            return Err("Executable expansion");
        } else if quote.is_none() && ch == '{' && index > 0 && raw.as_bytes()[index - 1] == b'%' {
            let Some(m) = placeholder_re().find(&raw[index..]) else {
                return Err("Unsupported brace expansion");
            };
            output.push_str(m.as_str());
            index += m.end();
            continue;
        } else if quote.is_none()
            && matches!(
                ch,
                '<' | '>'
                    | ';'
                    | '&'
                    | '|'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
                    | '#'
            )
        {
            return Err("Shell effect or expansion");
        }
        output.push(ch);
        index += ch.len_utf8();
    }
    if quote.is_some() {
        return Err("Unclosed quote");
    }
    let words = shlex_split(&output).map_err(|_| "Not one scalar word")?;
    if words.len() != 1 {
        return Err("Not one scalar word");
    }
    Ok((words.into_iter().next().expect("one"), dynamic))
}

fn tokens(source: &str, offset: usize) -> Result<Vec<(String, usize)>, &'static str> {
    let mut result = Vec::new();
    let mut cursor = offset;
    let scanned = scan(source, true).map_err(|_| "scan error")?;
    for (raw, separator) in scanned {
        if !raw.trim().is_empty() {
            result.push((raw.clone(), cursor));
        }
        cursor += raw.len() + separator.len();
    }
    if result.len() > MAX_WORDS {
        return Err("Probe word bound exceeded");
    }
    Ok(result)
}

fn option_items(
    arguments: &[(String, usize)],
    flags: &HashSet<&'static str>,
    short_flags: &str,
    values: &HashMap<&'static str, &'static str>,
) -> Result<Vec<(&'static str, String, String, bool)>, &'static str> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < arguments.len() {
        let (token, dynamic) = decode_word(&arguments[index].0, false)?;
        index += 1;
        if !dynamic && flags.contains(token.as_str()) {
            out.push(("flag", token, String::new(), false));
            continue;
        }
        let mut kind: &'static str = "";
        let mut option = token.clone();
        let mut value = String::new();
        let mut value_dynamic = false;
        if !dynamic && values.contains_key(token.as_str()) {
            kind = values[token.as_str()];
            if index == arguments.len() {
                return Err("Missing option value");
            }
            let (v, vd) = decode_word(&arguments[index].0, false)?;
            value = v;
            value_dynamic = vd;
            index += 1;
        } else if !dynamic && token.starts_with("--") && token.contains('=') {
            if let Some((opt, val)) = token.split_once('=') {
                option = opt.to_owned();
                value = val.to_owned();
                kind = values.get(opt).copied().unwrap_or("");
            }
        } else if !dynamic && token.starts_with('-') && !token.starts_with("--") && token != "-" {
            let mut all_flags = true;
            let chars: Vec<(usize, char)> = token.char_indices().collect();
            for &(byte_pos, flag) in &chars[1..] {
                if short_flags.contains(flag) {
                    out.push(("flag", format!("-{flag}"), String::new(), false));
                    continue;
                }
                all_flags = false;
                let opt_str = format!("-{flag}");
                let Some(&k) = values.get(opt_str.as_str()) else {
                    return Err("Unknown option");
                };
                option = opt_str;
                kind = k;
                let rest = &token[byte_pos + flag.len_utf8()..];
                if rest.is_empty() {
                    if index == arguments.len() {
                        return Err("Missing option value");
                    }
                    let (v, vd) = decode_word(&arguments[index].0, false)?;
                    value = v;
                    value_dynamic = vd;
                    index += 1;
                } else {
                    value = rest.to_owned();
                }
                break;
            }
            if all_flags {
                continue;
            }
        } else if token.starts_with("http://") || token.starts_with("https://") {
            kind = "url";
            value = token;
            value_dynamic = dynamic;
        }
        if kind.is_empty() {
            return Err("Unknown argument");
        }
        out.push((kind, option, value, value_dynamic));
    }
    Ok(out)
}

fn checked_value(
    kind: &str,
    value: &str,
    dynamic: bool,
    transfer: bool,
) -> Result<(), &'static str> {
    if kind == "format" && (dynamic || value.starts_with('@') || value.contains("%output{")) {
        return Err("Write-out can write files");
    }
    if kind == "method" {
        let valid = if transfer {
            method_re().is_match(value)
        } else {
            matches!(value, "GET" | "HEAD")
        };
        if dynamic || !valid {
            return Err("Unresolved request method");
        }
    }
    if kind == "number" && (dynamic || !number_re().is_match(value)) {
        return Err("Unresolved numeric option");
    }
    if kind == "header" && value.starts_with('@') && !transfer {
        return Err("File-sourced arguments are not probe data");
    }
    if kind == "data" && dynamic {
        return Err("Unresolved request data");
    }
    if kind == "url" && !(value.starts_with("http://") || value.starts_with("https://")) {
        return Err("Not an explicit HTTP destination");
    }
    Ok(())
}

fn curl_arguments(
    arguments: &[(String, usize)],
    transfer: bool,
) -> Result<Vec<(String, String)>, &'static str> {
    let mut flags: HashSet<&'static str> = PROBE_FLAGS.iter().copied().collect();
    if transfer {
        flags.extend(TRANSFER_EXTRA_FLAGS.iter().copied());
    }
    let short_flags = if transfer {
        TRANSFER_SHORT_FLAGS
    } else {
        PROBE_SHORT_FLAGS
    };
    let values = if transfer {
        transfer_values_map()
    } else {
        probe_values_map()
    };

    let mut outputs: Vec<(String, String)> = Vec::new();
    let mut downloads: Vec<String> = Vec::new();
    let mut directory: Option<String> = None;
    let mut create_dirs = false;
    let mut urls = 0usize;

    for (kind, option, value, dynamic) in option_items(arguments, &flags, short_flags, values)? {
        if kind == "flag" {
            if option == "--create-dirs" {
                create_dirs = true;
            }
            continue;
        }
        if matches!(kind, "output" | "stream" | "file" | "directory") {
            if dynamic || value.is_empty() || curl_hash_ref_re().is_match(&value) {
                return Err("Unresolved file output");
            }
            if kind == "output" && matches!(value.as_str(), "-" | "/dev/null") {
                continue;
            }
            if !transfer {
                return Err("File output is a writer");
            }
            if kind == "output" {
                downloads.push(value);
            } else if kind == "directory" {
                directory = Some(value);
            } else if value != "/dev/null" && !(kind == "stream" && value == "-") {
                outputs.push(("file".into(), value));
            }
            continue;
        }
        checked_value(kind, &value, dynamic, transfer)?;
        if kind == "url" {
            urls += 1;
        }
    }
    if urls == 0 {
        return Err("No HTTP destination");
    }
    if let Some(dir) = directory {
        if downloads.iter().any(|v| v.split('/').any(|p| p == "..")) {
            return Err("Output escapes its output directory");
        }
        outputs.push(("tree".into(), dir));
        return Ok(outputs);
    }
    for value in downloads {
        let parent = if value.trim_matches('/').contains('/') {
            value.rsplit_once('/').map_or("", |(p, _)| p)
        } else {
            ""
        };
        if create_dirs && !parent.is_empty() {
            if parent.split('/').any(|p| p == "..") {
                return Err("Created directories escape the output path");
            }
            outputs.push(("tree".into(), parent.to_owned()));
        } else {
            outputs.push(("file".into(), value));
        }
    }
    Ok(outputs)
}

fn wget_arguments(arguments: &[(String, usize)]) -> Result<Vec<(String, String)>, &'static str> {
    let flags: HashSet<&'static str> = WGET_FLAGS.iter().copied().collect();
    let mut outputs: Vec<(String, String)> = Vec::new();
    let mut documents = 0usize;
    let mut urls = 0usize;
    for (kind, _option, value, dynamic) in
        option_items(arguments, &flags, WGET_SHORT_FLAGS, wget_values_map())?
    {
        if kind == "flag" {
            continue;
        }
        if kind == "output" {
            if dynamic || value.is_empty() {
                return Err("Unresolved wget document");
            }
            documents += 1;
            if !matches!(value.as_str(), "-" | "/dev/null") {
                outputs.push(("file".into(), value));
            }
            continue;
        }
        checked_value(kind, &value, dynamic, true)?;
        if kind == "url" {
            urls += 1;
        }
    }
    if urls == 0 || documents == 0 {
        return Err("wget writes a URL-named file into the cwd");
    }
    Ok(outputs)
}

fn check_scalar_printf(arguments: &[(String, usize)]) -> Result<(), &'static str> {
    let Some(first) = arguments.first() else {
        return Err("Missing literal printf format");
    };
    let (format_string, dynamic) = decode_word(&first.0, false)?;
    let stripped = printf_allowed_re().replace_all(&format_string, "");
    if dynamic || format_string.starts_with('-') || stripped.contains('%') {
        return Err("Printf is not proven scalar output");
    }
    Ok(())
}

struct ProbePlan {
    insertions: Vec<(usize, &'static str)>,
    probes: usize,
    transfer: bool,
    outputs: Vec<(String, String)>,
}

impl ProbePlan {
    fn new(transfer: bool) -> Self {
        Self {
            insertions: Vec::new(),
            probes: 0,
            transfer,
            outputs: Vec::new(),
        }
    }

    fn assignment(&mut self, raw: &str, offset: usize, depth: usize) -> Result<(), &'static str> {
        let Some(caps) = assignment_full_re().captures(raw) else {
            return Err("Unsupported setup");
        };
        let name = caps.get(1).expect("g1").as_str();
        if !ordinary_name(name) {
            return Err("Unsupported setup");
        }
        let m2 = caps.get(2).expect("g2");
        let mut value = m2.as_str();
        let mut value_offset = offset + m2.start();
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value = &value[1..value.len() - 1];
            value_offset += 1;
        }
        if value.starts_with("$(") {
            let end = substitution_end(value, 0).map_err(|_| "Unclosed substitution")?;
            if end != value.len() {
                return Err("Probe substitution must be the whole value");
            }
            self.sequence(
                &value[2..value.len() - 1],
                value_offset + 2,
                depth + 1,
                false,
            )
        } else {
            decode_word(m2.as_str(), true)?;
            Ok(())
        }
    }

    fn simple(&mut self, toks: &[(String, usize)], depth: usize) -> Result<(), &'static str> {
        if toks.is_empty() {
            return Err("Empty probe command");
        }
        let mut assignments = 0usize;
        for (raw, offset) in toks {
            if !assignment_full_re().is_match(raw) {
                break;
            }
            self.assignment(raw, *offset, depth)?;
            assignments += 1;
        }
        let remaining = &toks[assignments..];
        if remaining.is_empty() {
            return Ok(());
        }
        let (raw_head, offset) = &remaining[0];
        let (head, dynamic) = decode_word(raw_head, false)?;
        if dynamic {
            return Err("Dynamic executable");
        }
        if CURL_HEADS.contains(&head.as_str()) {
            self.outputs
                .extend(curl_arguments(&remaining[1..], self.transfer)?);
            self.probes += 1;
            if remaining
                .get(1)
                .is_some_and(|(w, _)| matches!(w.as_str(), "-q" | "--disable"))
            {
                return Ok(());
            }
            self.insertions.push((*offset + raw_head.len(), " -q"));
            Ok(())
        } else if self.transfer && WGET_HEADS.contains(&head.as_str()) {
            self.outputs.extend(wget_arguments(&remaining[1..])?);
            self.probes += 1;
            if remaining
                .get(1)
                .is_some_and(|(w, _)| w.as_str() == "--no-config")
            {
                return Ok(());
            }
            self.insertions
                .push((*offset + raw_head.len(), " --no-config"));
            Ok(())
        } else if matches!(head.as_str(), "echo" | "printf" | ":") && assignments == 0 {
            if head == "printf" {
                check_scalar_printf(&remaining[1..])?;
            }
            for (raw, _) in &remaining[1..] {
                decode_word(raw, false)?;
            }
            Ok(())
        } else {
            Err("Not probe/scalar output")
        }
    }

    fn sequence(
        &mut self,
        source: &str,
        offset: usize,
        depth: usize,
        loops: bool,
    ) -> Result<(), &'static str> {
        if depth > MAX_DEPTH {
            return Err("Probe nesting bound exceeded");
        }
        let mut cursor = offset;
        let mut in_loop = false;
        let mut need_do = false;
        let mut commands = 0usize;
        let segments = scan(source, false).map_err(|_| "scan error")?;
        for (raw_segment, separator) in segments {
            let mut toks = tokens(&raw_segment, cursor)?;
            cursor += raw_segment.len() + separator.len();
            if !matches!(separator.as_str(), "" | ";" | "\n" | "&&" | "||" | "|") {
                return Err("Detached/unknown shell control");
            }
            if toks.is_empty() {
                if !matches!(separator.as_str(), "" | "\n") || need_do {
                    return Err("Empty shell segment");
                }
                continue;
            }
            if toks[0].0 == "for" {
                if !loops
                    || in_loop
                    || toks.len() < 4
                    || toks[2].0 != "in"
                    || !name_full_re().is_match(&toks[1].0)
                    || !ordinary_name(&toks[1].0)
                    || !matches!(separator.as_str(), ";" | "\n")
                {
                    return Err("Unsupported for list");
                }
                for (raw, _) in &toks[3..] {
                    let (_, dynamic) = decode_word(raw, false)?;
                    if dynamic {
                        return Err("Nonliteral loop list");
                    }
                }
                in_loop = true;
                need_do = true;
                continue;
            }
            if need_do {
                if toks[0].0 != "do" {
                    return Err("Missing do");
                }
                toks.remove(0);
                need_do = false;
                if toks.is_empty() {
                    continue;
                }
            } else if toks[0].0 == "done" {
                if !in_loop || toks.len() != 1 || commands == 0 {
                    return Err("Unmatched done");
                }
                in_loop = false;
                continue;
            }
            self.simple(&toks, depth)?;
            commands += 1;
        }
        if in_loop || need_do || commands == 0 {
            return Err("Incomplete probe source");
        }
        Ok(())
    }
}

pub fn prepare_network_probe(source: &str) -> Option<String> {
    if source.is_empty() || source.chars().count() > MAX_SOURCE {
        return None;
    }
    let mut plan = ProbePlan::new(false);
    plan.sequence(source, 0, 0, true).ok()?;
    if plan.probes == 0 {
        return None;
    }
    let mut out = source.to_owned();
    plan.insertions.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (offset, text) in plan.insertions {
        out.insert_str(offset, text);
    }
    Some(out)
}

pub fn prepare_file_transfer(source: &str) -> Option<(String, Vec<(String, String)>)> {
    if source.is_empty() || source.chars().count() > MAX_SOURCE {
        return None;
    }
    let core_owned;
    let core = match command_segment_discardable_redirect_split(source) {
        None => source,
        Some((c, _)) => {
            core_owned = c;
            core_owned.as_str()
        }
    };
    if !source.starts_with(core) {
        return None;
    }
    let mut plan = ProbePlan::new(true);
    let toks = tokens(core, 0).ok()?;
    let (head, dynamic) = match toks.first() {
        Some((raw, _)) => decode_word(raw, false).ok()?,
        None => return None,
    };
    if dynamic || (!CURL_HEADS.contains(&head.as_str()) && !WGET_HEADS.contains(&head.as_str())) {
        return None;
    }
    plan.simple(&toks, 0).ok()?;
    if plan.probes != 1 {
        return None;
    }
    let mut out = source.to_owned();
    plan.insertions.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (offset, text) in plan.insertions {
        out.insert_str(offset, text);
    }
    Some((out, plan.outputs))
}

fn command_word(raw: &str) -> Option<String> {
    if raw.contains('$') || raw.contains('`') {
        return None;
    }
    let words = shlex_split(raw).ok()?;
    if words.len() == 1 {
        words.into_iter().next()
    } else {
        None
    }
}

pub fn transfer_environment_stable(source: &str) -> bool {
    if source.is_empty() || source.chars().count() > MAX_SOURCE {
        return false;
    }
    let view = command_admission_view(source);
    let masked = mask_quoted_literals(&view);
    if comment_or_arith_re().is_match(&masked)
        || has_bare_ampersand(&masked)
        || function_definition_re().is_match(&masked)
    {
        return false;
    }
    for caps in loop_header_re().captures_iter(&masked) {
        let var = caps.get(1).map_or("", |m| m.as_str());
        let words = match caps.get(2) {
            Some(m) => {
                // `masked` preserves exact char indices of `view`!
                let cs = byte_to_char_offset(&masked, m.start());
                let ce = byte_to_char_offset(&masked, m.end());
                let bs = char_to_byte_offset(&view, cs);
                let be = char_to_byte_offset(&view, ce);
                &view[bs..be]
            }
            None => "",
        };
        if !name_full_re().is_match(var)
            || !ordinary_name(var)
            || words
                .chars()
                .any(|c| matches!(c, '$' | '`' | '*' | '?' | '[' | '{' | '~'))
        {
            return false;
        }
    }
    let Some(rw) = command_rewrite_text(source) else {
        return false;
    };
    let mut opened: HashMap<&str, i32> =
        HashMap::from([("do", 0), ("if", 0), ("case", 0), ("{", 0)]);
    for (start_char, end_char) in rw.ranges {
        let sb = char_to_byte_offset(source, start_char);
        let eb = char_to_byte_offset(source, end_char);
        let Ok(mut toks) = tokens(&source[sb..eb], sb) else {
            return false;
        };
        for (raw, _) in &toks {
            if let Some(cnt) = opened.get_mut(raw.as_str()) {
                *cnt += 1;
            } else if let Some(opener) = match raw.as_str() {
                "done" => Some("do"),
                "fi" => Some("if"),
                "esac" => Some("case"),
                "}" => Some("{"),
                _ => None,
            } {
                let cnt = opened.get_mut(opener).expect("opener");
                *cnt -= 1;
                if *cnt < 0 {
                    return false;
                }
            } else if !COMPOUND_WORDS.contains(&raw.as_str()) {
                break;
            }
        }
        while toks
            .first()
            .is_some_and(|(w, _)| COMPOUND_WORDS.contains(&w.as_str()))
        {
            toks.remove(0);
        }
        while let Some((first, _)) = toks.first() {
            if let Some(caps) = assignment_full_re().captures(first) {
                let name = caps.get(1).expect("name").as_str();
                if !ordinary_name(name) {
                    return false;
                }
                toks.remove(0);
            } else {
                break;
            }
        }
        let Some((first, _)) = toks.first() else {
            continue;
        };
        let Some(head) = command_word(first) else {
            return false;
        };
        if STATE_BUILTINS.contains(&head.as_str()) {
            return false;
        }
        if head == "printf" && check_scalar_printf(&toks[1..]).is_err() {
            return false;
        }
    }
    opened.values().all(|&v| v == 0)
}

pub fn prepare_file_transfers(source: &str) -> String {
    if source.is_empty()
        || (!source.contains("curl") && !source.contains("wget"))
        || prepare_network_probe(source).is_some()
        || !transfer_environment_stable(source)
    {
        return source.to_owned();
    }
    let Some(rw) = command_rewrite_text(source) else {
        return source.to_owned();
    };
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for (start_char, end_char) in rw.ranges {
        let sb = char_to_byte_offset(source, start_char);
        let eb = char_to_byte_offset(source, end_char);
        let Ok(mut toks) = tokens(&source[sb..eb], sb) else {
            continue;
        };
        while toks
            .first()
            .is_some_and(|(w, _)| COMPOUND_WORDS.contains(&w.as_str()))
        {
            toks.remove(0);
        }
        let Some(&(_, begin)) = toks.first() else {
            continue;
        };
        let segment = source[begin..eb].trim_end();
        if let Some((planned, _)) = prepare_file_transfer(segment) {
            replacements.push((
                begin,
                begin + segment.len(),
                format!("{CURL_FILE_ENV_PREFIX}{planned}"),
            ));
        }
    }
    let mut out = source.to_owned();
    for (start, end, planned) in replacements.into_iter().rev() {
        out.replace_range(start..end, &planned);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_transfer_hardening_work() {
        assert_eq!(
            prepare_network_probe("curl -sS https://example.com/health"),
            Some("curl -q -sS https://example.com/health".into())
        );
        let (hardened, writes) =
            prepare_file_transfer("curl -sSL https://example.com/a.tar.gz -o out/a.tar.gz")
                .unwrap();
        assert_eq!(
            hardened,
            "curl -q -sSL https://example.com/a.tar.gz -o out/a.tar.gz"
        );
        assert_eq!(writes, vec![("file".into(), "out/a.tar.gz".into())]);
    }
}
