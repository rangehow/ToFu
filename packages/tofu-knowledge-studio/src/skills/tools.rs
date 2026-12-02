//! Model-tool schemas for bounded skill progressive disclosure.

use crate::error::StudioResult;
use serde_json::{json, Value};

pub fn tool_schemas() -> Value {
    let search_skills = json!({
        "type": "function",
        "function": {
            "name": "search_skills",
            "description": concat!(
                "Search installed skills and the offline catalog by task need, ",
                "then query ClawHub on demand when online=true. Use this when the ",
                "task needs a workflow absent from <available_skills>, or the user ",
                "asks to find/install skills. Ordinary tasks need no preliminary ",
                "skill search. Prefer installed matches; catalog listings are not ",
                "loaded instructions. Send only a short capability phrase\u{2014}never secrets, ",
                "code, or user data. Results contain exact ids; never invent one."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 160,
                        "description": "Short capability or workflow needed.",
                    },
                    "online": {
                        "type": "boolean",
                        "default": true,
                        "description": concat!(
                            "Allow this explicit search call to contact the public ",
                            "ClawHub registry. No online catalog is preloaded."
                        ),
                    },
                },
                "required": ["query"],
            },
        },
    });

    let load_skill = json!({
        "type": "function",
        "function": {
            "name": "load_skill",
            "description": concat!(
                "Load the whole installed skill guide and its ",
                "resource manifest. An empty manifest means instruction-only: do ",
                "not invent skill:// paths. Call it before using a matching ",
                "workflow. A skill is guidance only and grants no permissions."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "skill_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 128,
                        "description": "Exact installed skill id.",
                    },
                },
                "required": ["skill_id"],
            },
        },
    });

    let read_skill_resource = json!({
        "type": "function",
        "function": {
            "name": "read_skill_resource",
            "description": concat!(
                "Read a complete UTF-8 resource (or suffix at cursor) ",
                "using an opaque skill:// path listed by load_skill. Do not ",
                "convert workspace file paths into skill:// URIs. Binary, ",
                "oversized, symlinked, or escaping paths are rejected."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "skill_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 128,
                    },
                    "resource": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 512,
                        "description": concat!(
                            "Package-relative path or skill://<id>/<path> from ",
                            "load_skill. Never a workspace file path."
                        ),
                    },
                    "cursor": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                    },
                },
                "required": ["skill_id", "resource"],
            },
        },
    });

    let request_skill_install = json!({
        "type": "function",
        "function": {
            "name": "request_skill_install",
            "description": concat!(
                "Request installation of one exact verified catalog match from ",
                "search_skills. Manual mode requires user confirmation; Auto mode ",
                "authorizes verified installation, up to three attempts per task. ",
                "Successful installation also loads its whole guide. It never ",
                "runs bundled scripts. Do not call for unavailable entries."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "catalog_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 128,
                        "description": "Exact available catalog_id from search_skills.",
                    },
                    "source_revision": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 128,
                        "description": concat!(
                            "Exact source_revision from search_skills. Required ",
                            "for online matches; omit only for a sealed offline ",
                            "catalog entry that did not show one."
                        ),
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "default": "global",
                    },
                    "overwrite": {
                        "type": "boolean",
                        "default": false,
                        "description": "Replace the same installed id if present.",
                    },
                    "reason": {
                        "type": "string",
                        "maxLength": 500,
                        "description": concat!(
                            "Why this skill materially improves the current task; ",
                            "shown in the confirmation dialog."
                        ),
                    },
                },
                "required": ["catalog_id", "reason"],
            },
        },
    });

    json!({
        "SEARCH_SKILLS_TOOL": search_skills,
        "LOAD_SKILL_TOOL": load_skill,
        "READ_SKILL_RESOURCE_TOOL": read_skill_resource,
        "REQUEST_SKILL_INSTALL_TOOL": request_skill_install,
        "SKILL_TOOL_NAMES": [
            "search_skills",
            "load_skill",
            "read_skill_resource",
            "request_skill_install",
        ],
    })
}

pub fn op_tools_spec(_payload: &Value) -> StudioResult<Value> {
    Ok(tool_schemas())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_schemas_complete() {
        let spec = tool_schemas();
        assert_eq!(
            spec["SEARCH_SKILLS_TOOL"]["function"]["parameters"]["properties"]["query"]
                ["maxLength"],
            160
        );
        assert_eq!(spec["LOAD_SKILL_TOOL"]["function"]["name"], "load_skill");
        assert_eq!(
            spec["READ_SKILL_RESOURCE_TOOL"]["function"]["name"],
            "read_skill_resource"
        );
        assert_eq!(
            spec["REQUEST_SKILL_INSTALL_TOOL"]["function"]["name"],
            "request_skill_install"
        );
        assert_eq!(spec["SKILL_TOOL_NAMES"].as_array().unwrap().len(), 4);
    }
}
