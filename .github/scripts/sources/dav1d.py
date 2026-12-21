from pathlib import Path
import sys

import update as u
from edits import dav1d_note

build = Path("packages/web/dav1d/build.sh")
old = u.match(rf"^DAV1D=({u.semver})$", build.read_text())
previous = u.match(rf"^DAV1D_COMMIT=({u.commit})$", build.read_text())
sdk = u.match(r"^WASI_SDK=([0-9]+)$", build.read_text())
tag, commit = u.latest("https://github.com/videolan/dav1d.git")
release = u.api("https://api.github.com/repos/WebAssembly/wasi-sdk/releases/latest")
latest = u.check(r"wasi-sdk-[0-9]+", release["tag_name"]).removeprefix("wasi-sdk-")
new = max(old, tag, key=u.number)
wasi = max(sdk, latest, key=int)
if new == old and wasi == sdk:
    sys.exit()

if new != old:
    u.change("dav1d", old, new, u.compare("videolan/dav1d", previous, commit))
    u.replace(build, f"DAV1D_COMMIT={previous}", f"DAV1D_COMMIT={commit}")
else:
    commit = previous
if wasi != sdk:
    link = u.compare("WebAssembly/wasi-sdk", f"wasi-sdk-{sdk}", f"wasi-sdk-{wasi}")
    u.change("wasi-sdk", sdk, wasi, link)
    u.scan(release["body"] or "")

u.drop_token()
for key, name, before, after, url in [
    ("DAV1D", "dav1d", old, new, f"https://github.com/videolan/dav1d/archive/{commit}.tar.gz"),
    ("WASI_SDK", "wasi-sdk", sdk, wasi,
     f"https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-{wasi}/wasi-sdk-{wasi}.0-x86_64-linux.tar.gz"),
]:
    sha = u.download(url, u.work / f"{name}.tar.gz")
    previous = u.match(rf"^{key}_SHA256=([0-9a-f]{{64}})$", build.read_text())
    if before == after and previous != sha:
        sys.exit(f"{name} checksum changed without a new version")
    u.replace(build, f"{key}={before}\n", f"{key}={after}\n")
    u.replace(build, f"{key}_SHA256={previous}", f"{key}_SHA256={sha}")

u.body.append(dav1d_note)
u.finish(f"dav1d {new}", draft=True)
