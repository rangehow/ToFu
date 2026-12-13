//! Daily-report LLM JSON extraction (fence strip, balanced block, truncated repair)
//! and usage-based persona selection.

use crate::error::StudioResult;
use serde_json::{json, Value};

pub fn strip_code_fences(text: &str) -> String {
    let mut s = text.trim();
    if s.starts_with("```") {
        s = match s.split_once('\n') {
            Some((_, rest)) => rest,
            None => &s[3..],
        };
        if let Some(stripped) = s.strip_suffix("```") {
            s = stripped;
        }
    }
    s.trim().to_owned()
}

pub fn first_balanced_block(s: &str) -> Option<Value> {
    for (opener, closer) in [('{', '}'), ('[', ']')] {
        let Some(start) = s.find(opener) else {
            continue;
        };
        let mut depth: i32 = 0;
        let mut in_string = false;
        let mut escape_next = false;
        for (offset, ch) in s[start..].char_indices() {
            if escape_next {
                escape_next = false;
                continue;
            }
            if ch == '\\' && in_string {
                escape_next = true;
                continue;
            }
            if ch == '"' {
                in_string = !in_string;
                continue;
            }
            if in_string {
                continue;
            }
            if ch == opener {
                depth += 1;
            } else if ch == closer {
                depth -= 1;
                if depth == 0 {
                    let end = start + offset + ch.len_utf8();
                    if let Ok(val) = serde_json::from_str::<Value>(&s[start..end]) {
                        return Some(val);
                    }
                    break;
                }
            }
        }
    }
    None
}

pub fn repair_truncated_json(s: &str) -> Option<Value> {
    let start = match (s.find('{'), s.find('[')) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };

    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escape_next = false;
    let mut last_safe: Option<usize> = None;

    for (offset, ch) in s[start..].char_indices() {
        let i = start + offset;
        let next_i = i + ch.len_utf8();
        if escape_next {
            escape_next = false;
            continue;
        }
        if in_string {
            if ch == '\\' {
                escape_next = true;
            } else if ch == '"' {
                in_string = false;
                last_safe = Some(next_i);
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == '{' || ch == '[' {
            stack.push(if ch == '{' { '}' } else { ']' });
        } else if ch == '}' || ch == ']' {
            stack.pop();
            last_safe = Some(next_i);
        } else if matches!(
            ch,
            '0'..='9' | 't' | 'r' | 'u' | 'e' | 'f' | 'a' | 'l' | 's' | 'n' | '.' | '-' | '+' | 'E'
        ) {
            last_safe = Some(next_i);
        } else if matches!(ch, ' ' | '\t' | '\r' | '\n') {
            last_safe = Some(last_safe.map_or(i, |prev| prev.max(i)));
        }
    }

    let end = last_safe?;
    if end <= start {
        return None;
    }

    let fragment = s[start..end].trim_end().trim_end_matches(',');
    let mut candidate = String::with_capacity(fragment.len() + stack.len());
    candidate.push_str(fragment);
    for ch in stack.into_iter().rev() {
        candidate.push(ch);
    }
    serde_json::from_str::<Value>(&candidate).ok()
}

pub fn extract_json(text: &str, repair: bool) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    let s = strip_code_fences(text);
    if let Ok(val) = serde_json::from_str::<Value>(&s) {
        return Some(val);
    }
    if let Some(block) = first_balanced_block(&s) {
        return Some(block);
    }
    if repair {
        return repair_truncated_json(&s);
    }
    None
}

pub fn extract_json_result(text: &str) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    if text.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let Some(result) = extract_json(text, true) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    match result {
        Value::Object(map) => {
            let streams = match map.get("streams") {
                None => Vec::new(),
                Some(Value::Array(arr)) => arr.clone(),
                Some(_) => return (Vec::new(), Vec::new(), Vec::new()),
            };
            let tomorrow = map
                .get("tomorrow")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let yesterday_done = map
                .get("yesterday_done")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            (streams, tomorrow, yesterday_done)
        }
        Value::Array(arr) => (arr, Vec::new(), Vec::new()),
        _ => (Vec::new(), Vec::new(), Vec::new()),
    }
}

fn stat_f64(stats: &Value, key: &str) -> f64 {
    match stats.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    }
}

fn stat_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn stat_len(stats: &Value, key: &str) -> usize {
    match stats.get(key) {
        Some(Value::Array(a)) => a.len(),
        Some(Value::Object(m)) => m.len(),
        Some(Value::String(s)) => s.chars().count(),
        _ => 0,
    }
}

pub fn pick_persona(stats: &Value) -> Value {
    let tc = stat_f64(stats, "totalConversations");
    let sc = stat_f64(stats, "searchCount");
    let pc = stat_f64(stats, "projectCount");
    let cr = stat_truthy(stats.get("codeRelated"));
    let tt_len = stat_len(stats, "toolTypesUsed");
    let tm = stat_f64(stats, "totalMessages");
    let ah = stat_f64(stats, "activeHours");

    if tc == 0.0 {
        return json!({"emoji": "😴", "name": "休眠树懒", "desc": "今天还没开始呢"});
    }
    if cr && pc >= 3.0 {
        return json!({"emoji": "🐙", "name": "八爪鱼程序员", "desc": "多线程编码，触手可及每一个 bug"});
    }
    if sc >= 10.0 {
        return json!({"emoji": "🦅", "name": "信息猎鹰", "desc": "锐利的双眼扫过互联网的每一个角落"});
    }
    if tt_len >= 5 {
        return json!({"emoji": "🦊", "name": "瑞士军刀狐", "desc": "十八般武艺样样精通"});
    }
    if ah >= 8.0 {
        return json!({"emoji": "🐺", "name": "耐力狼", "desc": "从早到晚持续战斗"});
    }
    if tm >= 50.0 {
        return json!({"emoji": "🐬", "name": "社交海豚", "desc": "与 AI 交流如鱼得水"});
    }
    if cr {
        return json!({"emoji": "🐍", "name": "代码蟒蛇", "desc": "优雅地缠绕每一个逻辑链条"});
    }
    if tc >= 5.0 {
        return json!({"emoji": "🦋", "name": "话题蝴蝶", "desc": "在不同领域之间优雅穿梭"});
    }
    if tc <= 2.0 && tm <= 10.0 {
        return json!({"emoji": "🐱", "name": "慵懒猫咪", "desc": "高效摸鱼，点到为止"});
    }
    json!({"emoji": "🦉", "name": "智慧猫头鹰", "desc": "深思熟虑，每一次提问都恰到好处"})
}

pub fn op_extract_json_result(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let (streams, tomorrow, yesterday_done) = extract_json_result(text);
    Ok(json!({
        "streams": streams,
        "tomorrow": tomorrow,
        "yesterday_done": yesterday_done,
    }))
}

pub fn op_pick_persona(payload: &Value) -> StudioResult<Value> {
    let stats = payload.get("stats").unwrap_or(&Value::Null);
    Ok(pick_persona(stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_json_result_formats() {
        let (s, t, y) = extract_json_result(
            r#"{"streams": [{"title": "x"}], "tomorrow": ["y"], "yesterday_done": ["z"]}"#,
        );
        assert_eq!(s, vec![json!({"title": "x"})]);
        assert_eq!(t, vec![json!("y")]);
        assert_eq!(y, vec![json!("z")]);

        let (s, t, y) = extract_json_result(
            "Here you go:\n```json\n{\"streams\": [{\"title\": \"a\"}]}\n```\nDone!",
        );
        assert_eq!(s, vec![json!({"title": "a"})]);
        assert!(t.is_empty() && y.is_empty());

        let (s, t, y) = extract_json_result(r#"[{"title": "legacy"}]"#);
        assert_eq!(s, vec![json!({"title": "legacy"})]);
        assert!(t.is_empty() && y.is_empty());

        let (s, _, _) = extract_json_result(
            r#"{"streams": [{"title": "first", "summary": "done"}, {"title": "second""#,
        );
        assert_eq!(s.len(), 2);
        assert_eq!(s[1]["title"], "second");

        let (s, t, y) = extract_json_result(
            r#"{"streams": [{"title": "first", "summary": "done"}, {"title": "secon"#,
        );
        assert!(s.is_empty() && t.is_empty() && y.is_empty());

        let (s, t, y) = extract_json_result("not json at all");
        assert!(s.is_empty() && t.is_empty() && y.is_empty());
    }

    #[test]
    fn test_pick_persona_branches() {
        assert_eq!(
            pick_persona(&json!({"totalConversations": 0}))["name"],
            "休眠树懒"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 3, "codeRelated": true, "projectCount": 4}))
                ["name"],
            "八爪鱼程序员"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 1, "searchCount": 20}))["name"],
            "信息猎鹰"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 5}))["name"],
            "话题蝴蝶"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 2, "totalMessages": 8}))["name"],
            "慵懒猫咪"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 3, "totalMessages": 20}))["name"],
            "智慧猫头鹰"
        );
        // Exercise remaining persona tiers and precedence order
        assert_eq!(
            pick_persona(&json!({
                "totalConversations": 2,
                "toolTypesUsed": ["a", "b", "c", "d", "e"]
            }))["name"],
            "瑞士军刀狐"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 2, "activeHours": 8.0}))["name"],
            "耐力狼"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 2, "totalMessages": 50}))["name"],
            "社交海豚"
        );
        assert_eq!(
            pick_persona(&json!({"totalConversations": 2, "codeRelated": true, "projectCount": 2}))
                ["name"],
            "代码蟒蛇"
        );
        // Precedence: searchCount >= 10 outranks toolTypesUsed >= 5 and activeHours >= 8
        assert_eq!(
            pick_persona(&json!({
                "totalConversations": 2,
                "searchCount": 10,
                "toolTypesUsed": ["a", "b", "c", "d", "e"],
                "activeHours": 12
            }))["name"],
            "信息猎鹰"
        );
        assert_eq!(
            op_pick_persona(&json!({"stats": {"totalConversations": 0}})).unwrap()["name"],
            "休眠树懒"
        );
    }

    #[test]
    fn test_fence_stripping_balanced_blocks_and_repair_controls() {
        assert_eq!(strip_code_fences("```json\n{\"a\": 1}\n```"), "{\"a\": 1}");
        assert_eq!(strip_code_fences("```{\"a\": 1}```"), "{\"a\": 1}");
        assert_eq!(strip_code_fences("  plain  "), "plain");

        // Braces and escaped quotes inside string literals must not break balanced extraction
        let wrapped = r#"Prefix text {"msg": "quote \"} still inside", "ok": true} trailing"#;
        let extracted = first_balanced_block(wrapped).expect("extract balanced block");
        assert_eq!(extracted["msg"], "quote \"} still inside");
        assert_eq!(extracted["ok"], true);

        // Repair flag controls whether truncated JSON is salvaged
        let truncated = r#"{"streams": [{"title": "kept", "count": 3},"#;
        assert_eq!(extract_json(truncated, false), None);
        let repaired = extract_json(truncated, true).expect("repair truncated json");
        assert_eq!(repaired["streams"][0]["title"], "kept");
        assert_eq!(repaired["streams"][0]["count"], 3);

        // Non-array `streams` rejects the whole payload rather than leaking tomorrow/yesterday
        let (s, t, y) = extract_json_result(r#"{"streams": "bad", "tomorrow": ["task"]}"#);
        assert!(s.is_empty() && t.is_empty() && y.is_empty());

        let rpc = op_extract_json_result(&json!({
            "text": r#"{"streams":[{"title":"t"}],"tomorrow":["next"],"yesterday_done":["prev"]}"#
        }))
        .unwrap();
        assert_eq!(rpc["streams"][0]["title"], "t");
        assert_eq!(rpc["tomorrow"], json!(["next"]));
        assert_eq!(rpc["yesterday_done"], json!(["prev"]));
    }
}
