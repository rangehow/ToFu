"""Carry one run's request-scoped model-routing authority to its descendants."""

from __future__ import annotations

from .domain import ModelRoutingError
from .repository import OwnerBoundary, RepositoryPort

KEY = "_requestRoutingAuthority"


class RequestRoutingAuthority:
    """The repository and owner boundary that admitted one run's routes."""

    __slots__ = ("repository", "boundary")

    def __init__(self, repository: RepositoryPort, boundary: OwnerBoundary) -> None:
        self.repository = repository
        self.boundary = boundary

    def __copy__(self) -> "RequestRoutingAuthority":
        return self

    def __deepcopy__(self, memo) -> "RequestRoutingAuthority":
        return self


def bind_request_routing_authority(task: dict, repository: RepositoryPort, boundary: OwnerBoundary) -> None:
    task[KEY] = RequestRoutingAuthority(repository, boundary)


def share_request_routing_authority(parent: dict, carrier: dict) -> None:
    authority = parent.get(KEY)
    if authority is not None:
        carrier[KEY] = authority


def request_routing_repository(carrier: dict, boundary: OwnerBoundary) -> RepositoryPort | None:
    authority = carrier.get(KEY)
    if authority is None:
        return None
    if authority.boundary != boundary:
        raise ModelRoutingError("child principal is outside its run's model-routing authority", kind="model_route_unavailable")
    return authority.repository


__all__ = [
    "RequestRoutingAuthority", "bind_request_routing_authority",
    "request_routing_repository", "share_request_routing_authority",
]
