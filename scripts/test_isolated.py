"""Run tests under a disposable HOME and catch accidental access to node state on Linux."""
import ctypes
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def run(command):
    env = os.environ.copy()
    for key in ("CARGO_HOME", "RUSTUP_HOME"):
        env.setdefault(key, str(Path.home() / ("." + key.split("_")[0].lower())))
    with tempfile.TemporaryDirectory(prefix="flux-tests-") as root:
        home = Path(root)
        env.update(HOME=root, USERPROFILE=root, XDG_CONFIG_HOME=str(home / ".config"),
                   XDG_CACHE_HOME=str(home / ".cache"), XDG_DATA_HOME=str(home / ".local/share"),
                   TMPDIR=root)
        watched = [home / ".fluxd-rust", home / ".flux", home / ".config/fluxd-rust"]
        for directory in watched:
            directory.mkdir(parents=True)
            (directory / "flux.conf").write_text("profile=invalid-test-home\n")
        watch = None
        if sys.platform.startswith("linux"):
            libc = ctypes.CDLL(None, use_errno=True)
            watch = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
            if watch < 0:
                raise OSError(ctypes.get_errno(), "inotify_init1")
            for directory in watched:
                # IN_ACCESS, IN_MODIFY, IN_OPEN, IN_CREATE and IN_DELETE.
                if libc.inotify_add_watch(watch, os.fsencode(directory), 0x323) < 0:
                    raise OSError(ctypes.get_errno(), "inotify_add_watch")
        try:
            result = subprocess.run(command, env=env, check=False)
            if watch is not None:
                try:
                    if os.read(watch, 65536):
                        raise SystemExit("Test accessed a default node directory under HOME")
                except BlockingIOError:
                    pass
            return result.returncode
        finally:
            if watch is not None:
                os.close(watch)


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:] or ["cargo", "test", "--workspace", "--locked"]))
