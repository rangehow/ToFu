//! Shared validation at the tool, private Home relay and device boundaries.
use serde_json::Value;
use std::sync::OnceLock;

pub fn clear_consent(settings: &mut serde_json::Map<String, Value>) {
    settings.remove("desktopEnabled");
    settings.remove("desktopControlEnabled");
}

pub fn permitted(conversation: &str, settings: &serde_json::Map<String, Value>) -> bool {
    settings.get("desktopControlEnabled") == Some(&Value::Bool(true))
        && crate::desktop_device_waits::permits_ordinary_desktop_conversation(
            conversation,
            settings,
        )
}

pub fn schema() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let mut contract: Value = serde_json::from_str(include_str!(
            "../../../contracts/desktop_node_v1.schema.json"
        ))
        .expect("desktop node contract parses");
        contract["$defs"]["DesktopStep"].take()
    })
}

pub fn valid_digest(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate shape and wire types here. The node checks its actual screen bounds
/// and platform key map before injecting any events.
pub fn validate(params: &Value) -> Result<&str, &'static str> {
    let action = params["action"].as_str().ok_or("missing desktop action")?;
    let shape = schema()["oneOf"]
        .as_array()
        .ok_or("missing desktop action schema")?
        .iter()
        .find(|s| s["properties"]["action"]["const"] == action)
        .ok_or("unknown desktop action")?;
    if shape["required"]
        .as_array()
        .ok_or("missing desktop action requirements")?
        .iter()
        .any(|key| key.as_str().and_then(|field| params.get(field)).is_none())
    {
        return Err("missing desktop action field");
    }
    for (name, value) in params.as_object().ok_or("expected desktop action")? {
        if shape["properties"].get(name).is_none() {
            return Err("unexpected desktop action field");
        }
        let nonempty = |s: &Value| s.as_str().is_some_and(|s| !s.is_empty());
        let valid = match name.as_str() {
            "action" => true,
            "frame_id" => value.as_str().is_some_and(valid_digest),
            "text" => nonempty(value),
            "keys" => value
                .as_array()
                .is_some_and(|keys| !keys.is_empty() && keys.iter().all(nonempty)),
            "button" => schema()["properties"]["button"]["enum"]
                .as_array()
                .ok_or("missing desktop button schema")?
                .contains(value),
            "amount" => value
                .as_i64()
                .is_some_and(|n| n != 0 && i16::try_from(n).is_ok()),
            "x" | "y" | "x1" | "x2" | "y1" | "y2" => {
                value.as_u64().is_some_and(|n| i32::try_from(n).is_ok())
            }
            _ => false,
        };
        if !valid {
            return Err("invalid desktop action field");
        }
    }
    Ok(action)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn desktop_step_accepts_only_exact_action_shapes() {
        let frame = "d".repeat(64);
        assert_eq!(validate(&json!({"action":"observe"})), Ok("observe"));
        for (action, mut fields) in [
            ("click", json!({"x":1,"y":2,"button":"right"})),
            ("doubleclick", json!({"x":0,"y":0})),
            ("moveto", json!({"x":1,"y":1})),
            ("scroll", json!({"x":1,"y":1,"amount":-1})),
            ("drag", json!({"x1":1,"y1":0,"x2":1,"y2":3})),
            ("type", json!({"text":"你好"})),
            ("hotkey", json!({"keys":["ctrl","s"]})),
        ] {
            fields["action"] = json!(action);
            assert!(validate(&fields).is_err());
            fields["frame_id"] = json!(frame);
            assert_eq!(validate(&fields), Ok(action));
            fields["scale"] = json!(2);
            assert!(validate(&fields).is_err());
        }
        for bad in [
            json!({"action":"observe","frame_id":frame}),
            json!({"action":"hotkey","keys":[],"frame_id":frame}),
            json!({"action":"click","frame_id":frame,"x":1.5,"y":1}),
            json!({"action":"type","frame_id":"x","text":"a"}),
            json!({"action":"scroll","frame_id":frame,"amount":0,"x":1,"y":1}),
            json!({"action":"doubleclick","frame_id":frame,"button":"right","x":1,"y":1}),
        ] {
            assert!(validate(&bad).is_err());
        }
    }
}
