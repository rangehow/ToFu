"""Translation prompt + tag wrappers."""

from lib.knowledge import _rust_bridge


def _build_translate_prompt(target, source=''):
    """Build the system prompt for translation."""
    return _rust_bridge.call('translate_build_prompt', {'target': target, 'source': source})


def _wrap_for_translation(text):
    """Wrap text in <translate> tags."""
    return _rust_bridge.call('translate_wrap_for_translation', {'text': text})


def _strip_notranslate_tags(text):
    """Strip <notranslate>/<nt> wrapper tags, keeping inner content."""
    return _rust_bridge.call('translate_strip_notranslate_tags', {'text': text})
