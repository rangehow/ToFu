"""Encrypted Responses state provenance; a private sidecar marker (Rust-backed)."""

from lib.llm._rust_bridge import call as _rust_call

STATE_ORIGIN_TYPE = 'tofu_state_origin'


def _is_marker(item) -> bool:
    return bool(_rust_call("replay_is_state_origin_marker", {"item": item}))


def _carries_encrypted_state(items) -> bool:
    return bool(_rust_call("replay_carries_encrypted_state", {"items": list(items or ())}))


def stamp_state_origin(message, deployment_id, *, lineage: str = '') -> bool:
    """Name ``deployment_id`` as the minting route of ``message``'s state."""
    if not isinstance(message, dict) or not isinstance(deployment_id, str) or not deployment_id:
        return False
    items = message.get('_responses_items')
    if not isinstance(items, list):
        return False
    res = _rust_call("replay_stamp_state_origin", {
        "message": {"_responses_items": items},
        "deployment_id": deployment_id,
        "lineage": lineage if isinstance(lineage, str) else "",
    })
    if not res.get("changed"):
        return False
    message['_responses_items'] = res["message"]["_responses_items"]
    return True


def responses_state_origins(body_or_messages) -> frozenset:
    """Deployments that minted encrypted state these messages still replay."""
    messages = (body_or_messages.get('messages')
                if isinstance(body_or_messages, dict) else body_or_messages)
    if not messages:
        return frozenset()
    slim = [
        {"_responses_items": m.get("_responses_items")}
        if isinstance(m, dict) and isinstance(m.get("_responses_items"), list)
        else {}
        for m in messages
    ]
    origins = _rust_call("replay_responses_state_origins", {"body_or_messages": slim})
    return frozenset(origins)


__all__ = ['STATE_ORIGIN_TYPE', 'responses_state_origins', 'stamp_state_origin']
