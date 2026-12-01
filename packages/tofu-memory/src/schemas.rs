//! Canonical memory tool schemas and prompt injection texts.
//!
//! Single Rust authority shared by `tofu-engine`, `tofu-front-host`,
//! `lib/memory/tools.py`, and `lib/memory/injection.py`.

use serde_json::{json, Map, Value};

use crate::contracts::{
    MEMORY_BODY_MAX_CHARS, MEMORY_DESCRIPTION_MAX_CHARS, MEMORY_ID_MAX_CHARS,
    MEMORY_MERGE_MAX_ITEMS, MEMORY_NAME_MAX_CHARS, MEMORY_POINTER_MAX_CHARS, MEMORY_RECORD_AS_NEW,
    MEMORY_SEARCH_MODES, MEMORY_SEARCH_QUERY_MAX_CHARS, MEMORY_STATUSES, MEMORY_STATUS_REASONS,
    MEMORY_TAG_MAX_CHARS, MEMORY_TAG_MAX_ITEMS, MEMORY_TRIGGER_MAX_CHARS, MEMORY_VERDICTS,
};

const TRIGGER_DESCRIPTION: &str =
    "The situation in which this lesson applies, as it looks before the fix is \
known: the kind of request or work, files/commands/tools involved, and the \
symptom or exact error text. Not the cause or fix.";

pub const MEMORY_ACCUMULATION_INSTRUCTIONS: &str = r#"<memory_accumulation>
You have memory management tools to maintain a reusable knowledge base across sessions:
- `search_memories` — Search your memories by keyword (BM25). Call this when you suspect a project-specific convention or past lesson applies.
- `create_memory` — Save a NEW memory (accumulated experience).
- `update_memory` — Update an EXISTING memory's content, description, or tags.
- `delete_memory` — Remove an outdated or incorrect memory.
- `merge_memories` — Combine multiple overlapping/related memories into one consolidated memory.

Installed skill packages (if any) are listed in the `<available_skills>` block —
they are instruction GUIDES, a different thing from memories. Load one with
`load_skill` when the task matches its description. Memory tools cannot
modify skill packages (they are user-managed).

**When to SEARCH memories (narrow triggers):**
- You suspect this exact project has an established convention you don't remember (style, naming, architecture).
- You're about to redo something the user has previously corrected you on in this project.
- You're hitting a tricky bug AND it feels like one you might have logged before.

**When NOT to search memories (use other tools instead):**
- The user mentions a local file path or directory → use `read_files`, `find_files`, or `run_command` with a plain `ls`. Don't search memory for it.
- The user asks about an external project, library, product, or service (e.g. claude-code, openclaw, citadel) → use `web_search` and/or inspect the local copy with project read/search tools. Memory is unlikely to have it.
- General coding / API knowledge questions → answer from training, or `web_search` for fresh info.
- A relevant `<relevant_memories>` block was already prefetched and injected this turn → it's already done; don't re-search the same topic.

**When to CREATE a memory:**
1. A project convention was verified in repository evidence.
2. A recurring failure pattern has a confirmed root cause and fix.
3. A tool/API quirk was reproduced or documented and will matter again.

**Never store as memory:** user identity, user preferences, a one-off task,
conversation summaries, speculative reasoning, or a transcript of how you solved
the current problem. Durable user-specific facts belong to My Context; only the
post-turn context learner manages that store.

Guidelines:
- Keep each memory focused on ONE topic.
- Use `scope='project'` for project-specific, `scope='global'` for general patterns.
- Don't duplicate — search first, then create/update/merge as needed.
- Don't ask permission — manage memories quietly when relevant.

**Description quality is critical** — per-turn prefetch ranks metadata only;
  `search_memories` also considers a bounded body prefix. The description is shown
  verbatim in injected evidence. Write ONE dense, specific
  sentence (~120 chars) that front-loads the concrete trigger words someone would search
  for: the symptom, the symbol / file name, and the fix or rule. Vague summaries
  ("fixes a bug") are useless for retrieval. Don't pad to a fixed length — pack signal.

**Body structure** — write the body as skimmable Markdown, not a conversation recap.
  A reliable skeleton (adapt section names as the topic needs):
    ## Symptom / Why   — what goes wrong and how to recognise it
    ## Fix / What      — the concrete change, with `file:line` and code / commands
    ## Guardrail       — the rule to follow next time, plus any test that covers it
</memory_accumulation>"#;

pub const MEMORY_ACCUMULATION_INSTRUCTIONS_COMPACT: &str = r#"<memory_accumulation>
You have memory tools: search_memories (keyword search), create/update/delete/merge_memories.
Use search_memories when you suspect this project has an established convention or past lesson that applies.
Don't use it as a generic discovery step: if the user mentions a local path use read_files/find_files or run_command with plain ls;
if they ask about an external project/library use web_search. A `<relevant_memories>` block, when present,
already surfaces likely-relevant memories — don't re-search the same topic.
Proactively save a memory only for verified, reusable project conventions,
confirmed failure patterns, or reproduced/documented tool/API quirks. Never save
user identity/preferences, one-off requests, chat summaries, speculative model
reasoning, or a solution transcript; user-specific facts belong to My Context.
Keep each memory focused on ONE topic; write a dense ~120-char description that
front-loads trigger words (symptom, symbol/file, fix) — it's the primary search signal —
and a skimmable Markdown body (e.g. Symptom/Why → Fix/What → Guardrail).
Use scope='project' or 'global'.
</memory_accumulation>"#;

pub const MEMORY_CONTEXT_HINT: &str = "You have accumulated memories available. \
A `<relevant_memories>` block is auto-injected when prefetch finds matches; \
call search_memories(query) only when you specifically suspect a past project \
convention or logged lesson applies (not as a generic discovery step).";

pub fn build_memory_context_hint(available: bool) -> Option<&'static str> {
    if available {
        Some(MEMORY_CONTEXT_HINT)
    } else {
        None
    }
}

pub fn create_memory_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "create_memory",
            "description": concat!(
                "Save a verified reusable lesson: project convention, ",
                "reproduced failure/root cause/fix, or documented tool/API quirk. ",
                "Never store secrets (refused), personal details about anyone, ",
                "identity/preferences (use My Context), one-off ",
                "requests, chat summaries, speculation, reasoning, or transcripts. ",
                "When existing lessons match, the first call writes nothing and shows them; ",
                "call again with repeat_of."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_DESCRIPTION_MAX_CHARS,
                        "description": concat!(
                            "Write first: dense sentence front-loading searchable ",
                            "symptom, symbol/file, and verified fix/rule; drives ",
                            "search and prefetch."
                        ),
                    },
                    "trigger": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_TRIGGER_MAX_CHARS,
                        "description": TRIGGER_DESCRIPTION,
                    },
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_NAME_MAX_CHARS,
                        "description": "Short descriptive title."
                    },
                    "body": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_BODY_MAX_CHARS,
                        "description": concat!(
                            "Concise Markdown: context, reusable rule/fix, and ",
                            "verification evidence; no chat/reasoning recap."
                        ),
                    },
                    "tags": {
                        "type": "array",
                        "maxItems": MEMORY_TAG_MAX_ITEMS,
                        "uniqueItems": true,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MEMORY_TAG_MAX_CHARS,
                        },
                        "description": "Optional category tags."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "description": concat!(
                            "global applies across projects; project only to the ",
                            "current project. Default: project"
                        ),
                    },
                    "repeat_of": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_ID_MAX_CHARS,
                        "description": format!(
                            "Your decision after the matching lessons were shown: \
                             \"{MEMORY_RECORD_AS_NEW}\" records a new lesson; a shown lesson's \
                             id records that this mistake happened again despite it: your \
                             complete text becomes its new version and its repeat count rises."
                        ),
                    }
                },
                "required": ["description", "trigger", "name", "body"],
                "additionalProperties": false,
            }
        }
    })
}

pub fn update_memory_tool() -> Value {
    let mut sup_props = Map::new();
    for key in ["item_id", "conversation_id", "turn_id", "at", "evidence"] {
        sup_props.insert(
            key.to_string(),
            json!({
                "type": "string",
                "minLength": 1,
                "maxLength": MEMORY_POINTER_MAX_CHARS,
            }),
        );
    }
    json!({
        "type": "function",
        "function": {
            "name": "update_memory",
            "description": concat!(
                "Correct or extend an existing memory. A new name, description, trigger or body ",
                "is saved as a new version that supersedes this one (the old stays as ",
                "history; the result names the new id); tags change in place. When you ",
                "verified a lesson is wrong or replaced, set status=disproved or superseded ",
                "with status_reason and superseded_by instead of deleting it. verdict ",
                "alone records what your run showed about a lesson; it settles when a ",
                "reviewer accepts your result."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "maxLength": MEMORY_DESCRIPTION_MAX_CHARS,
                        "description": concat!(
                            "Write first: one dense sentence front-loading symptom, ",
                            "symbol/file, and verified fix/rule for search/prefetch."
                        ),
                    },
                    "memory_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_ID_MAX_CHARS,
                        "description": "ID from search_memories or <relevant_memories>.",
                    },
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_NAME_MAX_CHARS,
                        "description": "New title."
                    },
                    "body": {
                        "type": "string",
                        "maxLength": MEMORY_BODY_MAX_CHARS,
                        "description": "New complete Markdown body; replaces the old body."
                    },
                    "trigger": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_TRIGGER_MAX_CHARS,
                        "description": format!("New trigger: {TRIGGER_DESCRIPTION}"),
                    },
                    "tags": {
                        "type": "array",
                        "maxItems": MEMORY_TAG_MAX_ITEMS,
                        "uniqueItems": true,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MEMORY_TAG_MAX_CHARS,
                        },
                        "description": "Complete replacement tag list."
                    },
                    "status": {
                        "type": "string",
                        "enum": MEMORY_STATUSES,
                        "description": concat!(
                            "disproved or superseded needs status_reason and ",
                            "superseded_by; active restores the lesson."
                        ),
                    },
                    "status_reason": {
                        "type": "string",
                        "enum": MEMORY_STATUS_REASONS,
                    },
                    "superseded_by": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": Value::Object(sup_props),
                        "description": concat!(
                            "Exactly one of: {item_id} of the replacing memory; the ",
                            "owner Turn {conversation_id, turn_id, at}; or {evidence}: ",
                            "what you verified, e.g. a command and its result."
                        ),
                    },
                    "verdict": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["result", "evidence"],
                        "properties": {
                            "result": {"type": "string", "enum": MEMORY_VERDICTS},
                            "evidence": {
                                "type": "string",
                                "minLength": 1,
                                "maxLength": MEMORY_POINTER_MAX_CHARS,
                            },
                        },
                        "description": concat!(
                            "Project Workers only, with no other change: your run confirmed ",
                            "or contradicted this lesson; evidence is the command and result. ",
                            "Accepted, it makes the lesson verified or disproved."
                        ),
                    }
                },
                "required": ["memory_id"],
                "additionalProperties": false,
            }
        }
    })
}

pub fn delete_memory_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "delete_memory",
            "description": "Delete an obsolete, incorrect, or duplicate memory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "memory_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_ID_MAX_CHARS,
                        "description": "Memory ID to delete."
                    }
                },
                "required": ["memory_id"],
                "additionalProperties": false,
            }
        }
    })
}

pub fn merge_memory_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "merge_memories",
            "description": concat!(
                "Consolidate 2–32 overlapping memories, then delete originals. ",
                "Use when one replacement is clearer; deletion failures are reported."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "memory_ids": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": MEMORY_MERGE_MAX_ITEMS,
                        "uniqueItems": true,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MEMORY_ID_MAX_CHARS,
                        },
                        "description": "Unique source memory IDs."
                    },
                    "description": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_DESCRIPTION_MAX_CHARS,
                        "description": concat!(
                            "Write first: dense sentence front-loading merged search ",
                            "triggers and the verified rule."
                        ),
                    },
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_NAME_MAX_CHARS,
                        "description": "Merged memory title."
                    },
                    "trigger": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_TRIGGER_MAX_CHARS,
                        "description": TRIGGER_DESCRIPTION,
                    },
                    "body": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_BODY_MAX_CHARS,
                        "description": "Complete consolidated Markdown body."
                    },
                    "tags": {
                        "type": "array",
                        "maxItems": MEMORY_TAG_MAX_ITEMS,
                        "uniqueItems": true,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MEMORY_TAG_MAX_CHARS,
                        },
                        "description": "Merged tags; omit to union source tags."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "description": "Destination scope. Default: project"
                    }
                },
                "required": ["memory_ids", "description", "trigger", "name", "body"],
                "additionalProperties": false,
            }
        }
    })
}

pub fn search_memories_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "search_memories",
            "description": concat!(
                "Read-only memory lookup. mode=lessons (default): durable project/global ",
                "lessons, when a convention or past fix may apply. mode=owner: what Tofu ",
                "knows about the owner and why: every My Context item (active, needs ",
                "confirmation, superseded) plus matching lessons, including disproved ones, ",
                "each with its trust class (owner-stated, verified, inferred, disproved) and ",
                "provenance. memory_id instead of query: one item's full text, provenance, ",
                "supersession chain and the Turns of this conversation that used it. Not for ",
                "local files (read/find/run_command), external facts (web) or skills ",
                "(load_skill)."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_SEARCH_QUERY_MAX_CHARS,
                        "description": concat!(
                            "Keywords: a symptom, symbol/file, fix or rule; in owner ",
                            "mode, the preference or belief in question."
                        ),
                    },
                    "mode": {
                        "type": "string",
                        "enum": MEMORY_SEARCH_MODES,
                        "default": "lessons",
                        "description": "lessons (default) or owner.",
                    },
                    "memory_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MEMORY_ID_MAX_CHARS,
                        "description": concat!(
                            "An item id from search results, <relevant_memories> or a ",
                            "citation; returns that item and why it is believed."
                        ),
                    },
                },
                "required": [],
                "additionalProperties": false,
            }
        }
    })
}

pub fn all_memory_tools() -> Vec<Value> {
    vec![
        create_memory_tool(),
        update_memory_tool(),
        delete_memory_tool(),
        merge_memory_tool(),
        search_memories_tool(),
    ]
}

pub fn memory_tool_names() -> Vec<&'static str> {
    vec![
        "create_memory",
        "update_memory",
        "delete_memory",
        "merge_memories",
        "search_memories",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_five_canonical_tools() {
        let tools = all_memory_tools();
        assert_eq!(tools.len(), 5);
        assert_eq!(tools[0]["function"]["name"], "create_memory");
        assert_eq!(tools[4]["function"]["name"], "search_memories");
        assert!(build_memory_context_hint(true).is_some());
        assert!(build_memory_context_hint(false).is_none());
    }
}
