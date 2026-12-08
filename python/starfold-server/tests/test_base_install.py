"""starfold-server without its client extra: the package and the `starfold` command import nothing
outside the standard library, and what needs the client says how to install it."""

import os
import stat
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

PROJECT = Path(__file__).resolve().parents[1]
EXTRA = "pip install 'starfold-server[client]'"
WITHOUT_CLIENT = "import sys\nsys.modules['starfold'] = None\nsys.modules['httpx'] = None\n"

posix_only = pytest.mark.skipif(sys.platform == "win32", reason="a shell script stands in for the binary")


def _python(code: str, *, client: bool = True, env: dict[str, str] | None = None) -> str:
    src = ("" if client else WITHOUT_CLIENT) + textwrap.dedent(code)
    r = subprocess.run([sys.executable, "-c", src], capture_output=True, text=True, env=env)
    assert r.returncode == 0, r.stderr
    return r.stdout.strip()


@pytest.mark.parametrize(
    "statement",
    [
        "import starfold_server._native",
        "from starfold_server._native import main",
        "import starfold_server",
        "from starfold_server import LocalServer, binary_path, check_libraries, start_server",
    ],
)
def test_importing_loads_only_the_standard_library(statement):
    new = _python(
        f"""
        import sys
        before = set(sys.modules)
        {statement}
        new = {{m.partition(".")[0] for m in set(sys.modules) - before}}
        print(sorted(new - set(sys.stdlib_module_names) - {{"starfold_server"}}))
        """
    )
    assert new == "[]"


def test_the_package_and_its_errors_import_without_the_client():
    bases = _python(
        """
        import starfold_server
        from starfold_server import BinaryNotFoundError, MissingLibrariesError, ServerStartError
        print(*(e.__mro__[1].__name__ for e in (BinaryNotFoundError, MissingLibrariesError, ServerStartError)))
        """,
        client=False,
    )
    assert bases == "Exception Exception Exception"


def test_binary_path_without_the_client(tmp_path):
    out = _python(
        """
        import starfold_server
        try:
            starfold_server.binary_path()
        except starfold_server.BinaryNotFoundError as e:
            print(e)
        """,
        client=False,
        env={**os.environ, "STARFOLD_BIN": str(tmp_path / "nope")},
    )
    assert out == f"STARFOLD_BIN is {tmp_path / 'nope'}, which isn't a file"


@posix_only
def test_the_command_runs_the_binary_without_the_client(tmp_path):
    fake = tmp_path / "starfold"
    fake.write_text('#!/bin/sh\nprintf "%s|" "$@"\n')
    fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
    out = _python(
        """
        import sys
        sys.argv[1:] = ["attach", "--help"]
        from starfold_server._native import main
        main()
        """,
        client=False,
        env={**os.environ, "STARFOLD_BIN": str(fake), "PATH": ""},
    )
    assert out == "attach|--help|"


def test_start_server_without_the_client_names_the_extra(tmp_path):
    out = _python(
        """
        from starfold_server import start_server
        try:
            start_server(binary="/nonexistent/starfold")
        except ImportError as e:
            print(e)
        """,
        client=False,
    )
    assert EXTRA in out


@pytest.mark.parametrize("method", ["client", "async_client"])
def test_local_server_clients_without_the_client_name_the_extra(method):
    out = _python(
        f"""
        from starfold_server import LocalServer
        server = LocalServer.__new__(LocalServer)
        server.url, server.password, server._client = "http://127.0.0.1:1", "pw", None
        try:
            server.{method}()
        except ImportError as e:
            print(e)
        """,
        client=False,
    )
    assert EXTRA in out


def test_errors_pickled_under_their_old_module_load():
    """0.4.0 defined the errors in _native, so a pickle made then names starfold_server._native."""
    import pickle

    import starfold_server

    for name in ("BinaryNotFoundError", "MissingLibrariesError", "ServerStartError"):
        old = b"\x80\x04c" + b"starfold_server._native\n" + name.encode() + b"\n."
        assert pickle.loads(old) is getattr(starfold_server, name)


def test_the_client_is_an_extra_at_the_packages_version():
    tomllib = pytest.importorskip("tomllib")
    project = tomllib.loads((PROJECT / "pyproject.toml").read_text())["project"]
    assert project.get("dependencies", []) == []
    assert project["optional-dependencies"]["client"] == [f"starfold=={project['version']}", "httpx>=0.27"]
