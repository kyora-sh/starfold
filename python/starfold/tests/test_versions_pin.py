"""versions.py's check of starfold-server's exact pin on the client: `starfold==<version>` under the
client extra and nowhere else, in pyproject.toml and in a wheel's METADATA."""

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


def _check_pin(kind: str, path: Path, expected: str = "1.2.3") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-I", str(VERSIONS), "check-pin", kind, str(path), "starfold", expected],
        capture_output=True,
        text=True,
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


def _extra(*requirements: str) -> str:
    listed = ", ".join(f'"{r}"' for r in requirements)
    return f"dependencies = []\n[project.optional-dependencies]\nclient = [{listed}]\n"


def test_pyproject_accepts_the_pin_in_the_client_extra(tmp_path):
    r = _check_pin("pyproject", _pyproject(tmp_path, _extra("starfold==1.2.3", "httpx>=0.27")))
    assert r.returncode == 0, r.stderr


@pytest.mark.parametrize(
    "body",
    [
        'dependencies = ["starfold==1.2.3"]\n',
        'dependencies = ["starfold==1.2.3"]\n[project.optional-dependencies]\nclient = ["httpx>=0.27"]\n',
        _extra("starfold>=1.2.3"),
        _extra("starfold~=1.2.3"),
        _extra("starfold==1.2.*"),
        _extra("starfold"),
        _extra("httpx>=0.27"),
        "dependencies = []\n",
        _extra("starfold==1.2.4"),
        "dependencies = [\"starfold==1.2.3; extra == 'client'\"]\n",
        'dependencies = []\n[project.optional-dependencies]\nother = ["starfold==1.2.3"]\n',
        'dependencies = []\n[project.optional-dependencies]\nclient = ["starfold==1.2.3"]\nother = ["starfold>=1"]\n',
        "dependencies = []\n[project.optional-dependencies]\nclient = [\"starfold==1.2.3; extra == 'client'\"]\n",
    ],
    ids=[
        "bare",
        "bare-beside-the-extra",
        "loose",
        "compatible",
        "wildcard",
        "unversioned",
        "missing",
        "no-extras",
        "wrong-version",
        "marker-in-base-dependencies",
        "another-extra",
        "a-second-in-another-extra",
        "marker-inside-the-extra",
    ],
)
def test_pyproject_check_pin_refuses(tmp_path, body):
    assert _check_pin("pyproject", _pyproject(tmp_path, body)).returncode != 0


@pytest.mark.parametrize(
    "headers",
    [
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'", "Provides-Extra: client"],
        ['Requires-Dist: starfold==1.2.3; extra == "client"', "Provides-Extra: client"],
    ],
)
def test_wheel_accepts_the_pin_under_a_declared_client_extra(tmp_path, headers):
    r = _check_pin("wheel", _wheel(tmp_path, headers))
    assert r.returncode == 0, r.stderr


@pytest.mark.parametrize(
    "headers",
    [
        ["Requires-Dist: starfold==1.2.3"],
        ["Requires-Dist: starfold==1.2.3", "Provides-Extra: client"],
        ["Requires-Dist: starfold>=1.2.3 ; extra == 'client'", "Provides-Extra: client"],
        ["Requires-Dist: starfold ; extra == 'client'", "Provides-Extra: client"],
        ["Requires-Dist: httpx>=0.27 ; extra == 'client'", "Provides-Extra: client"],
        ["Requires-Dist: starfold==1.2.4 ; extra == 'client'", "Provides-Extra: client"],
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'"],
        ["Requires-Dist: starfold==1.2.3 ; extra == 'client'", "Provides-Extra: other"],
        ["Requires-Dist: starfold==1.2.3 ; extra == \"client'", "Provides-Extra: client"],
        ["Requires-Dist: starfold==1.2.3 ; extra == 'other'", "Provides-Extra: client", "Provides-Extra: other"],
        ["Requires-Dist: starfold==1.2.3 ; sys_platform == 'win32'", "Provides-Extra: client"],
        [
            "Requires-Dist: starfold==1.2.3 ; extra == 'client'",
            "Requires-Dist: starfold>=1",
            "Provides-Extra: client",
        ],
    ],
    ids=[
        "bare",
        "bare-with-the-extra-declared",
        "loose",
        "unversioned",
        "missing",
        "wrong-version",
        "extra-not-declared",
        "another-extra-declared",
        "mismatched-quotes",
        "another-extra",
        "another-marker",
        "a-second-requirement",
    ],
)
def test_wheel_check_pin_refuses(tmp_path, headers):
    assert _check_pin("wheel", _wheel(tmp_path, headers)).returncode != 0
