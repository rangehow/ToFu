"""Isolated complete image decoding; no application storage or admission quota."""

from __future__ import annotations

import hashlib
import io
import os
import sys

from lib.error_envelope._rust_bridge import call as _call

WORKER_FLAG = '--artifact-image-worker'
MIMES = {'PNG': 'image/png', 'JPEG': 'image/jpeg', 'WEBP': 'image/webp', 'GIF': 'image/gif'}


def inspect_image(data):
    from PIL import Image
    Image.MAX_IMAGE_PIXELS = None
    if not data:
        raise ValueError('Image missing')
    with Image.open(io.BytesIO(data)) as image:
        width, height, frames = image.size[0], image.size[1], getattr(image, 'n_frames', 1)
        info = _call('art_image_build_info', {
            'format': image.format, 'width': int(width), 'height': int(height),
            'frames': int(frames), 'size_bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest(),
        })
        image.verify()
    with Image.open(io.BytesIO(data)) as image:
        for frame in range(frames):
            image.seek(frame)
            image.load()
    return info


def binary_stream(name, mode):
    stream = getattr(sys, name)
    if stream is not None:
        return stream.buffer
    if os.name != 'nt':
        return os.fdopen(os.dup(0 if name == 'stdin' else 1), mode)
    import ctypes
    from ctypes import wintypes
    import msvcrt
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.GetStdHandle.argtypes, kernel.GetStdHandle.restype = [wintypes.DWORD], wintypes.HANDLE
    handle = kernel.GetStdHandle(-10 if name == 'stdin' else -11)
    if not handle or handle == ctypes.c_void_p(-1).value:
        raise OSError('Image worker inherited handle unavailable')
    flag = (os.O_RDONLY if mode == 'rb' else os.O_WRONLY) | os.O_BINARY
    return os.fdopen(msvcrt.open_osfhandle(int(handle), flag), mode)


def main(arguments=None):
    args = sys.argv[1:] if arguments is None else arguments
    if len(args) != 1:
        return 2
    try:
        from lib.paper.builds.pdf_validation_limits import bind_parent_lifetime
        bind_parent_lifetime(int(args[0]))
        env = _call('art_image_worker_envelope', {'ok': True, 'info': inspect_image(binary_stream('stdin', 'rb').read())})
    except Exception as diagnostic_error:
        print('main failed:', type(diagnostic_error).__name__, file=sys.stderr)
        env = _call('art_image_worker_envelope', {'ok': False})
    output = binary_stream('stdout', 'wb')
    output.write(env['json'].encode('utf-8'))
    output.flush()
    return int(env['exit_code'])


if __name__ == '__main__':
    raise SystemExit(main())
