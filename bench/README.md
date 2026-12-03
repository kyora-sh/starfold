# Benchmarks

Tools used to compare starfold with selkies, KasmVNC, noVNC and Neko. Everything runs on a separate Xvfb display (`:2` by default, `BENCH_DISPLAY` to change it), so a
live desktop isn't disturbed.

## Setup

```sh
cc -O2 -o loadgen loadgen.c -lX11 -lXext      # 60 Hz animation with a frame/time marker
cc -O2 -o rootlat rootlat.c -lX11             # marker latency on the root window
env/xvfb.sh & sleep 1; env/openbox.sh &       # 2560x1600 @ 144 DPI, like production
env/starfold.sh                               # starfold on :6902 (STARFOLD_BIN to override)
SELKIES_BIN=/path/to/selkies env/selkies.sh & # selkies on :6912
KASMVNC=/path/to/kasmvncserver XKB_DIR=/path/to/xkb env/kasmvnc.sh &  # KasmVNC (own X server) :5, port 6922
sleep 1; BENCH_DISPLAY=:5 env/openbox.sh &
```

`KASMVNC` is a KasmVNC server package (the directory with `bin/Xvnc` and `share/kasmvnc/www`);
`XKB_DIR` is `xkeyboard_config`'s `share/X11/xkb`. `env/kasmvnc.sh` runs its Xvnc directly with the
settings listed in the script (60 fps cap, JPEG/WebP quality 8-9, video mode up to 1920x1080).

`*.mjs` need Playwright (`PLAYWRIGHT_NODE_MODULES`) and Chromium (`CHROMIUM`).
`py.sh` runs Python with PyAV and websockets through nix-shell.

## Measuring

- `nclient.py starfold|selkies host:port secs [x y]`: native client (FFmpeg decode)
  that reads the marker at (x, y). Reports unique FPS, latency and Mbps. With
  `--media ws|tcp|quic` it speaks protocol 2 and takes the video over the WebSocket, the
  TCP media connection or QUIC (aioquic), and also reports the frame-arrival latency and
  the transport it ended on.
- `netem.sh out.jsonl [secs] [runs] [losses]`: the three media transports through a link
  of 40 ms round trip with packet loss, server and client in network namespaces of their
  own joined by `tunlink.py` (netem in user space, for kernels without `sch_netem`). Needs
  root. `netem_table.py out.jsonl` prints the percentiles per transport with their spread.
- `kclient.py host:port secs [x y]`: native KasmVNC client. Speaks RFB over its
  WebSocket the way KasmVNC's web client does (same pixel format and encodings,
  including JPEG, WebP and CopyRect, continuous updates and fences), keeps a full
  framebuffer, decodes images in parallel and reads the marker after each update.
  Same JSON as `nclient.py`.
- `nkclient.py host:port secs [x y]`: native Neko client. Logs in and signals over
  Neko's WebSocket API like its web client, receives the WebRTC video with aiortc and
  reads the marker from every decoded frame. Needs aiortc (`pip install aiortc`). Same JSON.
- `suite2.sh`: noVNC, Neko and tuned Neko through the same workloads and links as
  `suite.sh`; `cpusuite2.sh`: their server CPU. Start the servers with
  `env/novnc.sh` (x11vnc + websockify + noVNC, as E2B ships them; `X11VNC`, `NOVNC`,
  `WEBSOCKIFY`), `env/neko.sh` (Neko's official image against the benchmark display;
  `NEKO_SHAPE=mbps/rtt` shapes its UDP media with `tc netem` in its own container
  network) or `env/neko-tuned.sh` (60 FPS x264).
- `daytona_bench.py up|run|down`: a Daytona sandbox (default size, 2560x1600 desktop
  with x11vnc + noVNC) with the workloads in it, measured with `kclient.py` through
  Daytona's signed preview proxy (`KC_URL`, `KC_HEADERS`; `KC_CONNECT` to go through
  `shaper.py`). Needs the `daytona` SDK and `DAYTONA_API_KEY`.
- `suite.sh`: every config (`CONFIGS`: selkies with and without picom, starfold and
  KasmVNC with and without picom) x workload
  (Chromium scroll, 1080p and full-screen animation) x link (LAN, 10 Mbps/40 ms,
  5 Mbps/60 ms) via `shaper.py`, a userspace bottleneck proxy.
- `ab.sh <workload> <reps>`: interleaved starfold vs selkies runs.
- `cpusuite.sh`: server CPU (X server + streamer) per workload with one client connected.
- `scroll.html`: the long page `scrolltarget.mjs` smooth-scrolls, with a marker drawn every frame.
- `cpu.sh <pid> <secs>`, `rate.sh <secs>` (starfold `/stats`), `srcfps.py` (true
  source frame rate from the Xvfb framebuffer), `measure.mjs` (in-browser unique FPS; `VIEWPORT=WxH`).
- `inputtest.mjs`, `keytest.sh`: input and clipboard checks through the web client.
- `vs/set.sh <link> <rounds> <run> <results>`: one run of a `bench/vs` set on a VM, CALIB before and after.
  Every set includes an A/A: the first arm in `ARMS` also runs as `<arm>~aa`, the same binary and
  settings, interleaved and rotated with the others (`AA=0` turns it off). Pass the run's index as `<run>`
  so the arm order carries on across runs. `vs/aa.py <run logs...>` judges each arm against the first:
  its spread S is the A/A's CI, and only a shift beyond S with a CI that excludes 0 counts.
  `--usable 500,1000` counts each arm's usable first pictures (settled PSNR >= 25 dB) in the quality
  rounds instead, failed rows included, with a Fisher test against the first arm.
- `ARMS=...,kyora-rfb,kyora-rfb-control`: kyora's dashboard live view (`vs/kyora/vms-viewer.js`, vendored from
  kyora-platform at the commit in `config.mjs`) on x11vnc as kyora runs it. `kyora-rfb` is view only and runs
  quality rounds alone; `kyora-rfb-control` is take control, which types.

## Feature tests

`tests/` drives the web client with Playwright against a running starfold
(`STARFOLD_PORT`, default 6903, started with `--enable-basic-auth=false`) on a test display
(`BENCH_DISPLAY`, default `:3`). The tests that start their own starfold say so below.
For smooth scrolling, start that display with the patched server:
`XVFB=$(nix-build -E 'with import <nixpkgs> {}; callPackage ../xvfb.nix {}')/bin/Xvfb BENCH_DISPLAY=:3 env/xvfb.sh`.

- `smoothtest.mjs <display> <port>`: precise scroll steps reach Chromium pixel by pixel.
- `featuretest.mjs`: wheel/trackpad scrolling, tap, two-finger scroll, long press,
  touch toolbar (uses `target.html`; `SCROLL_PAGE` for the scroll page).
- `cliptest.mjs`, `cliptext.mjs`: PNG and text clipboard in both directions
  (`TEST_PNG`, needs `xclip`).
- `fstest.mjs`, `fsiframe.mjs`: fullscreen toolbar and Keyboard Lock, top level and embedded.
- `resizetest.mjs`: re-fit in a resizable sidebar iframe and at several tab sizes.
- `filestest.mjs`: file panel, uploads (button and drag and drop) and downloads; starts its own starfold.
- `foldertest.mjs`: folders download as zips (checked byte for byte) and upload through
  the API and the folder picker, merged and confined to the root; starts its own starfold.
- `resizedyn.mjs`: dynamic resolution end to end with its own Xvfb (`XVFB`) and starfold:
  desktop follows the window, clamping, decoded size, pointer mapping, zero-copy capture.
- `embed-bridge.mjs`: the embeddable client (`mount()`) end to end through a stand-in for an
  integrator that reaches starfold only through an exec-style byte stream (`embed-gateway.mjs`,
  `embed-relay.mjs`): tickets in the preamble, first frame, a key into an X app (`xev`), 4401
  on a reused or unknown ticket without reconnecting, a new ticket on `connect()`; its own Xvfb
  and starfold, with a password.
- `mictest.mjs`: microphone end to end with a fake 440 Hz microphone, a private PulseAudio
  pipe source and its own starfold (`PULSEAUDIO`: the pulseaudio package).

## macOS

`macos/` tests starfold on a Mac against a running instance (`PORT`, default 6960, started
with `--enable-basic-auth=false`), as raw WebSocket clients plus Playwright
(`playwright-core` and Google Chrome) where a page is the target. They act on the real
desktop (pointer, keyboard, clipboard), so run them when nobody is using the Mac.

- `features.js`: hello, keyframe, cursor image, clipboard text both ways, system audio,
  typing and mouse in a scratch TextEdit document and, with `--enable-resize`, a
  display mode switch and back.
- `input.js`: clicks, typing (symbols, accents, CJK, emoji), Command shortcuts, drag
  selection, pixel and wheel scrolling, cursor shape, on a page in a temporary Chrome.
- `clipimage.js`: clipboard images both ways.
- `mic.js`: a 440 Hz tone through the microphone path (see starfold's log for drops).
- `perf.js`: full-screen animation; viewer FPS, pipeline and encode times.
