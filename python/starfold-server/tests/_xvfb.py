import os
import select
import time
from pathlib import Path


def _ensure_dir(directory: Path) -> None:
    try:
        if directory.is_dir():
            return
        directory.mkdir(mode=0o1777)
        directory.chmod(0o1777)
    except OSError as exc:
        if isinstance(exc, FileExistsError) and directory.is_dir():
            return
        raise RuntimeError(
            f"Xvfb needs /tmp/.X11-unix ({exc}). Run sudo mkdir -m 1777 /tmp/.X11-unix before the test."
        ) from exc


def prepare_xvfb() -> None:
    directory = Path("/tmp/.X11-unix")
    _ensure_dir(directory)
    probe = directory / f".starfold-probe-{os.getpid()}"
    deadline = time.monotonic() + 2
    created = False
    while True:
        try:
            if not created:
                probe.touch(exist_ok=False)
                created = True
            probe.unlink()
            return
        except PermissionError as exc:
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    "Xvfb needs a writable /tmp/.X11-unix (mode 1777): run sudo chmod 1777 /tmp/.X11-unix."
                ) from exc
            time.sleep(0.1)
        except OSError as exc:
            raise RuntimeError(f"cannot probe /tmp/.X11-unix: {exc}") from exc


def read_display(r: int) -> str:
    """The display Xvfb -displayfd names, read up to its newline before the pipe is closed: closing
    it while Xvfb is still writing makes Xvfb exit ("Cannot write display number to fd")."""
    got = b""
    deadline = time.monotonic() + 15
    while not got.endswith(b"\n"):
        ready, _, _ = select.select([r], [], [], max(0.0, deadline - time.monotonic()))
        assert ready, "Xvfb did not start"
        chunk = os.read(r, 32)
        assert chunk, f"Xvfb exited before naming its display ({got!r})"
        got += chunk
    os.close(r)
    return ":" + got.decode().strip()
