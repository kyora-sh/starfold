<p align="center">
  <img src="assets/starfold-header.svg" width="100%" alt="starfold: low-latency desktop streaming to the browser">
</p>

<p align="center">
  Streams a desktop to a plain browser tab: an X11 display, a Mac's screen or a Windows desktop.<br>
  One binary on the server, nothing to install for the viewer, HTTP APIs for agents.
</p>

<p align="center">
  <a href="LICENSE"><img alt="source licence: MIT" src="https://img.shields.io/badge/source-MIT-000000"></a>
  <a href="https://github.com/kyora-sh/starfold/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/kyora-sh/starfold/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://www.npmjs.com/package/@starfold/server"><img alt="npm version" src="https://img.shields.io/npm/v/@starfold/server?color=000000"></a>
  <a href="https://pypi.org/project/starfold-server/"><img alt="PyPI version" src="https://img.shields.io/pypi/v/starfold-server?color=000000"></a>
  <a href="https://crates.io/crates/starfold"><img alt="crates.io version" src="https://img.shields.io/crates/v/starfold?color=000000"></a>
</p>

## tl;dr

- **Hardware encoding** is automatic on a Mac: VideoToolbox, H.264 and HEVC. VA-API, NVENC, Media
  Foundation and Quick Sync are built in but experimental and opt-in; the first three also do AV1.
- **Software encoding** otherwise: AV1 through a tuned libaom in every build, H.264 through a tuned
  x264 in the x264 build.
- **The codec is negotiated per viewer.** The server offers what it can encode, the browser says what
  it can decode, and the best match wins.
- **QUIC or WebSocket.** Video and audio go over QUIC where it gets through, over the WebSocket
  otherwise. Input always goes over the WebSocket.

How each works: [Encoders](docs/content/docs/server/encoders.mdx) and
[Transport](docs/content/docs/server/transport.mdx).

## Quick start

On Linux (Ubuntu 24.04 or newer), with Node 20 or newer:

```sh
sudo apt install xvfb xterm libyuv0 libopus0 libpulse0
Xvfb :1 -screen 0 1920x1080x24 &
DISPLAY=:1 npx @starfold/server
```

It streams display :1 and prints a link that signs you in. Open the link in a browser on the same
machine, and start something on the display from another shell: `DISPLAY=:1 xterm`. On a Mac (Apple
silicon) or a Windows PC (x86_64), `npx @starfold/server` alone streams that machine's own screen.

Browsers decode video only on HTTPS pages and on `localhost`. To watch from another machine, forward
the port over SSH, or put starfold behind a TLS proxy and name its host with `--allowed-hosts`.

More: [Quick start](docs/content/docs/quickstart.mdx),
[Auth and network](docs/content/docs/server/auth-and-network.mdx).

## Install

|                                  | npm                                                                  | PyPI                                                           | crates.io                                       |
| -------------------------------- | -------------------------------------------------------------------- | -------------------------------------------------------------- | ----------------------------------------------- |
| Server, the `starfold` command   | [`@starfold/server`](https://www.npmjs.com/package/@starfold/server) | [`starfold-server`](https://pypi.org/project/starfold-server/) | [`starfold`](https://crates.io/crates/starfold) |
| Client for agents and scripts    | [`starfold`](https://www.npmjs.com/package/starfold)                 | [`starfold`](https://pypi.org/project/starfold/)               |                                                 |
| Browser client for your own page | [`@starfold/web`](https://www.npmjs.com/package/@starfold/web)       |                                                                |                                                 |

Prebuilt binaries for Linux (x86_64, aarch64), macOS (Apple silicon) and Windows (x86_64) are on the
[releases page](https://github.com/kyora-sh/starfold/releases), in two builds:

- **Default** (`starfold-<version>-<platform>`): AV1 from libaom in software. MIT. The npm and PyPI
  packages carry this one.
- **x264** (`starfold-x264-<version>-<platform>`): adds H.264 from x264, for browsers that can't
  decode AV1 themselves, for H.264 recordings and for older clients. GPL-3.0-or-later.

On Linux both need glibc 2.39 or newer (Ubuntu 24.04 or newer) and
`sudo apt install libyuv0 libopus0 libpulse0`; in releases up to 0.5.0 the x264 build also needs
`libx264-164`. On macOS and Windows nothing beyond the system.
[Install the server](docs/content/docs/install/server.mdx) has checksums, what each archive holds and
the other platforms.

## Features

- **Plays in the browser.** Chrome and Edge 94+, Firefox 130+ on the desktop, Safari 16.4+, iPhone
  and iPad, with WebCodecs. Where a browser can't decode AV1, the page brings dav1d compiled to
  WebAssembly. [Which browsers work](docs/content/docs/browser-client.mdx#which-browsers-work)

- **The whole desktop, not only its picture.** Mouse, keyboard and touch, the clipboard, desktop
  audio and the microphone, file transfer, and a resolution that can follow the viewer's window.

- **Made for agents too.** Screenshots, input, MP4 recordings, and `/wait`, which returns when the
  screen has settled or changed, over plain HTTP or the TypeScript and Python clients.
  [Recipes](docs/content/docs/recipes.mdx), [HTTP API](docs/content/docs/server/http-api.mdx)

- **Goes wherever a web page goes.** One WebSocket is enough: it passes reverse proxies, tunnels and
  sandbox preview URLs, with no TURN server. QUIC comes on top where its UDP port can be reached.

- **Embeddable.** `mount()` puts the same client into an element of your own page and reconnects when
  asked to. [Browser client](docs/content/docs/browser-client.mdx)

- **Asks for a password by default.** It answers only for IP addresses, `localhost` and the hosts you
  name, and only to its own page. `--read-only` lets viewers watch and not touch. On Linux it listens
  on all addresses, on a Mac or a Windows PC on `127.0.0.1`. It serves plain HTTP, so away from
  `localhost` put it behind TLS. [SECURITY.md](SECURITY.md)

On Linux, starfold streams X11 displays, Xvfb included; Wayland is not supported yet.

## Benchmarks

Video on QUIC and on the WebSocket, on a link that loses packets: 1920x1080 at 60 fps and 8 Mbit/s,
40 ms round trip, medians of three runs with a native viewer ([`bench/netem.sh`](bench/netem.sh)).
Latency is until a frame arrives, not until it is shown.

| Packet loss | QUIC, frames per second | WebSocket, frames per second | QUIC, p95 latency | WebSocket, p95 latency |
| ----------- | ----------------------: | ---------------------------: | ----------------: | ---------------------: |
| 0 %         |                    60.0 |                         60.0 |           36.9 ms |                36.0 ms |
| 1 %         |                    59.8 |                         28.5 |           73.8 ms |               441.9 ms |
| 3 %         |                    56.8 |                          7.5 |           91.2 ms |              1142.4 ms |

[starfold against noVNC, November 2026](bench/results/2026-11-starfold-vs-novnc.md) has frame rate,
key-to-paint latency, picture quality and bandwidth on a LAN and on 20 and 2 Mbit/s links, with the
method, its caveats and the raw cells. The harness is in [`bench/vs/`](bench/vs).

## Documentation

- [Getting started](docs/content/docs/index.mdx) and the
  [quick start](docs/content/docs/quickstart.mdx)
- Install: [server](docs/content/docs/install/server.mdx),
  [clients](docs/content/docs/install/clients.mdx)
- Server: [flags](docs/content/docs/server/flags.mdx),
  [encoders](docs/content/docs/server/encoders.mdx),
  [transport](docs/content/docs/server/transport.mdx),
  [auth and network](docs/content/docs/server/auth-and-network.mdx),
  [unix socket](docs/content/docs/server/unix-socket.mdx),
  [platforms](docs/content/docs/server/platforms.mdx),
  [HTTP API](docs/content/docs/server/http-api.mdx),
  [recordings](docs/content/docs/server/recordings.mdx),
  [file transfer](docs/content/docs/server/files.mdx)
- Clients: [browser](docs/content/docs/browser-client.mdx),
  [TypeScript](docs/content/docs/sdk/typescript.mdx), [Python](docs/content/docs/sdk/python.mdx)
- [Recipes for agents](docs/content/docs/recipes.mdx),
  [releases and licences](docs/content/docs/releases.mdx), [changelog](CHANGELOG.md)

## Build from source

Rust (CI builds with the version pinned in [`.github/pins.env`](.github/pins.env)), a C++ compiler,
clang and the native libraries. On Ubuntu 24.04:

```sh
sudo apt install build-essential git clang libclang-dev pkg-config esbuild cmake perl nasm \
  libyuv-dev libopus-dev libpulse-dev libxcb1-dev
git clone --recursive https://github.com/kyora-sh/starfold && cd starfold
cargo build --release   # target/release/starfold
```

`--features x264` adds the system's x264 and needs `libx264-dev`; that binary is GPL-3.0-or-later.
`nix-shell --arg withRust true` has every dependency.
[From source](docs/content/docs/install/server.mdx#from-source) covers macOS, Windows, the pinned
libaom and the patched x264 of the releases.

- `crates/`: the server, and the libaom build
- `packages/`: the browser client, the TypeScript client and the npm server package
- `python/`: the Python client and the PyPI server package
- `docs/`: the documentation site
- `bench/`: benchmarks and their results

## Licensing

The source code is MIT ([LICENSE](LICENSE)). What a binary is distributed under depends on the build,
and `starfold --version` names it:

- **Default build: MIT.** It links libaom (BSD-2-Clause, with small fixes that
  [THIRD_PARTY.md](THIRD_PARTY.md) lists, and the Alliance for Open Media Patent License 1.0)
  statically.
- **x264 build (`--features x264`): GPL-3.0-or-later**, as a combined work with x264
  (GPL-2.0-or-later).
- **Compiler runtimes.** A binary built with GCC includes GCC's runtime code (on Linux its startup
  files; the prebuilt Windows binaries also its C++ runtime libraries) under GPL-3.0-or-later with the
  GCC Runtime Library Exception, which permits distributing the binary under MIT. A Linux binary also
  includes glibc's startup files, under LGPL-2.1-or-later with permission to link them into any
  program. The macOS binaries have neither.
- **Sources.** Releases after 0.5.0 attach [x264](third_party/x264/README.md), libaom, Opus for macOS
  and Windows, libyuv for Windows, their patches, the vcpkg ports and the locked Rust crates.
- **The `starfold` crate** on crates.io is `MIT AND BSD-2-Clause AND OFL-1.1`: besides starfold's code
  it ships the web client's dav1d.wasm (dav1d, BSD-2-Clause) and the Inter font (OFL-1.1).

[Releases and licences](docs/content/docs/releases.mdx#licences) has the details, and
[THIRD_PARTY.md](THIRD_PARTY.md) every bundled component and what each published package carries.
