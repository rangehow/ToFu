"""Owned mtskills metadata and bounded binary HTTPS archive transport (Rust-backed validators)."""
from __future__ import annotations

from dataclasses import dataclass, field
from functools import lru_cache
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import tempfile
import time

from lib.automations.errors import AutomationError
from lib.identity import PrincipalContext
from lib.runtime.pinned_helper_source import PinnedHelperSource

_ARCHIVE_BOOTSTRAP = PinnedHelperSource(Path(__file__).with_name('mtskills_archive.mjs'))
_METADATA_BOOTSTRAP = PinnedHelperSource(Path(__file__).with_name('mtskills_metadata.mjs'))


def _call(op, payload, *, sanitize=False):
    from lib.knowledge import _rust_bridge as _rb
    return _rb.call(op, payload, sanitize=sanitize)


@lru_cache(maxsize=1)
def _policy_json():
    return (Path(__file__).resolve().parents[3] / 'contracts/automation_skill_sources_v1.json').read_text()


def source_policy():
    return json.loads(_policy_json())


@dataclass(frozen=True, slots=True)
class OwnedMTSkillsCredential:
    owner_user_id: int
    tenant_id: str | None
    environment: str
    token: str = field(repr=False)

    def require(self, principal):
        if not isinstance(principal, PrincipalContext):
            raise TypeError('Skill source requires PrincipalContext')
        owner = principal.require_owner(context='automated skill source')
        principal.require_scope('skills:read')
        policy = source_policy()
        max_chars = policy['metadata']['maximumCredentialCharacters']
        token_valid = (
            isinstance(self.token, str) and bool(self.token.strip())
            and len(self.token) <= max_chars
            and all(33 <= ord(c) <= 126 for c in self.token))
        res = _call('skills_auto_cli_check_credential_meta', {
            'owner_matches': type(self.owner_user_id) is int and self.owner_user_id == owner,
            'tenant_matches': self.tenant_id == principal.tenant_id,
            'environment': self.environment, 'token_valid': token_valid, 'policy': policy,
        }, sanitize=True)
        if not res['ok']:
            if res.get('error_kind') == 'permission':
                raise PermissionError(res['message'])
            raise AutomationError(res['code'], res['message'])


class MTSkillsCLIError(AutomationError):
    """Orthogonal subprocess observations without remote stderr or secrets."""
    def __init__(self, code, message, *, timed_out=False, cancelled=False,
                 output_limited=False, exit_code=None):
        super().__init__(code, message)
        self.timed_out, self.cancelled = timed_out, cancelled
        self.output_limited, self.exit_code = output_limited, exit_code


def _reject_echoed_secret(value, token):
    pending = [value]
    while pending:
        item = pending.pop()
        if isinstance(item, str) and token in item:
            raise MTSkillsCLIError('skills_provider_response',
                                   'Skill source response contains private credential data')
        if isinstance(item, dict):
            pending.extend(item.keys())
            pending.extend(item.values())
        elif isinstance(item, list):
            pending.extend(item)


def _process_group_live_members(group_id):
    return [Path(p) for p in _call('skills_auto_cli_live_group_members', {'group_id': int(group_id)})]


def _await_process_group_exit(group_id, poll_seconds):
    try:
        os.killpg(group_id, 0)
    except ProcessLookupError:
        return
    while _process_group_live_members(group_id):
        time.sleep(poll_seconds)


class MTSkillsCLI:
    def __init__(self, *, cli_path, node_path, clock=time.monotonic, policy=None, tls_ca_path=None):
        self.cli_path = Path(cli_path).resolve(strict=True)
        self.node_path = Path(node_path).resolve(strict=True)
        if not self.cli_path.is_file() or not self.node_path.is_file():
            raise ValueError('Installed CLI and Node must be regular files')
        self._clock = clock
        self._policy = source_policy() if policy is None else json.loads(json.dumps(policy))
        self._tls_ca = None if tls_ca_path is None else Path(tls_ca_path).resolve(strict=True)
        if self._tls_ca is not None and not self._tls_ca.is_file():
            raise ValueError('Explicit provider CA must be a regular file')

    def search(self, name, *, principal, credential, cancelled=lambda: False):
        validated = _call('skills_auto_cli_validate_search_name',
                          {'name': name, 'policy': self._policy}, sanitize=True)
        if not validated['ok']:
            raise AutomationError(validated['code'], validated['message'])
        value = self._metadata(validated['args'], principal, credential, cancelled)
        extracted = _call('skills_auto_cli_extract_search_result',
                          {'name': name, 'value': value, 'policy': self._policy}, sanitize=True)
        if not extracted['ok']:
            raise AutomationError(extracted['code'], extracted['message'])
        return extracted['result']

    def detail(self, source_id, *, principal, credential, cancelled=lambda: False):
        self._source_id(source_id)
        return self._metadata(['fetchdata', 'detail', source_id], principal, credential, cancelled)

    def download_archive(self, source_id, *, principal, credential, cancelled=lambda: False):
        self._source_id(source_id)
        self._require_credential(principal, credential)
        prepared = _call('skills_auto_cli_prepare_archive_request', {
            'source_id': source_id, 'environment': credential.environment, 'policy': self._policy})
        if not prepared['ok']:
            raise AutomationError(prepared['code'], prepared['message'])
        payload = dict(prepared['request'], token=credential.token)
        try:
            return self._invoke(_ARCHIVE_BOOTSTRAP, payload, cancelled, prepared['limits'], binary=True)
        except MTSkillsCLIError as exc:
            mapped = _call('skills_auto_cli_map_archive_error', {
                'exit_code': exc.exit_code, 'timed_out': exc.timed_out, 'cancelled': exc.cancelled,
                'output_limited': exc.output_limited, 'exit_codes': self._policy['archives']['exitCodes']})
            if mapped.get('mapped'):
                raise MTSkillsCLIError(
                    mapped['code'], mapped['message'], timed_out=mapped['timed_out'],
                    cancelled=mapped['cancelled'], output_limited=mapped['output_limited'],
                    exit_code=mapped['exit_code']) from None
            raise

    def _source_id(self, identity):
        res = _call('skills_auto_cli_validate_source_id',
                    {'source_id': identity, 'policy': self._policy}, sanitize=True)
        if not res['ok']:
            raise AutomationError(res['code'], res['message'])

    def _require_credential(self, principal, credential):
        if not isinstance(credential, OwnedMTSkillsCredential):
            raise TypeError('Skill source requires an owned credential')
        credential.require(principal)
        if os.name != 'posix' or not Path('/proc/self/stat').is_file():
            raise AutomationError('skills_provider_unavailable',
                                  'Installed CLI metadata requires observable Linux process-group containment')

    def _metadata(self, args, principal, credential, cancelled):
        self._require_credential(principal, credential)
        payload = {'cliPath': str(self.cli_path),
                   'args': [*args, '--env', credential.environment], 'token': credential.token}
        value = self._invoke(_METADATA_BOOTSTRAP, payload, cancelled, self._policy['metadata'],
                             binary=False, secret_token=credential.token)
        _reject_echoed_secret(value, credential.token)
        return value

    def _invoke(self, bootstrap, input_value, cancelled, limits, *, binary, secret_token=None):
        payload = json.dumps(input_value).encode()
        with tempfile.TemporaryDirectory(prefix='tofu-mtskills-metadata-') as temporary:
            home = Path(temporary)
            (home / 'tmp').mkdir(mode=0o700)
            (home / 'tokens').mkdir(mode=0o700)
            env = {'PATH': str(self.node_path.parent) + os.pathsep + os.defpath,
                   'HOME': str(home), 'TMPDIR': str(home / 'tmp'),
                   'MTSKILLS_SSO_TOKEN_DIR': str(home / 'tokens'), 'MTSKILLS_DEBUG': '0'}
            if self._tls_ca is not None:
                env['NODE_EXTRA_CA_CERTS'] = str(self._tls_ca)
            with tempfile.TemporaryFile(dir=home) as input_file:
                input_file.write(payload)
                input_file.seek(0)
                try:
                    process = subprocess.Popen(
                        [str(self.node_path), bootstrap.path()], stdin=input_file,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                        cwd=home, env=env, start_new_session=True)
                except OSError:
                    raise MTSkillsCLIError('skills_provider_unavailable',
                                           'Skill source subprocess cannot start') from None
                return self._collect(process, cancelled, limits, binary=binary, secret_token=secret_token)

    def _collect(self, process, cancelled, limits, *, binary, secret_token=None):
        stdout, total = bytearray(), 0
        timed_out = was_cancelled = limited = False
        started = self._clock()
        try:
            with selectors.DefaultSelector() as selector:
                for name, pipe in [('stdout', process.stdout), ('stderr', process.stderr)]:
                    os.set_blocking(pipe.fileno(), False)
                    selector.register(pipe, selectors.EVENT_READ, name)
                while selector.get_map():
                    timed_out = self._clock() - started >= limits['timeoutSeconds']
                    was_cancelled = bool(cancelled())
                    if timed_out or was_cancelled:
                        break
                    for key, _ in selector.select(limits['pollSeconds']):
                        chunk = os.read(key.fileobj.fileno(), 65536)
                        if not chunk:
                            selector.unregister(key.fileobj)
                            continue
                        total += len(chunk)
                        if total > limits['maximumOutputBytes']:
                            limited = True
                            break
                        if key.data == 'stdout':
                            stdout.extend(chunk)
                    if limited:
                        break
                while not (timed_out or was_cancelled or limited):
                    if process.poll() is not None:
                        break
                    timed_out = self._clock() - started >= limits['timeoutSeconds']
                    was_cancelled = bool(cancelled())
                    if not timed_out and not was_cancelled:
                        time.sleep(limits['pollSeconds'])
        finally:
            try:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            finally:
                try:
                    process.wait()
                    _await_process_group_exit(process.pid, limits['pollSeconds'])
                finally:
                    process.stdout.close()
                    process.stderr.close()
        obs = dict(timed_out=timed_out, cancelled=was_cancelled,
                   output_limited=limited, exit_code=process.returncode)
        outcome = _call('skills_auto_cli_classify_collect_outcome', obs)
        if not outcome['ok']:
            raise MTSkillsCLIError(outcome['code'], outcome['message'], **obs)
        if binary:
            return bytes(stdout)
        if secret_token and secret_token.encode('utf-8') in stdout:
            raise MTSkillsCLIError('skills_provider_response',
                                   'Skill source response contains private credential data', **obs)
        try:
            raw_text = stdout.decode('utf-8')
        except UnicodeDecodeError:
            raise MTSkillsCLIError('skills_provider_response',
                                   'Skill source metadata is invalid JSON', **obs) from None
        parsed = _call('skills_auto_cli_parse_closed_json', {'raw_text': raw_text})
        if not parsed['ok']:
            raise MTSkillsCLIError(parsed['code'], parsed['message'], **obs)
        return parsed['value']
