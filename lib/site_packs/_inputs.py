"""Project step-owned numeric inputs into the operation's public JSON schema (Rust-backed)."""

from lib.server_boot._tail_bridge import call as _tail_call


def walk_steps(steps):
    return iter(_tail_call('site_packs.walk_steps', {'steps': list(steps or ())}))


def prepare_steps(steps) -> tuple[dict, ...]:
    return tuple(_tail_call('site_packs.prepare_steps', {'steps': list(steps or ())}))


def operation_input_schema(authored: dict, steps) -> dict:
    return _tail_call('site_packs.operation_input_schema', {
        'authored': authored,
        'steps': list(steps or ()),
    })


def parameter_value(step, params, field: str) -> int:
    return _tail_call('site_packs.parameter_value', {
        'step': step,
        'params': params or {},
        'field': field,
    }, sanitize=True, strict=False)
