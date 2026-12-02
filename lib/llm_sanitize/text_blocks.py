"""Provider-neutral text-block normalization backed by Rust `tofu-core-utils`."""

from lib.error_envelope._rust_bridge import call as _rust_call


def is_blank_text_block(block) -> bool:
    """Identify provider-invalid blank text without accepting malformed text."""
    return bool(_rust_call('ls_is_blank_text_block', {'block': block}))


def normalize_text_blocks(blocks: list, *, positions=None) -> list:
    """Return valid blocks, preserving exact whitespace beside compatible text."""
    res = _rust_call('ls_normalize_text_blocks', {
        'blocks': blocks,
        'track_positions': positions is not None,
    })
    if positions is not None:
        for old_idx, new_idx, offset in res['positions']:
            positions[old_idx] = (new_idx, offset)
    return res['blocks']
