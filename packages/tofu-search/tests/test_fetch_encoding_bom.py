"""BOM-declared HTML bytes decode before charset heuristics."""

import pytest

from tofu_search.fetch.html_extract import extract_html_text
from tofu_search.fetch.utils import _decode_bytes

pytestmark = pytest.mark.unit

SOURCE = (
    '<html><head><title>Encoding</title></head><body><article>'
    '<h1>Hello 世界</h1><p>' + 'Reliable extraction. ' * 40 + '</p>'
    '</article></body></html>'
)

_CASES = [
    ('utf-8', b'\xef\xbb\xbf'),
    ('utf-16', b''),
    ('utf-16-le', b'\xff\xfe'),
    ('utf-16-be', b'\xfe\xff'),
    ('utf-32', b''),
    ('utf-32-le', b'\xff\xfe\x00\x00'),
    ('utf-32-be', b'\x00\x00\xfe\xff'),
]


@pytest.mark.parametrize('encoding,prefix', _CASES)
def test_bom_encoded_html_decodes_without_mojibake(encoding, prefix):
    raw = prefix + SOURCE.encode(encoding)
    decoded = _decode_bytes(raw, None)
    assert decoded == SOURCE

    text = extract_html_text(decoded, 0, 'https://example.com/page')
    assert 'Hello 世界' in text
