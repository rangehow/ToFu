"""lib/file_reader/_router.py — Extension categories and native-reader dispatch (Rust-backed)."""

import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

IMAGE_EXTENSIONS = {'.png', '.jpg', '.jpeg', '.gif', '.webp', '.bmp'}
PDF_EXTENSIONS = {'.pdf'}
OFFICE_EXTENSIONS = {'.docx', '.doc', '.xlsx', '.xls', '.pptx', '.ppt'}
TEXT_EXTENSIONS = {
    '.txt', '.md', '.markdown', '.csv', '.tsv',
    '.json', '.jsonl', '.xml', '.html', '.htm',
    '.log', '.yaml', '.yml', '.toml', '.ini', '.cfg',
    '.rst', '.tex', '.bib', '.srt', '.vtt',
    '.py', '.js', '.ts', '.java', '.c', '.cpp', '.h', '.hpp',
    '.go', '.rs', '.rb', '.php', '.sh', '.bash', '.zsh',
    '.css', '.scss', '.less', '.sql', '.r', '.m', '.swift',
    '.jsx', '.tsx', '.vue', '.svelte',
}
SUPPORTED_EXTENSIONS = IMAGE_EXTENSIONS | PDF_EXTENSIONS | OFFICE_EXTENSIONS | TEXT_EXTENSIONS
_EXT_MIME = {
    '.png': 'image/png', '.jpg': 'image/jpeg', '.jpeg': 'image/jpeg',
    '.gif': 'image/gif', '.webp': 'image/webp', '.bmp': 'image/bmp',
}


def read_local_file(path: str) -> dict | str:
    """Read a local file and return its content."""
    from ._docs import _read_office, _read_pdf, _read_text
    from ._image import _read_image

    norm = _tail_call('file_reader.normalize_path', {'path': path})
    if norm['stripped_uri']:
        logger.debug('[FileReader] Stripped file:// prefix → %s', norm['path'])
    resolved = os.path.abspath(os.path.expanduser(norm['path']))
    if not os.path.isfile(resolved):
        return f'Error: File not found: {resolved}'

    file_size = os.path.getsize(resolved)
    filename = os.path.basename(resolved)
    info = _tail_call('file_reader.classify_file', {'filename': filename})
    ext, category = info['ext'], info['category']
    logger.info('[FileReader] Reading file: %s (ext=%s, size=%s)',
                resolved, ext, f'{file_size:,}')

    if category == 'image':
        return _read_image(resolved, ext, file_size)
    if category == 'pdf':
        return _read_pdf(resolved, file_size)
    if category == 'office':
        return _read_office(resolved, filename, file_size)
    return _read_text(resolved, filename, file_size)
