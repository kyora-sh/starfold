# starfold-server (Python)

The starfold server for Python: its binary, the `starfold` command, and `start_server()`, which
starts a server on this machine and hands you a [`starfold`](https://pypi.org/project/starfold/) client
signed in to it.

From 0.4.1 it depends on nothing on its own (up to 0.4.0 it installed the client): the binary
and the `starfold` command, which imports only Python's standard library before it runs the
binary (on Linux and macOS the binary replaces the command's process; on Windows it runs as a
child process).

```sh
uv add starfold-server   # or: pip install starfold-server
starfold --version
```

`start_server()` and `LocalServer`'s clients need the client, which the `client` extra installs
at the same version. Without it they raise an `ImportError` that says so.

```sh
uv add "starfold-server[client]"   # or: pip install "starfold-server[client]"
```

There are wheels for Linux x86_64 and aarch64 (glibc 2.39+), macOS arm64 and Windows x86_64,
each with the default (MIT) build's binary of that platform's release archive. Elsewhere (musl,
an older glibc, Intel macOS, Windows on Arm) pip finds no distribution of it: install its pure
wheel, `starfold_server-<version>-py3-none-any.whl` from the
[GitHub release](https://github.com/kyora-sh/starfold/releases), and set `STARFOLD_BIN` to a
starfold binary built for the platform; or install `starfold`, the client alone, which works
against a server running elsewhere.

From a checkout: `uv add --editable path/to/starfold/python/starfold-server --extra client` (with
`STARFOLD_BIN` set to a built binary, since a checkout carries none).

```python
from starfold_server import start_server

with start_server() as server:  # loopback, a free port, a generated password
    sf = server.client()  # a starfold.Starfold, signed in already
    sf.screenshot().save("desktop.png")
```

`start_server()` listens on 127.0.0.1 unless you pass `addr=`; `port=`, `password=` (an
empty one counts as none), `args=` (more server flags, `starfold --help`), `env=` (merged onto
this process's environment), `cwd=`, `binary=` (default `binary_path()`) and `timeout=`
(seconds until it answers, default 30) are optional. If the server exits, doesn't answer in
time or can't have its port, it raises `ServerStartError` with the server's last output in
`output`. It returns a `LocalServer` with `url`, `password`, `process`, `stderr_tail` (the
server's last lines of output), `client()`, `async_client()` and `close()`; the server stops on
`close()`, at the end of the `with` block, at exit, and when your process ends, however it
ends. On Linux and macOS `process` is a small `sh` guard whose child is the server. On Linux it
needs a display (`DISPLAY`, e.g. from Xvfb); it doesn't start one.

`binary_path()` is the binary: `$STARFOLD_BIN` if set, else the wheel's. The `starfold` command
runs it (`starfold --help`). `BinaryNotFoundError`, `MissingLibrariesError` and
`ServerStartError` are `starfold.StarfoldError`s when the client is installed, and plain
`Exception`s without it.

On Linux the server uses the system's libyuv, Opus and PulseAudio libraries and needs glibc
2.39 or newer (Ubuntu 24.04 or newer):

```sh
sudo apt install libyuv0 libopus0 libpulse0
```

Without them, `start_server()` and `starfold` say which libraries are missing.

## From 0.4.1

Up to 0.4.0, `pip install starfold-server` also installed the client (`starfold` and httpx).
From 0.4.1 that takes `pip install "starfold-server[client]"`; without it, `import starfold`
raises `ModuleNotFoundError`, and `start_server()`, `LocalServer.client()` and
`LocalServer.async_client()` raise an `ImportError` naming the extra. The `starfold` command,
`binary_path()` and `check_libraries()` need nothing else.

## From 0.3.2

Up to 0.3.2 all of this was in the `starfold` package: `pip install starfold` and
`starfold.start_server(...)` become `pip install "starfold-server[client]"` and
`starfold_server.start_server(...)` (in 0.4.0 the plain `pip install starfold-server` brought
the client too), and `LocalServer`, `binary_path`, `check_libraries`,
`BinaryNotFoundError`, `MissingLibrariesError` and `ServerStartError` are imported from
`starfold_server`. `pip install "starfold[pillow]"` with the server becomes
`pip install "starfold-server[client]" "starfold[pillow]"`, and `uvx starfold` / `pipx run starfold`
become `uvx --from starfold-server starfold` / `pipx run --spec starfold-server starfold`. The
client's imports (`Starfold`, `AsyncStarfold`, `act`, `StarfoldError` and the client's other
errors) stay in `starfold`. Staying on `starfold==0.3.2` changes nothing: it still carries the server.

## Tests

```sh
uv run pytest                                      # unit tests, no server
STARFOLD_BIN=../../target/release/starfold uv run pytest -m integration   # Linux, Xvfb + xterm
```

`tests/test_wheel.py` installs the built wheel in fresh environments, alone and with `[client]`
(Linux, uv and Xvfb; CI's Python job runs it): set `STARFOLD_WHEEL` to `uv build --wheel`'s
wheel, `STARFOLD_CLIENT_WHEEL` to the client's and `STARFOLD_WHEEL_BIN` to a release's Linux
binary.
