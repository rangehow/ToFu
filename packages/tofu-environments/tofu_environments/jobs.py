"""Batch compute workflow: scoped plans, at-most-once submission and readback.

Embeddings supply the existing CAS repository and an actor-bound JobProvider.
No transport, credential discovery, thread or network work occurs on import.
"""
from __future__ import annotations
from typing import Protocol
from .contracts import Actor, EnvironmentError, _rpc, _rpc_json


class JobProvider(Protocol):
    def validate_job(self, actor: Actor, spec: dict, *, operation_id: str) -> dict: ...
    def submit_job(self, actor: Actor, spec: dict, operation_id: str, admission: dict) -> dict: ...
    def job_status(self, actor: Actor, reference: dict, operation_id: str) -> dict: ...
    def reconcile_job(self, actor: Actor, record: dict) -> dict | None: ...
    def cancel_job(self, actor: Actor, reference: dict, operation_id: str) -> None: ...
    def read_job_output(self, actor: Actor, reference: dict, operation_id: str, name: str): ...


def validate_job_spec(spec):
    return _rpc_json('environments.job_validate_spec', {'spec': spec})


def validate_reference(value):
    try:
        return _rpc('environments.job_validate_reference', {'value': value})
    except (ValueError, TypeError, RecursionError) as exc:
        raise EnvironmentError('provider_protocol', 'Typed job reference required', uncertain=True) from exc


class JobService:
    def __init__(self, repository, resolve_provider):
        self.repository, self.resolve_provider = repository, resolve_provider

    def catalog(self, actor: Actor, provider_id: str) -> dict:
        """Read bounded capabilities without a durable claim or allocation."""
        if not isinstance(provider_id, str) or not 0 < len(provider_id) <= 64:
            raise EnvironmentError('invalid_provider', 'Bounded provider identifier required')
        provider = self.resolve_provider(actor, provider_id)
        reader = getattr(provider, 'compute_catalog', None)
        if not callable(reader):
            raise EnvironmentError('catalog_unsupported', 'Provider has no compute catalog capability')
        result = reader(actor)
        try:
            return _rpc('environments.job_validate_catalog', {'provider_id': provider_id, 'result': result})
        except (ValueError, TypeError, RecursionError) as exc:
            raise EnvironmentError('catalog_invalid', 'Provider catalog failed bounded contract validation') from exc

    def plan(self, actor, provider_id, spec, request_id):
        prep = _rpc_json('environments.job_plan_record', {
            'mode': 'prepare', 'request_id': request_id, 'provider_id': provider_id,
            'spec': spec, 'scope': actor.scope,
        })
        clean, operation_id = prep['clean_spec'], prep['operation_id']
        provider = self.resolve_provider(actor, provider_id)
        built = _rpc_json('environments.job_plan_record', {
            'mode': 'build', 'scope': actor.scope, 'project_root': actor.project_root,
            'provider_id': provider_id, 'operation_id': operation_id, 'clean_spec': clean,
            'admission': provider.validate_job(actor, clean, operation_id=operation_id),
        })
        digest, record = built['plan_hash'], built['record']
        old = self.repository.get(actor, operation_id)
        if old:
            if old['value']['plan_hash'] != digest:
                raise EnvironmentError('request_conflict', 'Request already names another job plan')
            return self._view(old['value'])
        try:
            self.repository.put(actor, operation_id, record, 0)
        except EnvironmentError as exc:
            if exc.code != 'conflict':
                raise
            old = self.repository.get(actor, operation_id)
            if not old or old['value']['plan_hash'] != digest:
                raise
            record = old['value']
        return self._view(record)

    def _load_record(self, actor, operation_id):
        """Load and validate owned durable state without constructing a provider."""
        row = self.repository.get(actor, operation_id)
        if not row:
            raise EnvironmentError('not_found', 'No job in this owner scope')
        record = _rpc_json('environments.job_verify_record', {
            'record': row['value'], 'operation_id': operation_id,
            'scope': actor.scope, 'project_root': actor.project_root,
        })
        return row['version'], record

    def submit(self, actor, operation_id, plan_hash, authorize, *, before_submit=None):
        version, record = self._load_record(actor, operation_id)
        if plan_hash != record['plan_hash'] or not authorize(actor, plan_hash):
            raise EnvironmentError('approval_required', 'Exact job plan authorization required')
        if record['phase'] != 'planned':
            return self._view(record)
        plan = record['plan']
        provider = self.resolve_provider(actor, plan['provider'])
        claimed = _rpc_json('environments.job_transition_submit', {
            'mode': 'claim', 'record': record,
            'revalidated_admission': provider.validate_job(actor, plan['spec'], operation_id=operation_id),
        })['record']
        if before_submit is not None and before_submit() is False:
            raise EnvironmentError('submission_aborted', 'Submission is no longer admitted')
        try:
            self.repository.put(actor, operation_id, claimed, version)
        except EnvironmentError as exc:
            if exc.code != 'conflict':
                raise
            _, record = self._load_record(actor, operation_id)
            return self._view(record)
        outcome, guard_error = {}, None
        _, latest = self._load_record(actor, operation_id)
        try:
            if latest.get('cancellation'):
                raise EnvironmentError('submission_aborted', 'Cancellation requested before physical submit')
            if before_submit is not None and before_submit() is False:
                raise EnvironmentError('submission_aborted', 'Submission is no longer admitted')
        except BaseException as exc:
            guard_error = exc
            outcome = {'phase': 'failed', 'error': 'submission_aborted'}
        else:
            try:
                _, latest = self._load_record(actor, operation_id)
                if latest.get('cancellation'):
                    raise EnvironmentError('submission_aborted', 'Cancellation requested before physical submit')
                try:
                    if before_submit is not None and before_submit() is False:
                        raise EnvironmentError('submission_aborted', 'Submission is no longer admitted')
                except BaseException as exc:
                    guard_error = exc
                    outcome = {'phase': 'failed', 'error': 'submission_aborted'}
                if guard_error is not None:
                    raise EnvironmentError('submission_aborted', 'Submission is no longer admitted')
                ref = validate_reference(provider.submit_job(actor, plan['spec'], operation_id, plan['admission']))
                outcome = _rpc('environments.job_transition_submit', {'mode': 'outcome', 'reference': ref})
            except Exception as exc:
                outcome = _rpc('environments.job_transition_submit', {
                    'mode': 'outcome',
                    'error': {
                        'is_env_error': isinstance(exc, EnvironmentError),
                        'uncertain': getattr(exc, 'uncertain', True),
                        'code': getattr(exc, 'code', 'external_outcome_unknown'),
                    },
                })
        version, record = self._load_record(actor, operation_id)
        while record['phase'] in {'submitting', 'uncertain'} and record['reference'] is None:
            record.update(outcome)
            try:
                self.repository.put(actor, operation_id, record, version)
                break
            except EnvironmentError as exc:
                if exc.code != 'conflict':
                    raise
                version, record = self._load_record(actor, operation_id)
        if guard_error is not None:
            raise guard_error
        return self._view(record)

    def cancel(self, actor, operation_id, plan_hash, authorize):
        version, record = self._load_record(actor, operation_id)
        if plan_hash != record['plan_hash'] or not authorize(actor, plan_hash):
            raise EnvironmentError('approval_required', 'Exact job cancellation authorization required')
        while True:
            step = _rpc('environments.job_transition_cancel', {'record': record, 'plan_hash': plan_hash})
            if step['action'] == 'return':
                return self._view(step['record'])
            if step['action'] == 'progress':
                break
            try:
                self.repository.put(actor, operation_id, step['record'], version)
                break
            except EnvironmentError as exc:
                if exc.code != 'conflict':
                    raise
                version, record = self._load_record(actor, operation_id)
                if record['plan_hash'] != plan_hash:
                    raise EnvironmentError('approval_required', 'Cancellation plan changed') from exc
        return self.progress_cancellation(actor, operation_id)

    def progress_cancellation(self, actor, operation_id):
        """Advance only a recorded exact-plan cancellation; never grant new authority."""
        version, record = self._load_record(actor, operation_id)
        step = _rpc('environments.job_transition_progress_cancel', {'mode': 'claim', 'record': record})
        if step['action'] == 'noop':
            return self._view(step['record'])
        provider = self.resolve_provider(actor, record['plan']['provider'])
        record, previous = step['record'], step['previous']
        try:
            claimed = self.repository.put(actor, operation_id, record, version)
        except EnvironmentError as exc:
            if exc.code != 'conflict':
                raise
            _, record = self._load_record(actor, operation_id)
            return self._view(record)
        try:
            provider.cancel_job(actor, record['reference'], operation_id)
        except Exception as exc:
            record = _rpc('environments.job_transition_progress_cancel', {
                'mode': 'settle_error', 'record': record, 'previous': previous,
                'rejected': isinstance(exc, EnvironmentError) and not exc.uncertain,
                'code': getattr(exc, 'code', 'cancel_outcome_unknown'),
            })['record']
        try:
            self.repository.put(actor, operation_id, record, claimed['version'])
        except EnvironmentError as exc:
            if exc.code != 'conflict':
                raise
            _, record = self._load_record(actor, operation_id)
        return self._view(record)

    def inspect(self, actor, operation_id):
        """Read owned durable state without resolving or calling a provider."""
        return self._view(self._load_record(actor, operation_id)[1])

    def reconcile_reference(self, actor, operation_id):
        """Recover an owned reference without a subsequent provider status read."""
        version, record = self._load_record(actor, operation_id)
        if record['phase'] in {'submitting', 'uncertain'}:
            provider = self.resolve_provider(actor, record['plan']['provider'])
            reference = provider.reconcile_job(actor, record)
            if reference is None:
                return self._view(record)
            record = _rpc('environments.job_reconcile_reference', {
                'record': record, 'reference': validate_reference(reference),
            })['record']
            try:
                self.repository.put(actor, operation_id, record, version)
            except EnvironmentError as exc:
                if exc.code != 'conflict':
                    raise
                _, record = self._load_record(actor, operation_id)
        return self._view(record)

    def status(self, actor, operation_id):
        self.reconcile_reference(actor, operation_id)
        version, record = self._load_record(actor, operation_id)
        if record['phase'] in {'queued', 'running', 'cancelling', 'cancel_uncertain'}:
            provider = self.resolve_provider(actor, record['plan']['provider'])
            res = _rpc_json('environments.job_status_transition', {
                'record': record, 'snapshot': provider.job_status(actor, record['reference'], operation_id),
            })
            if not res['changed']:
                return self._view(res['record'])
            record = res['record']
            try:
                self.repository.put(actor, operation_id, record, version)
            except EnvironmentError as exc:
                if exc.code != 'conflict':
                    raise
                _, record = self._load_record(actor, operation_id)
        return self._view(record)

    def collect(self, actor, operation_id, destination):
        """Read owned outputs into a private new directory; seal durable receipts."""
        import os
        import uuid
        from contextlib import nullcontext
        from .job_files import OutputDirectory
        version, record = self._load_record(actor, operation_id)
        if record['phase'] != 'succeeded':
            raise EnvironmentError('job_not_succeeded', 'Collect requires proven successful job exit')
        provider = self.resolve_provider(actor, record['plan']['provider'])
        scope = nullcontext(destination) if isinstance(destination, OutputDirectory) else OutputDirectory(destination)
        with scope as root:
            name = 'compute-result-' + uuid.uuid4().hex
            os.mkdir(name, mode=0o700, dir_fd=root.fd)
            try:
                with root.child([name]) as staging:
                    return self._collect_pinned(actor, operation_id, version, record, provider, staging)
            except BaseException:
                with root.cleanup_child(name):
                    raise

    def _collect_pinned(self, actor, operation_id, version, record, provider, staging):
        import hashlib
        import os
        limit = record['plan']['spec']['limits']['result_bytes']
        parsed = _rpc('environments.job_validate_outputs_receipt',
                      {'mode': 'paths', 'outputs': record['plan']['spec']['outputs']})
        total, receipts = 0, []
        for item in parsed:
            digest, size = hashlib.sha256(), 0
            with staging.child(item['parent_parts'], create=True) as parent:
                fd = os.open(item['file_name'], os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                             0o600, dir_fd=parent.fd)
            with os.fdopen(fd, 'wb') as output:
                for chunk in provider.read_job_output(actor, record['reference'], operation_id, item['name']):
                    if not isinstance(chunk, bytes) or len(chunk) > 1048576:
                        raise EnvironmentError('provider_protocol', 'Output chunks must be bytes of at most 1 MiB')
                    total += len(chunk)
                    if total > limit:
                        raise EnvironmentError('result_limit', 'Collected output exceeds approved result-byte bound')
                    output.write(chunk)
                    digest.update(chunk)
                    size += len(chunk)
                output.flush()
                os.fsync(output.fileno())
            receipts.append({'name': item['name'], 'bytes': size, 'sha256': digest.hexdigest()})
        finalized = _rpc('environments.job_validate_outputs_receipt', {
            'mode': 'finalize', 'record': record, 'receipts': receipts, 'operation_id': operation_id,
            'directory': str(staging.path), 'total_bytes': total, 'durable': self.repository.durable,
        })
        self.repository.put(actor, operation_id, finalized['record'], version)
        return finalized['result']

    def _view(self, record):
        return _rpc_json('environments.job_view', {'record': record, 'durable': self.repository.durable})
