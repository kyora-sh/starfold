# x264 source

After 0.5.0, starfold x264 releases statically link modified x264 r3222 (GPL-2.0-or-later).
The combined binary is GPL-3.0-or-later. The default MIT build omits x264.

| Platform | Source | Build |
| --- | --- | --- |
| Linux x86_64 | r3222 + patches | `build.sh` |
| Linux aarch64 | r3222 + patches | `build.sh --host aarch64-linux-gnu` |
| macOS arm64 | r3222 + patches | `build.sh`, deployment target 11.0 |
| Windows x86_64 | r3222 + patches | vcpkg (`VCPKG_BASELINE` in `.github/pins.env`) with the overlay's build fixes |

The original source is `x264-b35605ace3ddf7c1a5d67a2eb553f034aef41d55.tar.gz`.
Its SHA-512 matches the pin in `vcpkg-port/portfile.cmake`. Patch headers give authors and dates.

| Patch | Purpose |
| --- | --- |
| 0001 | Skip analysis of constant macroblocks when x264 would encode a zero-motion skip. |
| 0002 | Copy only macroblocks that changed since the input buffer was last used. |
| 0003 | Refilter only low-resolution blocks affected by changed input. |
| 0004 | Use SIMD for luma runs and copy whole frames for large changes. |
| 0005 | Clamp emergency QPs like the full analysis path before deciding to skip. |
| 0006 | Align luma runs to 64 bytes for AVX-512 copies. |
| 0007 | Avoid reading another thread's slice table entries on the first row of a slice. |
| 0008 | Mark each modified source file with the changes and their dates. |
| 0009 | Use optional vertical scroll hints in the motion search. |
| 0010 | Reuse the low-resolution analysis of macroblocks whose input and neighbours are unchanged. |
| 0011 | Copy and count runs of constant macroblocks at once. |
| 0012 | Let the caller choose which references to retain and offer one of them. |
| 0013 | Keep the QP a constant macroblock was coded at while it is copied, behind a parameter; off without `b_mb_info` and with deblocking, AQ, QP-RD, weighted prediction, intra refresh or frame threads. |
| 0014 | With 0013's parameter, report the QP each macroblock was coded at, next to the one its picture was planned at. |
| 0015 | With 0013's parameter, a forced QP codes constant macroblocks again only if they are coarser, or have a residual at the same QP; the closer version stays. |
| 0016 | Let the caller hold back constant macroblocks at a forced QP; all that can be a P_SKIP with a zero vector are copied and keep the QP they were coded at. |
| 0017 | Let the caller limit the bytes a picture spends on constant macroblocks; the rest is held back as with 0016, and marked. |
| 0018 | Keep the previous picture's motion vectors over a picture at a forced QP, for the next one to predict from; needs 0013's parameter. |

## Build

On Linux or macOS, from a starfold checkout with its usual build dependencies, Git and
NASM on x86, run the following commands with a fresh output directory.

```sh
STARFOLD_X264_LIB=$(third_party/x264/build.sh target/x264) &&
  export STARFOLD_X264_LIB &&
  cargo build --release --locked --features x264
```

The script verifies the archive and patches, applies them in order and builds a static
library with assembly and threads enabled. To rebuild from release files, unpack
`x264-starfold-r3222-patches.tar.gz` beside the original tarball and run `./build.sh out`.
CI compares streams against `--stock` on the same machine because output can differ by CPU.

For Windows, run `third_party/x264/build.sh --vcpkg-port vcpkg-port` or unpack
`x264-starfold-r3222-vcpkg-port.tar.gz`. To build x264 offline, copy the attached source
tarball to vcpkg's downloads directory as
`videolan-x264-b35605ace3ddf7c1a5d67a2eb553f034aef41d55.tar.gz`.
If stock x264 is already installed for the triplet, remove it first with
`vcpkg remove x264 --triplet x64-mingw-static` (adjust the triplet as needed).
Add `--overlay-ports=vcpkg-port` to
`vcpkg install x264 libyuv opus` with the triplet used by starfold
(`x64-mingw-static` for releases). Build starfold with `--features x264`.
On Windows, after switching between the overlay and stock vcpkg x264, run `cargo clean` before building.

Without the archive override or overlay, source builds use stock x264 from the system.

Both flavours statically link Opus on macOS and Windows and libyuv on Windows.
The release attaches Homebrew's `opus-<version>.tar.gz` for macOS and
`opus-<version>-vcpkg.tar.gz` and `libyuv-<commit>.tar.gz` for Windows.
`vcpkg-ports-<commit>.tar.gz` holds both Windows ports and their patches.
