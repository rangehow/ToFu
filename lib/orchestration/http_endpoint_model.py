"""Typed value object for one orchestration HTTP endpoint."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True, slots=True)
class OrchestrationHttpEndpoint:
    route: str
    method: str
    response_contract: str
    path_args: tuple[tuple[str, int], ...] = ()
    query_args: tuple[tuple[str, int], ...] = ()
    body_args: tuple[tuple[str, int], ...] = ()
    body_arg: int | None = None
    request_options_arg: int | None = None
    write_operation: str = ''
    write_version_arg: int | None = None
    write_contract_arg: int | None = None

    @property
    def query_fields(self) -> tuple[str, ...]: return tuple(f for f, _ in self.query_args)

    @property
    def path_fields(self) -> tuple[str, ...]: return tuple(f for f, _ in self.path_args)

    def as_dict(self) -> dict[str, object]:
        result: dict[str, object] = {
            'route': self.route, 'method': self.method, 'responseContract': self.response_contract,
        }
        for key, val in (('pathArgs', self.path_args), ('queryArgs', self.query_args), ('bodyArgs', self.body_args)):
            if val:
                result[key] = dict(val)
        for key, val in (
            ('bodyArg', self.body_arg), ('requestOptionsArg', self.request_options_arg),
            ('writeVersionArg', self.write_version_arg), ('writeContractArg', self.write_contract_arg),
        ):
            if val is not None:
                result[key] = val
        if self.write_operation:
            result['writeOperation'] = self.write_operation
        return result


__all__ = ['OrchestrationHttpEndpoint']
