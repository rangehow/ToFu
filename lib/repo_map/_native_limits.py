"""Native stream byte bounds validated in Rust (`tofu-core-utils`)."""
from collections.abc import Mapping
from dataclasses import dataclass
import sys

from . import outline


def source_read_minimum():
    return int(outline._call('rm_source_read_minimum', {'max_source_bytes': outline._MAX_SOURCE_BYTES, 'max_ref_bytes': outline._MAX_REF_BYTES}))


@dataclass(frozen=True)
class StreamLimits:
    path_bytes: int
    request_bytes: int
    file_frame_bytes: int
    source_read_bytes: int

    @classmethod
    def from_launch_policy(cls, launch_policy):
        is_map = isinstance(launch_policy, Mapping)
        return cls(*outline._call('rm_limits_from_launch_policy', {'is_mapping': is_map, 'capacity': launch_policy.get('frame_maximum') if is_map else None, 'sys_maxsize': sys.maxsize, 'max_source_bytes': outline._MAX_SOURCE_BYTES, 'max_ref_bytes': outline._MAX_REF_BYTES}, sanitize=True))

    def __post_init__(self):
        outline._call('rm_validate_stream_limits', {'path_bytes': self.path_bytes, 'request_bytes': self.request_bytes, 'file_frame_bytes': self.file_frame_bytes, 'source_read_bytes': self.source_read_bytes, 'sys_maxsize': sys.maxsize, 'max_source_bytes': outline._MAX_SOURCE_BYTES, 'max_ref_bytes': outline._MAX_REF_BYTES}, sanitize=True)

    def arguments(self):
        return self.path_bytes, self.request_bytes, self.file_frame_bytes, self.source_read_bytes
