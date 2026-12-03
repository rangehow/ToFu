"""Owned rg/walk discovery fallback negotiation with Rust plan encoding."""
from . import outline
from ._native_stream import _close_and_retire


def negotiate(image, root, deadline, cancellation, limits, *, channel_type, retire, check):
    check(deadline, cancellation)
    process, channel = image.start_rg(root), None
    try:
        channel = channel_type(process, deadline, cancellation)
        process.stdin.close()
        output = bytearray()
        while part := channel.read_output():
            if len(output) + len(part) > limits.path_bytes:
                raise ValueError('repository rg discovery exceeds caller path budget')
            output.extend(part)
        channel.finish(native_status=False)
        ignore_dirs = None if process.returncode in (0, 1) else sorted(__import__('lib.project_mod.config', fromlist=('IGNORE_DIRS',)).IGNORE_DIRS)
        return outline.b64decode(outline._call('rm_build_discovery_fallback_plan', {'output_b64': outline.b64encode(bytes(output)).decode('ascii'), 'returncode': process.returncode, 'ignore_dirs': ignore_dirs, 'depth_limit': outline._WALK_DEPTH_LIMIT, 'file_limit': outline._FILE_DISCOVERY_LIMIT, 'request_bytes': limits.request_bytes}))
    finally:
        _close_and_retire(channel, process, retire, 'rg channel close: ')
