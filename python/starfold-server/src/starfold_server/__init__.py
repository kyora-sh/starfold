"""Start a starfold server on this machine from Python; with the client extra, the client it hands back
is the starfold package's."""

from typing import TYPE_CHECKING

from ._native import LocalServer, binary_path, check_libraries, start_server

if TYPE_CHECKING:
    from ._errors import BinaryNotFoundError, MissingLibrariesError, ServerStartError

__all__ = [
    "BinaryNotFoundError",
    "LocalServer",
    "MissingLibrariesError",
    "ServerStartError",
    "binary_path",
    "check_libraries",
    "start_server",
]

_ERRORS = frozenset({"BinaryNotFoundError", "MissingLibrariesError", "ServerStartError"})


def __getattr__(name: str) -> type[Exception]:
    """The errors, from a module that imports the client when it is installed: not at `import starfold_server`,
    which the `starfold` command runs."""
    if name in _ERRORS:
        from . import _errors

        return getattr(_errors, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
