"""Ephemeral QEMU session construction with conservative host exposure."""

from __future__ import annotations

import fcntl
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import uuid
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .egress_proxy import EgressProxy
from .guest_agent import GuestAgent, GuestAgentError
from .host_paths import _host_path_context
from .loopback_service import LoopbackServiceRelay
from .qemu import QemuRuntime, QemuUnavailableError, _isolated_subprocess_env, _qmp_request
from .unix_socket import connect_unix_socket

_MARKER = ".rootless-vm-session.json"
_FICLONE = 0x40049409
_CONTROL_PLANE_GUEST_HOST = "10.0.2.101"


def qmp_start_timeout_sec() -> float:
    raw = os.environ.get("TOFU_QMP_START_TIMEOUT_SEC", "15")
    return float(_rust_call("rootless_vm_session_qmp_start_timeout", {"raw": raw})["timeout"])


def _private_clone(source: Path, target: Path, mode: int) -> None:
    """Create a distinct reflink/copy so a jailed process cannot alter source."""
    source = source.resolve(strict=True)
    target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with source.open("rb") as incoming, target.open("xb") as outgoing:
        try:
            fcntl.ioctl(outgoing.fileno(), _FICLONE, incoming.fileno())
        except OSError:
            incoming.seek(0)
            outgoing.seek(0)
            outgoing.truncate()
            shutil.copyfileobj(incoming, outgoing, length=4 * 1024 * 1024)
    target.chmod(mode)


class NetworkMode(str, Enum):
    NONE = "none"
    PUBLIC = "public"


@dataclass(frozen=True)
class LoopbackServiceForward:
    """One harness-owned guest endpoint mapped to a fixed host loopback port."""

    name: str
    guest_port: int
    host_port: int
    guest_host: str = _CONTROL_PLANE_GUEST_HOST
    maximum_bytes: int = 2 * 1024**3
    maximum_connections: int = 16

    def validate(self) -> None:
        _rust_call("rootless_vm_session_validate_loopback_forward", asdict(self), sanitize=True)


def _private_state_root(path: Path) -> Path:
    return Path(_rust_call("rootless_vm_session_private_state_root", {**_host_path_context(), "path": os.fspath(path), "cwd": os.getcwd()})["path"])


@dataclass(frozen=True)
class SandboxSpec:
    runtime: QemuRuntime
    state_root: Path
    base_disk: Path | None = None
    kernel: Path | None = None
    initrd: Path | None = None
    kernel_append: str = "console=ttyS0"
    memory_mib: int = 1024
    cpus: int = 2
    disk_virtual_size_gib: int | None = None
    read_only_images: tuple[Path, ...] = ()
    network: NetworkMode = NetworkMode.NONE
    loopback_services: tuple[LoopbackServiceForward, ...] = ()
    egress_max_bytes: int = 4 * 1024**3
    egress_global_concurrency: int = 16
    require_qemu_sandbox: bool = True
    virtual_time_shift: int | None = None
    disk_prepare_timeout_sec: float = 300.0

    def validate(self) -> None:
        services_list = [asdict(s) if isinstance(s, LoopbackServiceForward) else None for s in self.loopback_services] if isinstance(self.loopback_services, tuple) else []
        pre = _rust_call(
            "rootless_vm_session_validate_spec_pre",
            {
                "euid": os.geteuid(), "uid": os.getuid(), "network_is_enum": isinstance(self.network, NetworkMode),
                "network": self.network.value if isinstance(self.network, NetworkMode) else str(self.network),
                "egress_max_bytes": self.egress_max_bytes, "egress_global_concurrency": self.egress_global_concurrency,
                "loopback_services_is_tuple": isinstance(self.loopback_services, tuple), "loopback_services": services_list,
            },
            sanitize=True,
        )
        has_restricted = bool(pre["has_restricted_network"])
        supports_user_net = self.runtime.supports_user_network() if has_restricted else True
        supports_sandbox = self.runtime.supports_sandbox() if (self.require_qemu_sandbox and supports_user_net) else True
        supports_confinement = self.runtime.supports_host_confinement() if (self.require_qemu_sandbox and supports_user_net and supports_sandbox) else True
        _rust_call(
            "rootless_vm_session_validate_spec_post",
            {
                "has_restricted_network": has_restricted, "require_qemu_sandbox": self.require_qemu_sandbox,
                "supports_user_network": supports_user_net, "supports_sandbox": supports_sandbox,
                "supports_host_confinement": supports_confinement, "has_egress_bridge": self.runtime.egress_bridge is not None,
                "has_qemu_img": self.runtime.qemu_img is not None, "memory_mib": self.memory_mib, "cpus": self.cpus,
                "virtual_time_shift": self.virtual_time_shift,
                "disk_prepare_timeout_sec": self.disk_prepare_timeout_sec if type(self.disk_prepare_timeout_sec) in (int, float) else None,
                "base_disk": os.fspath(self.base_disk) if self.base_disk is not None else None,
                "kernel": os.fspath(self.kernel) if self.kernel is not None else None,
                "initrd": os.fspath(self.initrd) if self.initrd is not None else None,
                "read_only_images": [os.fspath(img) for img in self.read_only_images],
                "disk_virtual_size_gib": self.disk_virtual_size_gib, "home": str(Path.home()),
            },
            sanitize=True,
        )


class SandboxSession:
    """One disposable VM whose only writable disk is a qcow2 overlay."""

    def __init__(self, spec: SandboxSpec):
        spec.validate()
        self.spec, self.session_id, self.confined = spec, uuid.uuid4().hex, spec.require_qemu_sandbox
        dirs = _rust_call(
            "rootless_vm_session_private_state_root",
            {**_host_path_context(), "path": os.fspath(spec.state_root), "cwd": os.getcwd(), "create_session_id": self.session_id, "confined": self.confined},
        )
        self.state_root, self.session_dir, self.marker = Path(dirs["path"]), Path(dirs["session_dir"]), Path(dirs["marker"])
        self.jail_root = Path(dirs["jail_root"]) if dirs["jail_root"] else None
        self.run_dir = Path(dirs["run_dir"])
        self.qmp_path, self.guest_agent_path, self.serial_log = self.run_dir / "qmp.sock", self.run_dir / "guest-agent.sock", self.run_dir / "serial.log"
        self.guest_agent = GuestAgent(self.guest_agent_path)
        self._qmp_guest_path = "/run/qmp.sock" if self.confined else str(self.qmp_path)
        self._qga_guest_path = "/run/guest-agent.sock" if self.confined else str(self.guest_agent_path)
        self._serial_guest_path = "/run/serial.log" if self.confined else str(self.serial_log)
        self._overlay_guest_path = self._kernel_guest_path = self._initrd_guest_path = self._bios_guest_path = None
        self._read_only_guest_paths: list[str] = []
        self._overlay_virtual_size_bytes: int | None = None
        self.overlay: Path | None = None
        self.process: subprocess.Popen[bytes] | None = None
        self.egress_proxy: EgressProxy | None = None
        self.loopback_service_relays: list[tuple[LoopbackServiceForward, LoopbackServiceRelay]] = []
        try:
            if self.confined:
                self._prepare_jail()
            else:
                self._kernel_guest_path = str(spec.kernel.resolve()) if spec.kernel is not None else None
                self._initrd_guest_path = str(spec.initrd.resolve()) if spec.initrd is not None else None
                self._read_only_guest_paths = [str(image.resolve()) for image in spec.read_only_images]
            if spec.network is NetworkMode.PUBLIC:
                self.egress_proxy = EgressProxy(socket_path=self.run_dir / "egress.sock", max_bytes=spec.egress_max_bytes, gate_dir=self.state_root / ".egress-gate", global_connections=spec.egress_global_concurrency)
            for index, service in enumerate(spec.loopback_services):
                relay = LoopbackServiceRelay(socket_path=self.run_dir / f"control-{index}.sock", host_port=service.host_port, maximum_bytes=service.maximum_bytes, maximum_connections=service.maximum_connections)
                self.loopback_service_relays.append((service, relay))
            if spec.base_disk is not None:
                self.overlay = self.run_dir / "root.qcow2"
                self._overlay_guest_path = "/run/root.qcow2" if self.confined else str(self.overlay)
                self._create_overlay()
        except Exception:
            self.delete()
            raise

    def _jail_path(self, guest_path: str) -> Path:
        assert self.jail_root is not None
        if not guest_path.startswith("/") or ".." in Path(guest_path).parts:
            raise ValueError(f"invalid jail path: {guest_path}")
        return self.jail_root / guest_path.lstrip("/")

    def _linked_libraries(self, executable: Path) -> set[Path]:
        res = subprocess.run(["ldd", str(executable)], capture_output=True, text=True, timeout=30, check=False, env=_isolated_subprocess_env())
        return {Path(lib) for lib in _rust_call("rootless_vm_session_parse_ldd", {"executable": str(executable), "returncode": res.returncode, "stdout": res.stdout})["libraries"]}

    def _clone_absolute(self, source: Path, *, executable: bool = False) -> str:
        guest_path = str(source.absolute())
        target = self._jail_path(guest_path)
        if not target.exists():
            _private_clone(source.resolve(strict=True), target, 0o555 if executable else 0o444)
        return guest_path

    def _prepare_jail(self) -> None:
        assert self.jail_root is not None
        qemu = self.spec.runtime.qemu.resolve(strict=True)
        self._clone_absolute(qemu, executable=True)
        executables = [qemu]
        if self.spec.network is NetworkMode.PUBLIC or self.spec.loopback_services:
            assert self.spec.runtime.egress_bridge is not None
            self._clone_absolute(self.spec.runtime.egress_bridge, executable=True)
            executables.append(self.spec.runtime.egress_bridge)
        for executable in executables:
            for library in self._linked_libraries(executable):
                self._clone_absolute(library, executable=library.name.startswith("ld-linux"))
        self._bios_guest_path = self._clone_absolute(qemu.parent.parent / "share" / "qemu" / "bios-256k.bin")
        self._clone_absolute(qemu.parent.parent / "share" / "qemu" / "kvmvapic.bin")
        dev = self._jail_path("/dev")
        dev.mkdir(parents=True, exist_ok=True, mode=0o755)
        (dev / "null").touch(mode=0o666, exist_ok=False)
        (dev / "null").chmod(0o666)
        inputs = self._jail_path("/inputs")
        inputs.mkdir(parents=True, exist_ok=True, mode=0o700)
        if self.spec.base_disk is not None:
            self._prepare_disk_chain(inputs)
        if self.spec.kernel is not None:
            _private_clone(self.spec.kernel, inputs / "kernel", 0o444)
            self._kernel_guest_path = "/inputs/kernel"
        if self.spec.initrd is not None:
            _private_clone(self.spec.initrd, inputs / "initrd", 0o444)
            self._initrd_guest_path = "/inputs/initrd"
        for index, image in enumerate(self.spec.read_only_images):
            guest = f"/inputs/readonly-{index}.img"
            _private_clone(image, self._jail_path(guest), 0o444)
            self._read_only_guest_paths.append(guest)

    def _prepare_disk_chain(self, inputs: Path) -> None:
        assert self.spec.base_disk is not None and self.spec.runtime.qemu_img is not None
        res = subprocess.run([str(self.spec.runtime.qemu_img), "info", "--backing-chain", "--output=json", str(self.spec.base_disk)], capture_output=True, text=True, timeout=30, check=False, env=_isolated_subprocess_env())
        if res.returncode:
            raise RuntimeError(f"qemu-img cannot inspect base disk chain: {res.stderr.strip()}")
        plan = _rust_call("rootless_vm_session_plan_disk_chain", {"qemu_img": str(self.spec.runtime.qemu_img), "inputs_dir": str(inputs), "stdout": res.stdout})
        for item in plan["clones"]:
            _private_clone(Path(item["source"]), Path(item["target"]), 0o600)
        for argv in plan["rebases"]:
            rw = subprocess.run(argv, capture_output=True, text=True, timeout=self.spec.disk_prepare_timeout_sec, check=False, env=_isolated_subprocess_env())
            if rw.returncode:
                raise RuntimeError(f"failed to normalize private backing chain: {rw.stderr.strip()}")
        for target in plan["targets"]:
            Path(target).chmod(0o444)

    def _create_overlay(self) -> None:
        assert self.overlay is not None and self.spec.base_disk is not None and self.spec.runtime.qemu_img is not None
        info = subprocess.run([str(self.spec.runtime.qemu_img), "info", "--output=json", str(self.spec.base_disk)], capture_output=True, text=True, timeout=30, check=False, env=_isolated_subprocess_env())
        if info.returncode:
            raise RuntimeError(f"qemu-img cannot inspect base disk: {info.stderr.strip()}")
        plan = _rust_call(
            "rootless_vm_session_plan_overlay",
            {
                "qemu_img": str(self.spec.runtime.qemu_img), "stdout": info.stdout, "confined": self.confined,
                "base_disk_resolved": str(self.spec.base_disk.resolve()), "overlay_path": str(self.overlay),
                "overlay_name": self.overlay.name, "disk_virtual_size_gib": self.spec.disk_virtual_size_gib,
            },
        )
        res = subprocess.run(plan["argv"], capture_output=True, text=True, timeout=60, check=False, env=_isolated_subprocess_env(), cwd=self.overlay.parent if self.confined else None)
        if res.returncode:
            raise RuntimeError(f"failed to create qcow2 overlay: {res.stderr.strip()}")
        self._overlay_virtual_size_bytes = int(plan["overlay_virtual_size_bytes"])

    def command(self, *, paused: bool = False) -> list[str]:
        forwards = (
            [{"guest_host": self.egress_proxy.guest_host, "guest_port": self.egress_proxy.guest_port, "jailed_socket": "/run/egress.sock", "host_socket": str(self.egress_proxy.socket_path)}]
            if self.egress_proxy is not None else []
        ) + [
            {"guest_host": svc.guest_host, "guest_port": svc.guest_port, "jailed_socket": f"/run/control-{idx}.sock", "host_socket": str(relay.socket_path)}
            for idx, (svc, relay) in enumerate(self.loopback_service_relays)
        ]
        here = Path(__file__)
        return list(
            _rust_call(
                "rootless_vm_session_command",
                {
                    "prlimit_which": shutil.which("prlimit"),
                    "launcher": str(here.with_name("qemu_launcher.py").resolve()),
                    "parent_death_wrapper": str(here.with_name("pdeath_exec.py").resolve()),
                    "egress_bridge_py": str(here.with_name("egress_bridge.py").resolve()),
                    "egress_bridge": str(self.spec.runtime.egress_bridge) if self.spec.runtime.egress_bridge is not None else None,
                    "python_executable": sys.executable, "qemu": str(self.spec.runtime.qemu),
                    "unshare": str(self.spec.runtime.unshare) if self.spec.runtime.unshare is not None else None,
                    "jail_root": str(self.jail_root) if self.jail_root is not None else None,
                    "memory_mib": self.spec.memory_mib, "cpus": self.spec.cpus, "confined": self.confined, "paused": paused,
                    "supports_sandbox": self.spec.runtime.supports_sandbox(), "virtual_time_shift": self.spec.virtual_time_shift,
                    "overlay_virtual_size_bytes": self._overlay_virtual_size_bytes, "disk_virtual_size_gib": self.spec.disk_virtual_size_gib,
                    "serial_guest_path": self._serial_guest_path, "qga_guest_path": self._qga_guest_path, "qmp_guest_path": self._qmp_guest_path,
                    "bios_guest_path": self._bios_guest_path, "forwards": forwards,
                    "overlay_guest_path": self._overlay_guest_path if self.overlay is not None else None,
                    "kernel_guest_path": self._kernel_guest_path, "initrd_guest_path": self._initrd_guest_path,
                    "has_kernel": self.spec.kernel is not None, "kernel_append": self.spec.kernel_append,
                    "read_only_guest_paths": self._read_only_guest_paths,
                },
            )["argv"]
        )

    def _start_network_relays(self) -> None:
        started: list[LoopbackServiceRelay] = []
        try:
            for _service, relay in self.loopback_service_relays:
                started.append(relay)
                relay.start()
            if self.egress_proxy is not None:
                self.egress_proxy.start()
        except Exception:
            if self.egress_proxy is not None:
                self.egress_proxy.stop()
            for relay in reversed(started):
                relay.stop()
            raise

    def _stop_network_relays(self) -> None:
        if self.egress_proxy is not None:
            self.egress_proxy.stop()
        for _service, relay in reversed(self.loopback_service_relays):
            relay.stop()

    def start(self, *, paused: bool = False, timeout: float = 10.0) -> None:
        if self.process is not None:
            raise RuntimeError("session already started")
        from .storage_probe import require_storage

        require_storage(self.state_root)
        self._start_network_relays()
        try:
            wrapper = Path(__file__).with_name("pdeath_exec.py")
            self.process = subprocess.Popen(
                [sys.executable, str(wrapper), *self.command(paused=paused)],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                start_new_session=True, env=_isolated_subprocess_env(),
            )
        except Exception:
            self._stop_network_relays()
            raise
        deadline = time.monotonic() + timeout
        while not self.qmp_path.is_socket():
            if self.process.poll() is not None:
                stderr = self.process.stderr.read().decode(errors="replace") if self.process.stderr else ""
                self._stop_network_relays()
                raise RuntimeError(f"QEMU exited during startup: {stderr.strip()}")
            if time.monotonic() >= deadline:
                self.stop()
                raise TimeoutError("timed out waiting for QMP")
            time.sleep(0.025)

    def _qmp(self, command: str, *, timeout: float) -> object:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.settimeout(timeout)
            connect_unix_socket(client, self.qmp_path)
            stream = client.makefile("rwb", buffering=0)
            stream.readline()
            _qmp_request(stream, "qmp_capabilities", "capabilities")
            return _qmp_request(stream, command, command)["return"]

    def wait_guest_agent(self, *, timeout: float = 120.0) -> None:
        process = self.process
        if process is None:
            raise RuntimeError("session is not started")
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if process.poll() is not None:
                stderr = process.stderr.read().decode(errors="replace") if process.stderr else ""
                raise RuntimeError(f"QEMU exited before guest-agent was ready: {stderr.strip()}")
            remaining = deadline - time.monotonic()
            try:
                chardevs = self._qmp("query-chardev", timeout=min(2.0, remaining))
            except (OSError, TimeoutError, QemuUnavailableError):
                chardevs = []
            if _rust_call("rootless_vm_session_qmp_qga_ready", {"chardevs": chardevs}, sanitize=True)["ready"]:
                self.guest_agent.wait_ready(timeout=max(0.1, remaining))
                return
            time.sleep(0.1)
        raise TimeoutError("guest-agent frontend did not become ready")

    def stop(self, *, timeout: float = 5.0) -> None:
        process = self.process
        if process is None:
            self._stop_network_relays()
            return
        if process.poll() is None and self.qmp_path.is_socket():
            try:
                self._qmp("quit", timeout=timeout)
            except (OSError, ValueError, QemuUnavailableError):
                self._signal_process_group(process, signal.SIGTERM)
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self._signal_process_group(process, signal.SIGKILL)
            process.wait(timeout=timeout)
        if process.stderr:
            process.stderr.close()
        self.process = None
        self._stop_network_relays()

    @staticmethod
    def _signal_process_group(process: subprocess.Popen[bytes], signum: int) -> None:
        if process.poll() is None:
            try:
                os.killpg(process.pid, signum)
            except ProcessLookupError:
                pass

    def shutdown_guest(self, *, timeout: float = 60.0) -> None:
        process = self.process
        if process is None:
            return
        if process.poll() is None:
            try:
                self.guest_agent.request("guest-shutdown", {"mode": "powerdown"}, timeout=min(5.0, timeout))
            except (OSError, TimeoutError, GuestAgentError):
                pass
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.stop(timeout=5.0)
            raise TimeoutError(f"guest did not power down within {timeout}s")
        if process.stderr:
            process.stderr.close()
        self.process = None
        self._stop_network_relays()

    def delete(self) -> None:
        self.stop()
        actual = Path(_rust_call("rootless_vm_session_validate_delete", {"state_root": str(self.state_root), "session_dir": str(self.session_dir), "session_id": self.session_id})["actual"])
        shutil.rmtree(actual)

    def __enter__(self) -> "SandboxSession":
        return self

    def __exit__(self, exc_type, exc, traceback) -> None:
        self.delete()
