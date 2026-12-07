"""versions.py's check of starfold-server's exact pin on the client: bare, or under a declared client
extra and no other marker, in pyproject.toml and in a wheel's METADATA."""

import subprocess
import sys
import zipfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
VERSIONS = ROOT / ".github" / "release" / "versions.py"

pytestmark = [
    pytest.mark.skipif(not VERSIONS.is_file(), reason="needs the repository checkout"),
    pytest.mark.skipif(sys.version_info < (3, 11), reason="versions.py reads TOML with tomllib"),
]


def _pin(kind: str, path: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-I", str(VERSIONS), "pin", kind, str(path), "starfold"], capture_output=True, text=True
    )


def _pyproject(tmp_path: Path, body: str) -> Path:
    p = tmp_path / "pyproject.toml"
    p.write_text(f'[project]\nname = "starfold-server"\nversion = "1.2.3"\n{body}')
    return p


def _wheel(tmp_path: Path, headers: list[str]) -> Path:
    w = tmp_path / "starfold_server-1.2.3-py3-none-any.whl"
    meta = "Metadata-Version: 2.4\nName: starfold-server\nVersion: 1.2.3\n" + "".join(f"{h}\n" for h in headers)
    with zipfile.ZipFile(w, "w") as z:
        z.writestr("starfold_server-1.2.3.dist-info/METADATA", meta)
    return w


@pytest.mark.parametrize(
    "body",
    [
        'dependencies = []\n[project.optional-dependencies]\nclient = ["starfold==1.2.3", "httpx>=0.27"]\n',
        'dependencies = ["starfold==1.2.3"]\n',
    ],
)
def test_pyproject_pin_in_the_client_extra_or_bare(tmp_path, body):
    r = _pin("pyproject", _pyproject(tmp_path, body))
    assert (r.returncode, r.stdout.strip()) == (0, "1.2.3"), r.stderr


@pytest.mark.parametrize(
    "body",
    [
        "dependencies = [\"starfold==1.2.3; extra == 'client'\"]\n",
        'dependencies = []\n[project.optional-dependencies]\nother = ["starfold==1.2.3"]\n',
        "dependencies = []\n[project.optional-dependencies]\nclient = [\"starfold==1.2.3; extra == 'client'\"]\n",
    ],
    ids=["marker-in-base-dependencies", "another-extra", "marker-inside-the-extra"],
)
def test_pyproject_refuses_a_pin_outside_a_plain_client_extra(tmp_path, body):
    assert _pin("pyproject", _pyproject(tmp_path, body)).returncode != 0


@pytest.mark.parametrize(
    "headers",
    [
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'", "Provides-Extra: client"],
        ['Requires-Dist: starfold==1.2.3; extra == "client"', "Provides-Extra: client"],
        ["Requires-Dist: starfold==1.2.3"],
    ],
)
def test_wheel_pin_under_a_declared_client_extra_or_bare(tmp_path, headers):
    r = _pin("wheel", _wheel(tmp_path, headers))
    assert (r.returncode, r.stdout.strip()) == (0, "1.2.3"), r.stderr


@pytest.mark.parametrize(
    "headers",
    [
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'"],
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'", "Provides-Extra: other"],
        ["Requires-Dist: starfold==1.2.3 ; extra == \"client'", "Provides-Extra: client"],
        ["Requires-Dist: starfold==1.2.3 ; extra == 'other'", "Provides-Extra: other"],
        ["Requires-Dist: starfold==1.2.3 ; sys_platform == 'win32'"],
    ],
    ids=["extra-not-declared", "another-extra-declared", "mismatched-quotes", "another-extra", "another-marker"],
)
def test_wheel_refuses_a_pin_outside_a_declared_client_extra(tmp_path, headers):
    assert _pin("wheel", _wheel(tmp_path, headers)).returncode != 0
