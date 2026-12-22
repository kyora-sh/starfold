"""The built wheel in fresh virtual environments. Without extras it installs alone and its `starfold`
command is the server binary's own process; with [client], start_server() and the client work.

STARFOLD_WHEEL is the built wheel, STARFOLD_CLIENT_WHEEL the client's, and STARFOLD_WHEEL_BIN a
release's Linux server binary, which goes where a platform wheel puts it. Needs uv, Xvfb and the
server's libraries."""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
import zipfile
from email.parser import HeaderParser
from pathlib import Path

import pytest
from _xvfb import prepare_xvfb, read_display

WHEEL = os.environ.get("STARFOLD_WHEEL", "")
CLIENT_WHEEL = os.environ.get("STARFOLD_CLIENT_WHEEL", "")
BINARY = os.environ.get("STARFOLD_WHEEL_BIN", "")

pytestmark = [
    pytest.mark.wheel,
    pytest.mark.skipif(
        not (WHEEL or CLIENT_WHEEL or BINARY),
        reason="set STARFOLD_WHEEL, STARFOLD_CLIENT_WHEEL and STARFOLD_WHEEL_BIN (Linux, with uv and Xvfb)",
    ),
]
CLIENT_EXTRA = re.compile(r"""\s*extra\s*==\s*(["'])client\1\s*""")


def test_all_three_inputs_are_files():
    for name, value in (
        ("STARFOLD_WHEEL", WHEEL),
        ("STARFOLD_CLIENT_WHEEL", CLIENT_WHEEL),
        ("STARFOLD_WHEEL_BIN", BINARY),
    ):
        assert value and Path(value).is_file(), f"{name} is {value!r}, not a file"


def _run(*args: str | Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True, env=env, timeout=300)
    assert r.returncode == 0, f"{args}: {r.returncode}\n{r.stdout}\n{r.stderr}"
    return r


def _env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if not k.startswith(("STARFOLD_", "VIRTUAL_ENV", "PYTHON"))}


def _venv(path: Path, *requirements: str) -> Path:
    _run("uv", "venv", "--seed", "--python", sys.executable, path, env=_env())
    _run(path / "bin" / "pip", "install", "--disable-pip-version-check", *requirements, env=_env())
    package = _run(path / "bin" / "python", "-I", "-c", "import starfold_server; print(starfold_server.__file__)")
    bundled = Path(package.stdout.strip()).parent / "_bin" / "starfold"
    bundled.parent.mkdir()
    shutil.copy(BINARY, bundled)
    bundled.chmod(0o755)
    return path


@pytest.fixture(scope="module")
def base(tmp_path_factory) -> Path:
    return _venv(tmp_path_factory.mktemp("base") / "venv", "--no-index", WHEEL)


@pytest.fixture(scope="module")
def with_client(tmp_path_factory) -> Path:
    return _venv(tmp_path_factory.mktemp("client") / "venv", f"{WHEEL}[client]", CLIENT_WHEEL)


@pytest.fixture(scope="module")
def display():
    prepare_xvfb()
    r, w = os.pipe()
    xvfb = subprocess.Popen(
        ["Xvfb", "-displayfd", str(w), "-screen", "0", "1280x800x24", "-nolisten", "tcp"],
        pass_fds=(w,),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    os.close(w)
    try:
        yield read_display(r)
    finally:
        xvfb.terminate()
        xvfb.wait(10)


def test_the_wheel_requires_nothing_outside_an_extra():
    with zipfile.ZipFile(WHEEL) as z:
        (name,) = [n for n in z.namelist() if n.endswith(".dist-info/METADATA")]
        meta = HeaderParser().parsestr(z.read(name).decode())
    requires = [r.partition(";") for r in meta.get_all("Requires-Dist") or []]
    assert [r for r, _, marker in requires if not CLIENT_EXTRA.fullmatch(marker)] == []
    assert sorted(r.replace(" ", "") for r, _, _ in requires) == ["httpx>=0.27", f"starfold=={meta['Version']}"]
    assert meta.get_all("Provides-Extra") == ["client"]


def test_installs_alone(base):
    listed = _run(base / "bin" / "pip", "list", "--disable-pip-version-check", "--format=json")
    names = {p["name"].lower() for p in json.loads(listed.stdout)} - {"pip", "setuptools", "wheel"}
    assert names == {"starfold-server"}


def test_version_and_attach_help(base):
    version = _run(base / "bin" / "starfold", "--version", env=_env())
    assert version.stdout.startswith("starfold "), version.stdout
    attach = _run(base / "bin" / "starfold", "attach", "--help", env=_env())
    assert (attach.stdout + attach.stderr).startswith("Usage: starfold attach DIR\n")


@pytest.mark.parametrize("module", ["starfold_server._native", "starfold_server"])
def test_imports_only_the_standard_library(base, module):
    python = base / "bin" / "python"
    r = _run(python, "-I", "-X", "importtime", "-c", f"import {module}")
    attempted = {
        line.rsplit("|", 1)[1].strip().partition(".")[0]
        for line in r.stderr.splitlines()
        if line.startswith("import time:") and not line.rstrip().endswith("imported package")
    }
    assert attempted & {"httpx", "starfold"} == set()
    code = f"""
import sys
before = set(sys.modules)
import {module}
new = {{m.partition(".")[0] for m in set(sys.modules) - before}}
print(*sorted(new - set(sys.stdlib_module_names)))
"""
    assert _run(python, "-I", "-c", code).stdout.split() == ["starfold_server"]


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def test_the_command_is_the_binarys_own_process(base, display):
    port = _free_port()
    env = {**_env(), "DISPLAY": display, "STARFOLD_PASSWORD": "pw"}
    command = [str(base / "bin" / "starfold"), "--addr=127.0.0.1", f"--port={port}", "--audio-enabled=false"]
    p = subprocess.Popen(command, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        direct = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline = time.monotonic() + 30
        while True:
            assert p.poll() is None, f"the server exited with {p.returncode}"
            try:
                with direct.open(f"http://127.0.0.1:{port}/healthz", timeout=1) as res:
                    if res.status == 200:
                        break
            except (urllib.error.URLError, OSError):
                pass
            assert time.monotonic() < deadline, "the server didn't answer in time"
            time.sleep(0.1)
        bundled = next((base / "lib").glob("python3*/site-packages/starfold_server/_bin/starfold"))
        assert os.readlink(f"/proc/{p.pid}/exe") == str(bundled.resolve())
        status = Path(f"/proc/{p.pid}/status").read_text()
        assert f"\nPPid:\t{os.getpid()}\n" in status
    finally:
        p.terminate()
        p.wait(10)


def test_start_server_with_the_client_extra(with_client, display):
    code = """
import starfold, starfold_server
assert issubclass(starfold_server.ServerStartError, starfold.StarfoldError)
with starfold_server.start_server(args=["--audio-enabled=false"]) as server:
    assert type(server.client()) is starfold.Starfold
    print(*server.client().screenshot().size)
"""
    r = _run(with_client / "bin" / "python", "-I", "-c", code, env={**_env(), "DISPLAY": display})
    assert r.stdout.split() == ["1280", "800"]
