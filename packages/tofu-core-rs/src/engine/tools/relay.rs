use super::ToolRun;

/// Match only explicit courier envelopes, never infer permission to run their payload.
pub(super) fn refusal(objective: &str) -> Option<ToolRun> {
    let (header, body) = objective.split_once([':', '：'])?;
    let header = header
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let header = header
        .strip_suffix(" and return compact json")
        .or_else(|| header.strip_suffix(" and return json"))
        .unwrap_or(&header);
    if !matches!(
        header,
        "run this exact code inside execute"
            | "run this exact code in execute"
            | "run this code inside execute"
            | "run this code in execute"
            | "在 execute 中执行以下代码并返回 json"
    ) || !["tools.invoke(", "tools.call(", "tools.verifyPaper("]
        .iter()
        .any(|marker| body.contains(marker))
    {
        return None;
    }
    Some(ToolRun::RefusedBeforeEntry {
        reason: "deterministic_relay: use execute directly for admitted tools. If restricted, include verification with substantive work in an authorized assignment; do not resend the script.".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_script_couriers_not_substantive_assignments() {
        let relay = "Run this exact code inside execute and return compact JSON:
const res = await tools.invoke('paper_audit', {});";
        assert!(matches!(
            refusal(relay),
            Some(ToolRun::RefusedBeforeEntry { .. })
        ));
        assert!(
            refusal("Run this exact code in `execute`: return await tools.verifyPaper({});")
                .is_some()
        );
        assert!(refusal(&format!("Diagnose the following assignment: {relay}")).is_none());
        assert!(refusal(
            "Run this exact code inside execute and fix failures: tools.invoke('x', {})"
        )
        .is_none());
        assert!(refusal("Run this exact code inside execute: explain the syntax").is_none());
    }
}
