"""BOM-marked text files are text, not binary, and decode without a BOM char."""

import pytest

pytestmark = pytest.mark.unit

TEXT = 'Hello 世界\nsecond line\n'

_CASES = [
    ('utf-8', b'\xef\xbb\xbf'),
    ('utf-16-le', b'\xff\xfe'),
    ('utf-16-be', b'\xfe\xff'),
    ('utf-32-le', b'\xff\xfe\x00\x00'),
    ('utf-32-be', b'\x00\x00\xfe\xff'),
]


@pytest.mark.parametrize('encoding,prefix', _CASES)
def test_bom_marked_text_is_readable(tmp_path, encoding, prefix):
    from lib.file_reader import read_local_file

    path = tmp_path / 'bom.txt'
    path.write_bytes(prefix + TEXT.encode(encoding))

    result = read_local_file(str(path))
    assert 'appears to be binary' not in result
    assert result.split('\n\n', 1)[1] == TEXT
