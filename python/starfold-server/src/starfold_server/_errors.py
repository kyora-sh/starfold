"""The package's errors: starfold.StarfoldErrors when the client is installed, else Exceptions."""

try:
    from starfold import StarfoldError as _Base
except ImportError:
    _Base = Exception


class BinaryNotFoundError(_Base):
    """No starfold server binary for this platform: neither $STARFOLD_BIN nor a platform wheel's."""


class MissingLibrariesError(_Base):
    """The server binary's shared libraries don't all resolve on this Linux system."""


class ServerStartError(_Base):
    """start_server() failed: the server exited, didn't answer in time, or its port was taken.

    `output` holds the server's last lines of output.
    """

    def __init__(self, message: str, output: str = "") -> None:
        super().__init__(message)
        self.output = output
