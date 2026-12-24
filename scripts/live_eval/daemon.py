"""Isolated nofyd + nofy-proc-daemon lifecycle manager and orphan process detector."""
from __future__ import annotations

import atexit
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from typing import Any, Callable

from .security import SecretScrubber

ACCESS_TOKEN_ENV = "NOFY_LIVE_EVAL_ACCESS_TOKEN"
DEFAULT_API_KEY_REF = "LIVE_MODEL_KEY"
LISTEN_URL_RE = re.compile(r"http://[0-9.\[\]:]+")


def pick_free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def scan_proc_entries() -> list[dict[str, Any]]:
    """Read Linux /proc process entries (pid, ppid, state, comm, cmdline)."""
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return []
    entries: list[dict[str, Any]] = []
    for child in proc_root.iterdir():
        if not child.name.isdigit():
            continue
        pid = int(child.name)
        try:
            raw_cmd = (child / "cmdline").read_bytes()
            cmdline = [
                part.decode("utf-8", errors="replace")
                for part in raw_cmd.split(b"\x00")
                if part
            ]
            comm = (child / "comm").read_text(encoding="utf-8", errors="replace").strip()
            # comm is parenthesized and may contain both spaces and ')'.
            stat = (child / "stat").read_text(encoding="utf-8", errors="replace").rsplit(")", 1)[1].split()
            state, ppid, session, start_ticks = stat[0], int(stat[1]), int(stat[3]), int(stat[19])
        except (OSError, ValueError, IndexError):
            continue
        entries.append(
            {
                "pid": pid,
                "ppid": ppid,
                "session": session,
                "start_ticks": start_ticks,
                "state": state,
                "comm": comm,
                "cmdline": cmdline,
                "cmdline_joined": " ".join(cmdline),
            }
        )
    return entries


def find_state_dir_processes(
    state_dir: Path | str,
    *,
    exclude_pids: set[int] | None = None,
    owner: Callable[[dict], bool] | None = None,
) -> list[dict[str, Any]]:
    """Return running/zombie processes whose cmdline references state_dir (nofyd / nofy-proc-daemon / helpers)."""
    target = str(Path(state_dir).resolve())
    raw_target = str(state_dir)
    skip = set(exclude_pids or ())
    skip.add(os.getpid())
    entries = scan_proc_entries()
    if owner is None:
        return [entry for entry in entries if entry["pid"] not in skip and
                (target in entry["cmdline_joined"] or raw_target in entry["cmdline_joined"])]
    owned = {entry["pid"] for entry in entries if owner(entry)}
    while True:
        descendants = {e["pid"] for e in entries if e["ppid"] in owned} - owned
        if not descendants:
            break
        owned.update(descendants)
    owned.difference_update(skip)
    return [e for e in entries if e["pid"] in owned]


def find_zombie_children(parent_pid: int | None = None) -> list[dict[str, Any]]:
    ppid = parent_pid if parent_pid is not None else os.getpid()
    return [
        entry
        for entry in scan_proc_entries()
        if entry["ppid"] == ppid and entry["state"] == "Z"
    ]


def terminate_pid(pid: int, *, sig: int = signal.SIGTERM, timeout_sec: float = 5.0) -> bool:
    """Send signal to a PID and wait until it exits; returns True if exited cleanly."""
    if pid <= 1 or pid == os.getpid():
        return True
    try:
        os.kill(pid, sig)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False

    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        # Reap if it happens to be our direct child.
        try:
            waited_pid, _ = os.waitpid(pid, os.WNOHANG)
            if waited_pid == pid:
                return True
        except ChildProcessError:
            pass
        time.sleep(0.05)
    return False


def force_kill_state_dir_processes(
    state_dir: Path | str,
    *,
    exclude_pids: set[int] | None = None,
    grace_sec: float = 3.0,
    owner: Callable[[dict], bool] | None = None,
) -> int:
    """Terminate all remaining processes tied to state_dir (SIGTERM -> SIGKILL). Returns count killed."""
    killed = 0
    procs = find_state_dir_processes(state_dir, exclude_pids=exclude_pids, owner=owner)
    for proc in procs:
        if proc["state"] == "Z":
            continue
        pid = proc["pid"]
        if not terminate_pid(pid, sig=signal.SIGTERM, timeout_sec=grace_sec):
            terminate_pid(pid, sig=signal.SIGKILL, timeout_sec=2.0)
        killed += 1
    return killed


def _write_private_file(path: Path, content: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, content.encode("utf-8"))
    finally:
        os.close(fd)
    os.chmod(path, 0o600)


class NofyDaemonManager:
    """Manages an isolated private 0700 state_dir and real nofyd (+ sibling nofy-proc-daemon)."""

    def __init__(
        self,
        *,
        repo_root: Path,
        nofyd_bin: Path,
        nofy_bin: Path | None = None,
        scrubber: SecretScrubber | None = None,
        api_key_env: str | None = None,
        api_key_ref: str = DEFAULT_API_KEY_REF,
        concurrency: int = 4,
        keep_state: bool = False,
        extra_env: dict[str, str] | None = None,
        evolution_profiles: list[dict[str, Any]] | None = None,
        case_host_profile: dict[str, Any] | None = None,
        load_authoring_registries: bool = True,
    ) -> None:
        self.repo_root = repo_root.resolve()
        self.nofyd_bin = nofyd_bin.resolve()
        self.nofy_bin = (
            nofy_bin.resolve()
            if nofy_bin is not None
            else (self.nofyd_bin.parent / "nofy").resolve()
        )
        self.proc_daemon_bin = (self.nofyd_bin.parent / "nofy-proc-daemon").resolve()
        self.scrubber = scrubber or SecretScrubber()
        self.api_key_env = api_key_env
        self.api_key_ref = api_key_ref
        self.concurrency = max(1, int(concurrency))
        self.keep_state = keep_state
        self.extra_env = dict(extra_env or {})
        self.evolution_profiles = evolution_profiles
        self.case_host_profile = case_host_profile
        self.load_authoring_registries = load_authoring_registries


        self.token = f"nofy-live-eval-{secrets.token_hex(24)}"
        self.scrubber.register(self.token)

        self.api_key_value: str | None = None
        if self.api_key_env:
            val = os.environ.get(self.api_key_env, "").strip()
            if not val:
                raise RuntimeError(
                    f"LLM API key environment variable `{self.api_key_env}` is unset or empty"
                )
            self.api_key_value = val
            self.scrubber.register(val)

        self.work_dir: Path | None = None
        self.state_dir: Path | None = None
        self.daemon_tmp_dir: Path | None = None
        self.omni_ws_dir: Path | None = None
        self.eval_ws_dir: Path | None = None
        self.omni_ws_sentinel: Path | None = None
        self.xdg_config_home: Path | None = None
        self.access_file: Path | None = None
        self.empty_cli_config: Path | None = None
        self.proc: subprocess.Popen[bytes] | None = None
        self._daemon_sessions: set[int] = set()
        self._owned_births: dict[int, int] = {}
        self._helper_images: set[tuple[int, int]] = set()
        self.url: str | None = None
        self.start_count: int = 0
        self._log_files: list[Path] = []
        self._active_log_fh: Any = None
        self._cleaned_up: bool = False
        self._retained_receipt: dict[str, Any] | None = None
        self._atexit_registered: bool = False

    def verify_binaries(self) -> None:
        if not self.nofyd_bin.is_file():
            raise FileNotFoundError(f"missing nofyd binary: {self.nofyd_bin}")
        if not self.proc_daemon_bin.is_file():
            raise FileNotFoundError(
                f"missing sibling nofy-proc-daemon binary: {self.proc_daemon_bin}"
            )
        if not self.nofy_bin.is_file():
            raise FileNotFoundError(f"missing nofy CLI binary: {self.nofy_bin}")

    def prepare_workspace(self) -> Path:
        if self.work_dir is not None and self.state_dir is not None:
            return self.state_dir
        raw_tmp = tempfile.mkdtemp(prefix="nofy-live-eval-")
        self.work_dir = Path(raw_tmp).resolve()
        os.chmod(self.work_dir, 0o700)

        self.state_dir = self.work_dir / "state"
        self.state_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.state_dir, 0o700)

        self.daemon_tmp_dir = (self.work_dir / "daemon_tmp").resolve()
        self.daemon_tmp_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.daemon_tmp_dir, 0o700)

        self.omni_ws_dir = (self.work_dir / "omni_ws").resolve()
        self.omni_ws_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.omni_ws_dir, 0o700)
        # Alias maintained for callers referencing the configured Omni host workspace.
        self.eval_ws_dir = self.omni_ws_dir
        self.omni_ws_sentinel = self.omni_ws_dir / ".omni_host_ws_sentinel"
        _write_private_file(self.omni_ws_sentinel, "OMNI_HOST_WS_UNTOUCHED\n")

        self.xdg_config_home = self.work_dir / "xdg"
        self.xdg_config_home.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.xdg_config_home, 0o700)

        self.access_file = self.work_dir / "access.json"
        access_payload = json.dumps(
            [
                {
                    "token_env": ACCESS_TOKEN_ENV,
                    "scopes": ["read", "edit", "publish", "resources", "execute"],
                }
            ],
            indent=2,
        )
        _write_private_file(self.access_file, access_payload + "\n")

        self.empty_cli_config = self.work_dir / "empty-cli.toml"
        _write_private_file(self.empty_cli_config, "")

        if not self._atexit_registered:
            atexit.register(self.cleanup)
            self._atexit_registered = True
        return self.state_dir

    def _build_daemon_env(self) -> dict[str, str]:
        env = os.environ.copy()
        env[ACCESS_TOKEN_ENV] = self.token
        env["NOFY_REQUIRE_SANDBOX"] = "1"
        # Assign nofyd a TMPDIR completely isolated from omni_ws_dir so `eval.run`'s
        # native case.workspace rebinding is verified with zero shared-TMPDIR hacks.
        if self.daemon_tmp_dir is not None:
            env["TMPDIR"] = str(self.daemon_tmp_dir)
        if self.api_key_value is not None:
            env[f"NOFY_SECRET_{self.api_key_ref}"] = self.api_key_value
        for k, v in self.extra_env.items():
            env[k] = v
        return env

    def read_live_daemon_tmpdir(self) -> str | None:
        """Read the live nofyd process's TMPDIR from /proc/<pid>/environ when running."""
        if self.proc is not None and self.proc.poll() is None:
            env_path = Path(f"/proc/{self.proc.pid}/environ")
            try:
                raw = env_path.read_bytes()
                for entry in raw.split(b"\x00"):
                    if entry.startswith(b"TMPDIR="):
                        return entry[len(b"TMPDIR="):].decode("utf-8", errors="replace")
            except OSError:
                pass
        return self._build_daemon_env().get("TMPDIR")

    def verify_tmpdir_isolated_from_workspace(self) -> tuple[bool, str]:
        """Verify daemon_tmp_dir and omni_ws_dir are strictly disjoint and sentinel is intact."""
        if self.daemon_tmp_dir is None or self.omni_ws_dir is None:
            return False, "daemon_tmp_dir or omni_ws_dir not prepared"
        dtmp = self.daemon_tmp_dir.resolve()
        ows = self.omni_ws_dir.resolve()
        disjoint = (
            dtmp.is_dir()
            and ows.is_dir()
            and dtmp != ows
            and dtmp not in ows.parents
            and ows not in dtmp.parents
        )
        live_tmpdir = self.read_live_daemon_tmpdir()
        tmpdir_matches = (
            live_tmpdir is not None
            and Path(live_tmpdir).resolve() == dtmp
            and Path(live_tmpdir).resolve() != ows
        )
        sentinel_ok = (
            self.omni_ws_sentinel is not None
            and self.omni_ws_sentinel.is_file()
            and self.omni_ws_sentinel.read_text(encoding="utf-8") == "OMNI_HOST_WS_UNTOUCHED\n"
        )
        ok = disjoint and tmpdir_matches and sentinel_ok
        detail = (
            f"daemon_tmp={dtmp}, omni_ws={ows}, live_TMPDIR={live_tmpdir}, "
            f"disjoint={disjoint}, tmpdir_matches={tmpdir_matches}, sentinel_ok={sentinel_ok}"
        )
        return ok, detail

    def start(self, *, startup_timeout_sec: float = 30.0) -> str:
        """Start nofyd bound to 127.0.0.1:0 on the isolated 0700 state_dir and wait until ready."""
        self.verify_binaries()
        self.prepare_workspace()
        assert self.work_dir is not None
        assert self.state_dir is not None
        assert self.access_file is not None

        if self.proc is not None and self.proc.poll() is None:
            if self.url:
                return self.url
            self.stop(hard=True)

        self.start_count += 1
        log_path = self.work_dir / f"nofyd-start-{self.start_count}.log"
        self._log_files.append(log_path)
        self._active_log_fh = open(log_path, "wb")

        preset_dir = self.repo_root / "presets"
        modules_dir = self.repo_root / "modules"

        cmd = [
            str(self.nofyd_bin),
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            str(self.state_dir),
            "--access-file",
            str(self.access_file),
            "--concurrency",
            str(self.concurrency),
        ]
        if self.load_authoring_registries and preset_dir.is_dir():
            cmd.extend(["--preset-dir", str(preset_dir)])
        if self.load_authoring_registries and modules_dir.is_dir():
            cmd.extend(["--module-dir", f"nofy={modules_dir}"])
        if self.evolution_profiles is not None:
            profile_file = self.work_dir / "evolution-profiles.json"
            _write_private_file(profile_file, json.dumps(self.evolution_profiles) + "\n")
            cmd.extend(["--evolution-profile-file", str(profile_file)])

        if self.case_host_profile is not None:
            case_profile_file = self.work_dir / "case-host-profile.json"
            _write_private_file(case_profile_file, json.dumps(self.case_host_profile) + "\n")
            cmd.extend(["--case-host-profile-file", str(case_profile_file)])

        image = self.proc_daemon_bin.stat()
        self._helper_images.add((image.st_dev, image.st_ino))
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(self.repo_root),
            env=self._build_daemon_env(),
            stdin=subprocess.DEVNULL,
            stdout=self._active_log_fh,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self._daemon_sessions.add(self.proc.pid)

        deadline = time.monotonic() + startup_timeout_sec
        bound_url: str | None = None
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                log_tail = self.read_recent_logs(max_chars=2000)
                raise RuntimeError(
                    self.scrubber.scrub_text(
                        f"nofyd exited prematurely (code={self.proc.returncode}): {log_tail}"
                    )
                )
            if log_path.is_file():
                try:
                    text = log_path.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    text = ""
                match = LISTEN_URL_RE.search(text)
                if match:
                    bound_url = match.group(0).rstrip("/")
                    break
            time.sleep(0.05)

        if not bound_url:
            log_tail = self.read_recent_logs(max_chars=2000)
            self.stop(hard=True)
            raise RuntimeError(
                self.scrubber.scrub_text(
                    f"timed out waiting for nofyd to bind loopback port: {log_tail}"
                )
            )

        self.url = bound_url
        return bound_url

    def read_recent_logs(self, *, max_chars: int = 4000) -> str:
        if not self._log_files:
            return ""
        latest = self._log_files[-1]
        if not latest.is_file():
            return ""
        text = latest.read_text(encoding="utf-8", errors="replace")
        if len(text) > max_chars:
            text = text[-max_chars:]
        return self.scrubber.scrub_text(text)

    def stop(self, *, hard: bool = False, timeout_sec: float = 10.0) -> None:
        """Stop the current nofyd process (SIGTERM then SIGKILL, or immediate SIGKILL when hard=True).

        Note: does NOT kill detached `nofy-proc-daemon` so crash-recovery tests (S6)
        can verify persistent PTY survival across `nofyd` restart.
        """
        proc = self.proc
        self.proc = None
        self.url = None
        if proc is not None:
            if proc.poll() is None:
                try:
                    if hard:
                        proc.kill()
                    else:
                        proc.terminate()
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=timeout_sec if not hard else 5.0)
                except subprocess.TimeoutExpired:
                    try:
                        proc.kill()
                    except ProcessLookupError:
                        pass
                    try:
                        proc.wait(timeout=5.0)
                    except subprocess.TimeoutExpired:
                        pass
        if self._active_log_fh is not None:
            try:
                self._active_log_fh.close()
            except OSError:
                pass
            self._active_log_fh = None

    def kill_hard(self) -> int | None:
        """Forcefully SIGKILL nofyd (simulating hard host crash). Returns killed PID."""
        pid = self.proc.pid if self.proc is not None else None
        self.stop(hard=True)
        return pid

    def restart(self, *, hard_kill: bool = False, startup_timeout_sec: float = 30.0) -> str:
        """Stop (or hard-kill) and restart nofyd on the exact same isolated state_dir."""
        self.stop(hard=hard_kill)
        return self.start(startup_timeout_sec=startup_timeout_sec)

    def list_related_processes(self) -> list[dict[str, Any]]:
        if self.state_dir is None:
            return []
        entries = find_state_dir_processes(self.state_dir, owner=self._owns_process)
        self._owned_births = {e["pid"]: e["start_ticks"] for e in entries}
        return entries

    def is_resident_helper(self, entry: dict) -> bool:
        args = entry["cmdline"]
        if self.state_dir is None or entry["state"] == "Z" or "--daemon" not in args or "--socket" not in args:
            return False
        preferred = self.state_dir / "loader" / "proc-daemon" / "d.sock"
        digest = hashlib.sha256(os.fsencode(self.state_dir.resolve())).hexdigest()[:16]
        fallback = self.daemon_tmp_dir / f"nofy-pd-{os.getuid()}-{digest}" / "d.sock"
        try:
            socket_path = Path(args[args.index("--socket") + 1])
            exe = Path(f"/proc/{entry['pid']}/exe").stat()
        except (IndexError, OSError):
            return False
        return socket_path in (preferred, fallback) and (exe.st_dev, exe.st_ino) in self._helper_images

    def _owns_process(self, entry: dict) -> bool:
        return (entry["session"] in self._daemon_sessions
                or self._owned_births.get(entry["pid"]) == entry["start_ticks"] or self.is_resident_helper(entry))

    def count_orphan_processes(self, *, allow_active_nofyd: bool = True) -> tuple[int, list[dict[str, Any]]]:
        """Count lingering/orphan processes tied to state_dir (plus zombies under our PID)."""
        if self.state_dir is None:
            return 0, []
        exclude: set[int] = set()
        if allow_active_nofyd and self.proc is not None and self.proc.poll() is None:
            exclude.add(self.proc.pid)
        related = [p for p in self.list_related_processes() if p["pid"] not in exclude]
        return len(related), related

    def retain_unresolved(self, *, timeout_sec: float = 8.0) -> dict[str, Any]:
        """Preserve an incomplete campaign. Request only graceful parent stop.

        This is not a case disposition/abandonment or process-tree cleanup.
        Never escalate to SIGKILL, enumerate and kill child helpers, or remove
        retained state. A pending parent stop is reported, not inferred.
        """
        if self._retained_receipt is not None:
            return dict(self._retained_receipt)
        if self._cleaned_up:
            raise RuntimeError("cannot retain an already cleaned authority")
        self._cleaned_up = True  # also fence the registered atexit cleanup
        self.keep_state = True
        proc = self.proc
        requested = False
        stop_error = None
        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
                requested = True
                proc.wait(timeout=timeout_sec)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                pass
            except OSError as error:
                stop_error = type(error).__name__
        if self._active_log_fh is not None:
            self._active_log_fh.close()
            self._active_log_fh = None
        self._retained_receipt = {
            "state_dir": str(self.state_dir) if self.state_dir is not None else None,
            "parent_pid": proc.pid if proc is not None else None,
            "parent_stop_requested": requested,
            "parent_stop_error": stop_error,
            "parent_exit_observed": proc is not None and proc.poll() is not None,
            "retained_for_operator": True,
        }
        return dict(self._retained_receipt)

    def cleanup(self) -> dict[str, Any]:
        """Full idempotent teardown: stop nofyd, terminate any residual nofy-proc-daemon, remove tempdir."""
        if self._cleaned_up:
            return {"killed_residual": 0, "remaining_orphans": 0, "zombies": 0}
        self._cleaned_up = True

        # Remember detached descendants before their parent exits and they are reparented.
        self.list_related_processes()
        self.stop(hard=False, timeout_sec=8.0)

        killed_residual = 0
        remaining_orphans = 0
        if self.state_dir is not None:
            killed_residual = force_kill_state_dir_processes(self.state_dir, grace_sec=3.0, owner=self._owns_process)
            # Re-check after a short settle to confirm 0 remaining.
            time.sleep(0.1)
            rem = self.list_related_processes()
            if rem:
                force_kill_state_dir_processes(self.state_dir, grace_sec=1.0, owner=self._owns_process)
                time.sleep(0.1)
                rem = self.list_related_processes()
            remaining_orphans = len(rem)

        zombies = sum(p["state"] == "Z" for p in self.list_related_processes())

        if self.work_dir is not None and not self.keep_state:
            shutil.rmtree(self.work_dir, ignore_errors=True)

        return {
            "killed_residual": killed_residual,
            "remaining_orphans": remaining_orphans,
            "zombies": zombies,
        }

    def __enter__(self) -> NofyDaemonManager:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.cleanup()
