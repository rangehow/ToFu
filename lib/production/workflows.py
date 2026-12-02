"""Fixed, inspectable agent-tool workflows over the production stage owner (Rust-backed)."""
from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass, replace

from lib.production.stages import Stage, run_independent_stages, run_stages
from lib.runtime._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class WorkflowNode:
    """One fixed node; model work is contained within its trusted callback."""

    stage: Stage
    execution: str
    output_schema: dict


@dataclass(frozen=True)
class AgentToolWorkflow:
    """An authored sequence, never a model-supplied executable graph."""

    name: str
    version: str
    nodes: tuple[WorkflowNode, ...]
    mode: str = 'sequence'

    def _raw_definition(self) -> dict:
        rows = []
        for node in self.nodes:
            stage = node.stage
            if not callable(stage.run) or (stage.gate is not None and not callable(stage.gate)):
                raise ValueError(f'workflow node {stage.name} requires callable bindings')
            rows.append({
                'name': stage.name, 'execution': node.execution,
                'output_schema': deepcopy(node.output_schema),
                'gate': stage.gate is not None, 'retry': stage.retry,
                'resumable': stage.resumable,
                'checkpoint_version': stage.checkpoint_version,
                'resume_ttl_s': stage.resume_ttl_s,
            })
        return {'schema_version': 'tofu.agent-tool-workflow/v1', 'name': self.name,
                'version': self.version, 'mode': self.mode, 'nodes': rows}

    def describe(self) -> dict:
        try:
            return _rust_call('production.workflows.describe',
                              {'definition': self._raw_definition()}, strict=True)['definition']
        except ValueError:
            raise
        except Exception as exc:
            raise ValueError(f'invalid agent-tool workflow: {exc}') from exc

    @property
    def digest(self) -> str:
        return _rust_call('production.workflows.describe',
                          {'definition': self._raw_definition()}, strict=True)['digest']


def _contract_gate(schema: dict, gate):
    def validate(ctx, artifact):
        try:
            errors = _rust_call('production.workflows.validate_output',
                                {'schema': schema, 'artifact': artifact}, strict=True)
        except (TypeError, ValueError):
            return ['output contract: artifact must be finite JSON']
        if errors:
            return errors
        return list(gate(ctx, artifact) or []) if gate is not None else []
    return validate


def run_workflow(workflow: AgentToolWorkflow, ctx: dict, *, state_path: str,
                 emit=None, abort_check=None, abort_exceptions: tuple = (),
                 dependent_stage_names: tuple[str, ...] = ()) -> dict:
    try:
        compiled = _rust_call('production.workflows.compile', {
            'definition': workflow._raw_definition(),
            'has_dependent_stage_names': bool(dependent_stage_names),
        }, strict=True)
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError(f'invalid agent-tool workflow: {exc}') from exc
    stages = [
        replace(node.stage, checkpoint_contract=contract,
                gate=_contract_gate(row['output_schema'], node.stage.gate))
        for node, row, contract in zip(
            workflow.nodes, compiled['definition']['nodes'], compiled['contracts'], strict=True)
    ]
    if emit is not None:
        try:
            emit(compiled['event'])
        except Exception:
            from lib.log import get_logger
            get_logger(__name__).debug('workflow event delivery failed', exc_info=True)
    if workflow.mode == 'independent':
        return run_independent_stages(
            stages, ctx, state_path=state_path, emit=emit,
            dependent_stage_names=dependent_stage_names,
            abort_check=abort_check, abort_exceptions=abort_exceptions)
    return run_stages(stages, ctx, state_path=state_path, emit=emit,
                      abort_check=abort_check, abort_exceptions=abort_exceptions)
