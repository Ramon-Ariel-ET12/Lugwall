"""Daemon process management and JSON-RPC client for the production audit."""

from __future__ import annotations

import json
import os
import signal
import socket
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable


class DaemonError(RuntimeError):
    pass


class IpcError(DaemonError):
    pass


@dataclass
class DaemonProcess:
    pid: int
    exe: str
    cmdline: list[str]
    socket: str | None

    def as_dict(self) -> dict[str, Any]:
        return {
            "pid": self.pid,
            "exe": self.exe,
            "cmdline": self.cmdline,
            "socket": self.socket,
        }


def default_socket_path() -> Path:
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime and runtime.startswith("/"):
        return Path(runtime) / "lugwall" / "lugwall.sock"
    home = os.environ.get("HOME", "")
    if home.startswith("/"):
        return Path(home) / ".cache" / "lugwall" / "lugwall.sock"
    return Path(f"/run/user/{os.geteuid()}/lugwall/lugwall.sock")


def _cmdline(pid: int) -> list[str]:
    data = Path(f"/proc/{pid}/cmdline").read_bytes()
    return [part.decode(errors="replace") for part in data.split(b"\0") if part]


def daemon_processes() -> list[DaemonProcess]:
    """Every live lugwall ``__daemon`` process, without trusting process names."""
    found: list[DaemonProcess] = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            args = _cmdline(pid)
            if len(args) < 2 or "__daemon" not in args[1:]:
                continue
            exe = os.readlink(entry / "exe").removesuffix(" (deleted)")
            if "lugwall" not in os.path.basename(exe).lower() and not (
                args and "lugwall" in os.path.basename(args[0]).lower()
            ):
                continue
        except (OSError, ProcessLookupError, PermissionError):
            continue
        sock: str | None = None
        for index, arg in enumerate(args[:-1]):
            if arg == "--socket":
                sock = args[index + 1]
                break
        found.append(DaemonProcess(pid=pid, exe=exe, cmdline=args, socket=sock))
    return sorted(found, key=lambda item: item.pid)


def find_daemon_pid(exe_hint: Path | None = None, config_hint: Path | None = None) -> int | None:
    candidates = daemon_processes()
    if exe_hint is not None:
        target = os.path.realpath(str(exe_hint))
        candidates = [p for p in candidates if os.path.realpath(p.exe) == target]
    if config_hint is not None:
        needle = str(config_hint)
        candidates = [p for p in candidates if needle in p.cmdline]
    if len(candidates) == 1:
        return candidates[0].pid
    if len(candidates) > 1:
        # Newly started process is the only one after preflight cleanup; if a
        # duplicate exists, let identity verification fail loudly.
        return candidates[-1].pid
    return None


class IpcClient:
    def __init__(self, socket_path: Path, timeout: float = 8.0) -> None:
        self.socket_path = socket_path
        self.timeout = timeout
        self._next_id = 1

    def call(self, method: str, params: dict[str, Any] | None = None) -> Any:
        if not self.socket_path.exists():
            raise IpcError(f"daemon socket missing: {self.socket_path}")
        request_id = self._next_id
        self._next_id += 1
        payload = {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params or {},
        }
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                sock.settimeout(self.timeout)
                sock.connect(str(self.socket_path))
                sock.sendall((json.dumps(payload) + "\n").encode())
                chunks: list[bytes] = []
                while True:
                    data = sock.recv(65536)
                    if not data:
                        break
                    chunks.append(data)
                    if b"\n" in data:
                        break
        except OSError as exc:
            raise IpcError(f"IPC {method} failed on {self.socket_path}: {exc}") from exc
        raw = b"".join(chunks).split(b"\n", 1)[0].strip()
        if not raw:
            raise IpcError(f"IPC {method}: empty reply")
        try:
            reply = json.loads(raw.decode())
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise IpcError(f"IPC {method}: invalid JSON reply: {exc}") from exc
        if "error" in reply and reply["error"]:
            err = reply["error"]
            raise IpcError(f"IPC {method}: remote error {err.get('code')}: {err.get('message')}")
        return reply.get("result")

    def ping(self) -> bool:
        try:
            result = self.call("ping")
            return isinstance(result, dict) and result.get("pong") is True
        except DaemonError:
            return False

    def status(self) -> dict[str, Any]:
        result = self.call("status")
        if not isinstance(result, dict):
            raise IpcError("status did not return an object")
        return result


def _wait_pid_gone(pid: int, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not Path(f"/proc/{pid}").exists():
            return True
        try:
            status = Path(f"/proc/{pid}/stat").read_text()
            if ") Z " in status:
                return True
        except OSError:
            return True
        time.sleep(0.05)
    return not Path(f"/proc/{pid}").exists()


def stop_existing_daemons(socket_path: Path, binary: Path, log: Callable[[str], None] | None = None) -> list[dict[str, Any]]:
    """Gracefully stop every running lugwall daemon via IPC, then signal as fallback."""
    existing = daemon_processes()
    if not existing:
        return []
    if log:
        log(f"stopping {len(existing)} existing Lugwall daemon(s): {[p.pid for p in existing]}")
    sockets = {socket_path}
    for proc in existing:
        if proc.socket:
            sockets.add(Path(proc.socket))
    for path in sockets:
        try:
            IpcClient(path, timeout=3.0).call("daemon.quit")
        except DaemonError:
            pass
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if not daemon_processes():
            return [proc.as_dict() for proc in existing]
        time.sleep(0.05)
    for proc in daemon_processes():
        if os.path.realpath(proc.exe) != os.path.realpath(str(binary)):
            # Still a lugwall daemon (perhaps the installed one); stopping it
            # is required because only one daemon may own the production state.
            pass
        try:
            os.kill(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + 6.0
    while time.monotonic() < deadline:
        if not daemon_processes():
            return [proc.as_dict() for proc in existing]
        time.sleep(0.05)
    for proc in daemon_processes():
        try:
            os.kill(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    time.sleep(0.3)
    if daemon_processes():
        raise DaemonError(f"could not stop existing daemons: {[p.as_dict() for p in daemon_processes()]}")
    return [proc.as_dict() for proc in existing]


@dataclass
class DaemonHandle:
    pid: int
    binary: Path
    socket_path: Path
    config_path: Path
    version: str
    identity: dict[str, Any]


class DaemonManager:
    def __init__(self, binary: Path, config_path: Path, socket_path: Path | None = None, log: Callable[[str], None] | None = None) -> None:
        self.binary = binary.resolve()
        self.config_path = config_path
        self.socket_path = socket_path or default_socket_path()
        self.log = log or (lambda _msg: None)
        self.handle: DaemonHandle | None = None

    def client(self, timeout: float = 8.0) -> IpcClient:
        return IpcClient(self.socket_path, timeout=timeout)

    def stop_others(self) -> list[dict[str, Any]]:
        return stop_existing_daemons(self.socket_path, self.binary, self.log)

    def start(self) -> DaemonHandle:
        remaining = self.stop_others()
        if remaining:
            self.log(f"stopped existing daemon(s): {remaining}")
        command = [str(self.binary), "--config", str(self.config_path)]
        if self.socket_path != default_socket_path():
            command += ["--socket", str(self.socket_path)]
        command += ["daemon", "run"]
        result = subprocess.run(command, capture_output=True, text=True, timeout=30)
        if result.returncode != 0:
            self._cleanup_partial()
            raise DaemonError(
                f"`lugwall daemon run` failed (exit {result.returncode}): "
                f"{(result.stderr or result.stdout).strip()}"
            )
        deadline = time.monotonic() + 10.0
        last_error: str | None = None
        while time.monotonic() < deadline:
            try:
                status = self.client(timeout=3.0).status()
                if status.get("state") == "running":
                    break
            except DaemonError as exc:
                last_error = str(exc)
            time.sleep(0.05)
        else:
            self._cleanup_partial()
            raise DaemonError(f"daemon did not become ready: {last_error or 'timeout'}")
        procs = daemon_processes()
        if len(procs) != 1:
            self._cleanup_partial()
            raise DaemonError(f"expected exactly one daemon process, found {[p.as_dict() for p in procs]}")
        proc = procs[0]
        handle = DaemonHandle(
            pid=proc.pid,
            binary=self.binary,
            socket_path=self.socket_path,
            config_path=self.config_path,
            version=status.get("version", "unknown"),
            identity=proc.as_dict(),
        )
        self.handle = handle
        self.verify_identity(handle)
        return handle

    def _cleanup_partial(self) -> None:
        try:
            stop_existing_daemons(self.socket_path, self.binary, self.log)
        except DaemonError:
            pass

    def verify_identity(self, handle: DaemonHandle | None = None) -> dict[str, Any]:
        handle = handle or self.handle
        if handle is None:
            raise DaemonError("no audit daemon handle")
        pid = handle.pid
        if not Path(f"/proc/{pid}").exists():
            raise DaemonError(f"daemon PID {pid} is not running")
        try:
            exe = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
            cmdline = _cmdline(pid)
        except OSError as exc:
            raise DaemonError(f"cannot inspect daemon PID {pid}: {exc}") from exc
        exe_ok = os.path.realpath(exe) == os.path.realpath(str(self.binary))
        cmd_ok = (
            len(cmdline) >= 2
            and cmdline[1] == "__daemon"
            and "--foreground" in cmdline
        )
        procs = daemon_processes()
        unique = len(procs) == 1 and procs[0].pid == pid
        if not (exe_ok and cmd_ok and unique):
            raise DaemonError(
                "daemon identity/uniqueness failure: "
                f"exe={exe!r} expected={str(self.binary)!r} cmdline={cmdline!r} "
                f"processes={[p.as_dict() for p in procs]}"
            )
        status = self.client().status()
        if status.get("state") != "running":
            raise DaemonError(f"daemon not running: state={status.get('state')}")
        if status.get("degraded"):
            raise DaemonError("daemon reports degraded mode (no live compositor presentation)")
        identity = {
            "pid": pid,
            "exe": exe,
            "exe_matches": exe_ok,
            "cmdline": cmdline,
            "cmdline_ok": cmd_ok,
            "unique": unique,
            "process_count": len(procs),
        }
        handle.identity = identity
        return identity

    def status(self) -> dict[str, Any]:
        if self.handle is None:
            raise DaemonError("no daemon handle")
        self.verify_identity(self.handle)
        return self.client().status()

    def stop(self, handle: DaemonHandle | None = None) -> None:
        handle = handle or self.handle
        if handle is None:
            return
        pid = handle.pid
        try:
            self.client(timeout=4.0).call("daemon.quit")
        except DaemonError:
            pass
        if not _wait_pid_gone(pid, 12.0):
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            if not _wait_pid_gone(pid, 5.0):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _wait_pid_gone(pid, 2.0)
        leftovers = [p for p in daemon_processes() if p.pid == pid]
        if leftovers:
            raise DaemonError(f"audit daemon PID {pid} survived shutdown")
        if self.handle and self.handle.pid == pid:
            self.handle = None
