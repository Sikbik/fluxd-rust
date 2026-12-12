"""Run tests under a disposable HOME and catch accidental access to node state on Linux."""
import ctypes
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile


def check_events(watch, directories):
    try:
        events = os.read(watch, 65536)
    except BlockingIOError:
        return
    # inotify_event has a native-endian fixed header and an optional name.
    # Report the watched path and type of access, never a child filename.
    seen = set()
    offset = 0
    while offset < len(events):
        wd, mask, _, size = struct.unpack_from("=iIII", events, offset)
        offset += 16 + size
        directory = directories.get(wd, "unknown watch")
        kind = "directory" if mask & 0x40000000 else "file"
        seen.add(f"{directory} ({kind}, mask {mask:#x})")
    if seen:
        raise SystemExit("Test accessed a default node directory under HOME at " + ", ".join(sorted(seen)))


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
        directories = {}
        try:
            if sys.platform.startswith("linux"):
                libc = ctypes.CDLL(None, use_errno=True)
                fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
                if fd < 0:
                    raise OSError(ctypes.get_errno(), "inotify_init1")
                watch = fd
                for directory in watched:
                    # IN_ACCESS, IN_MODIFY, IN_OPEN, IN_CREATE and IN_DELETE.
                    wd = libc.inotify_add_watch(watch, os.fsencode(directory), 0x323)
                    if wd < 0:
                        raise OSError(ctypes.get_errno(), "inotify_add_watch")
                    directories[wd] = directory.relative_to(home)
            result = subprocess.run(command, env=env, check=False)
            if watch is not None:
                check_events(watch, directories)
            return result.returncode
        finally:
            if watch is not None:
                os.close(watch)


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:] or ["cargo", "test", "--workspace", "--locked"]))
