"""Stable application-error contract for orchestration service boundaries."""

from __future__ import annotations


class OrchestrationServiceError(RuntimeError):
    def public_fields(self) -> dict[str, object]: return {}


class DefinitionServiceError(OrchestrationServiceError): pass
class AuthoringServiceError(OrchestrationServiceError): pass
class RunServiceError(OrchestrationServiceError): pass
class HumanGateServiceError(OrchestrationServiceError): pass
class RuntimeMutationError(OrchestrationServiceError): pass


class RuntimeStartError(OrchestrationServiceError):
    def __init__(self, message: str, *, run_id: str = ''):
        super().__init__(message)
        self.run_id = str(run_id or '')

    def public_fields(self) -> dict[str, object]:
        if not self.run_id:
            return {}
        from lib.orchestration.runtime_wire_contracts import project_runtime_start
        return {'start': project_runtime_start(self.run_id, 'durable')}


class RunRecoveryError(OrchestrationServiceError):
    def __init__(self, message: str, *, not_found: bool = False):
        super().__init__(message)
        self.not_found = not_found


__all__ = [
    'OrchestrationServiceError', 'DefinitionServiceError', 'AuthoringServiceError',
    'RunServiceError', 'HumanGateServiceError', 'RuntimeStartError',
    'RunRecoveryError', 'RuntimeMutationError',
]
