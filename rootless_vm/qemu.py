"""QEMU TCG discovery and a real, fail-closed runtime preflight."""

from __future__ import annotations

import functools
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .host_paths import private_temporary_root


def _isolated_subprocess_env() -> dict[str, str]:
    """Return a deterministic environment with no inherited credentials."""
    temporary = str(private_temporary_root())
    return {
        "PATH": os.defpath, "LANG": "C", "LC_ALL": "C",
        "TMPDIR": temporary, "TMP": temporary, "TEMP": temporary, "ROOTLESS_VM_TMPDIR": temporary,
    }


class QemuUnavailableError(RuntimeError):
    """Raised when a verified TCG-capable QEMU runtime is unavailable."""


def _preflight_timeout() -> float:
    raw = os.environ.get("TOFU_QMP_START_TIMEOUT_SEC", "8")
    return float(_rust_call("rootless_vm_qemu_preflight_timeout", {"raw": raw})["timeout"])


@dataclass(frozen=True)
class PreflightReport:
    ok: bool
    qemu_path: str
    version: tuple[int, int, int]
    accelerators: tuple[str, ...]
    qmp_version: tuple[int, int, int]
    uid: int
    effective_capabilities: str
    seccomp_mode: int | None
    no_new_privileges: bool
    host_confinement: bool
    qemu_sandbox: bool
    user_network: bool

    def to_dict(self) -> dict[str, object]:
        return asdict(self)


def _resolve_executable(value: str | os.PathLike[str] | None, env_value: str | None, env_name: str, default_name: str) -> Path:
    candidate = str(value or env_value or default_name).strip()
    which_resolved = shutil.which(candidate) if candidate else None
    return Path(_rust_call("rootless_vm_qemu_resolve_executable", {"candidate": candidate, "which_resolved": which_resolved, "env_name": env_name, "home": str(Path.home())})["path"])


def _read_process_security(pid: int) -> tuple[str, int | None, bool]:
    res = _rust_call("rootless_vm_qemu_read_process_security", {"pid": pid})
    return str(res["caps"]), (int(res["seccomp"]) if res["seccomp"] is not None else None), bool(res["no_new_privileges"])


def _qmp_request(stream, command: str, request_id: str) -> dict:
    stream.write((json.dumps({"execute": command, "id": request_id}) + "\n").encode())
    stream.flush()
    while True:
        res = _rust_call(
            "rootless_vm_qemu_qmp_validate",
            {"kind": "response", "line": stream.readline().decode("utf-8", errors="replace"), "command": command, "request_id": request_id},
        )
        if res["matched"]:
            return dict(res["response"])


@dataclass(frozen=True)
class QemuRuntime:
    """Paths to QEMU system emulation tools (TCG-only, fail-closed)."""

    qemu: Path
    qemu_img: Path | None = None
    unshare: Path | None = None
    egress_bridge: Path | None = None

    @classmethod
    def discover(cls, qemu: str | os.PathLike[str] | None = None, qemu_img: str | os.PathLike[str] | None = None) -> "QemuRuntime":
        qemu_path = _resolve_executable(qemu, os.environ.get("ROOTLESS_VM_QEMU"), "ROOTLESS_VM_QEMU", "qemu-system-x86_64")
        try:
            image_path = _resolve_executable(qemu_img, os.environ.get("ROOTLESS_VM_QEMU_IMG"), "ROOTLESS_VM_QEMU_IMG", "qemu-img")
        except QemuUnavailableError:
            image_path = None
        unshare_val = os.environ.get("ROOTLESS_VM_UNSHARE") or shutil.which("unshare")
        unshare_path = Path(unshare_val).expanduser().resolve() if unshare_val and Path(unshare_val).expanduser().is_file() else None
        bridge_val = os.environ.get("ROOTLESS_VM_EGRESS_BRIDGE")
        bridge_cand = Path(bridge_val).expanduser() if bridge_val else qemu_path.with_name("rootless-egress-bridge")
        bridge_path = bridge_cand.resolve() if bridge_cand.is_file() and os.access(bridge_cand, os.X_OK) else None
        return cls(qemu=qemu_path, qemu_img=image_path, unshare=unshare_path, egress_bridge=bridge_path)

    def version(self) -> tuple[int, int, int]:
        res = subprocess.run([str(self.qemu), "--version"], capture_output=True, text=True, timeout=10, check=False, env=_isolated_subprocess_env())
        v = _rust_call("rootless_vm_qemu_parse_version", {"returncode": res.returncode, "stdout": res.stdout, "stderr": res.stderr})["version"]
        return int(v[0]), int(v[1]), int(v[2])

    def accelerators(self) -> tuple[str, ...]:
        res = subprocess.run([str(self.qemu), "-accel", "help"], capture_output=True, text=True, timeout=10, check=False, env=_isolated_subprocess_env())
        return tuple(_rust_call("rootless_vm_qemu_parse_accelerators", {"returncode": res.returncode, "stdout": res.stdout, "stderr": res.stderr})["accelerators"])

    def _run_probe(self, kind: str) -> bool:
        plan = _rust_call("rootless_vm_qemu_probe_plan", {"kind": kind, "qemu": str(self.qemu)})
        res = subprocess.run(plan["argv"], input=plan["stdin"], capture_output=True, text=True, timeout=5, check=False, env=_isolated_subprocess_env())
        return bool(_rust_call("rootless_vm_qemu_parse_probe", {"kind": kind, "returncode": res.returncode, "stdout": res.stdout})["ok"])

    @functools.lru_cache(maxsize=16)  # noqa: B019
    def supports_sandbox(self) -> bool:
        return self._run_probe("sandbox")

    @functools.lru_cache(maxsize=16)  # noqa: B019
    def supports_user_network(self) -> bool:
        return self._run_probe("user_network")

    @functools.lru_cache(maxsize=16)  # noqa: B019
    def supports_host_confinement(self) -> bool:
        if self.unshare is None:
            return False
        root = Path(tempfile.mkdtemp(prefix="rootless-vm-jail-probe-", dir=private_temporary_root()))
        root.chmod(0o700)
        try:
            plan = _rust_call("rootless_vm_qemu_probe_plan", {"kind": "host_confinement", "unshare": str(self.unshare), "python_executable": sys.executable, "launcher": str(Path(__file__).with_name("qemu_launcher.py").resolve()), "root": str(root)})
            res = subprocess.run(plan["argv"], capture_output=True, text=True, timeout=10, check=False, env=_isolated_subprocess_env())
            return bool(_rust_call("rootless_vm_qemu_parse_probe", {"kind": "host_confinement", "returncode": res.returncode, "stdout": res.stdout})["ok"])
        except (OSError, subprocess.TimeoutExpired):
            return False
        finally:
            shutil.rmtree(root, ignore_errors=True)

    def preflight(self, *, timeout: float | None = None) -> PreflightReport:
        timeout = _preflight_timeout() if timeout is None else timeout
        if os.geteuid() == 0 or os.getuid() == 0:
            raise QemuUnavailableError("host root execution is forbidden; run as an ordinary user")
        version, accelerators = self.version(), self.accelerators()
        qemu_sandbox, user_network, host_confinement = self.supports_sandbox(), self.supports_user_network(), self.supports_host_confinement()
        if not qemu_sandbox:
            raise QemuUnavailableError("QEMU cannot launch with its seccomp sandbox; refusing unsafe runtime")
        if not host_confinement:
            raise QemuUnavailableError("unprivileged user/net/PID namespace confinement is unavailable")
        probe_dir = Path(tempfile.mkdtemp(prefix="rootless-vm-preflight-", dir=private_temporary_root()))
        probe_dir.chmod(0o700)
        qmp_path = probe_dir / "qmp.sock"
        command = _rust_call("rootless_vm_qemu_probe_plan", {"kind": "preflight", "python_executable": sys.executable, "launcher": str(Path(__file__).with_name("qemu_launcher.py").resolve()), "probe_dir": str(probe_dir), "qemu": str(self.qemu), "qmp_path": str(qmp_path)})["argv"]
        try:
            process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, start_new_session=True, env=_isolated_subprocess_env())
        except BaseException:
            shutil.rmtree(probe_dir, ignore_errors=True)
            raise
        deadline = time.monotonic() + timeout
        caps, seccomp, no_new_privileges = "", None, False
        try:
            while not qmp_path.is_socket():
                if process.poll() is not None:
                    raise QemuUnavailableError(f"QEMU TCG exited during preflight: {(process.stderr.read() if process.stderr else '').strip()}")
                if time.monotonic() >= deadline:
                    raise QemuUnavailableError("timed out waiting for QEMU QMP socket")
                time.sleep(0.025)
            caps, seccomp, no_new_privileges = _read_process_security(process.pid)
            _rust_call("rootless_vm_qemu_qmp_validate", {"kind": "validate_security", "seccomp": seccomp, "no_new_privileges": no_new_privileges})
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                client.settimeout(max(0.1, deadline - time.monotonic()))
                client.connect(str(qmp_path))
                stream = client.makefile("rwb", buffering=0)
                greeting_line = stream.readline().decode("utf-8", errors="replace")
                _qmp_request(stream, "qmp_capabilities", "capabilities")
                status = _qmp_request(stream, "query-status", "status")["return"]
                qv = _rust_call("rootless_vm_qemu_qmp_validate", {"kind": "greeting_and_status", "greeting_line": greeting_line, "status": status})["qmp_version"]
                qmp_version = (int(qv[0]), int(qv[1]), int(qv[2]))
                _qmp_request(stream, "quit", "quit")
            process.wait(timeout=max(0.1, deadline - time.monotonic()))
            if process.returncode:
                raise QemuUnavailableError(f"QEMU preflight exited {process.returncode}: {(process.stderr.read() if process.stderr else '').strip()}")
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=2)
            if process.stderr:
                process.stderr.close()
            shutil.rmtree(probe_dir, ignore_errors=True)
        return PreflightReport(
            ok=True, qemu_path=str(self.qemu), version=version, accelerators=accelerators,
            qmp_version=qmp_version, uid=os.geteuid(), effective_capabilities=caps,
            seccomp_mode=seccomp, no_new_privileges=no_new_privileges,
            host_confinement=host_confinement, qemu_sandbox=qemu_sandbox, user_network=user_network,
        )
