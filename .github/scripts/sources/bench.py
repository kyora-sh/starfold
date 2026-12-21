from pathlib import Path
import re

import update as u

libs = Path("bench/arms/libs.sh")
for name, repo in [("libvpx", "webmproject/libvpx"), ("SVT-AV1", "AOMediaCodec/SVT-AV1"),
                   ("Kvazaar", "ultravideo/kvazaar")]:
    url = f"https://github.com/{repo}.git"
    old, before = u.match(rf"fetch {re.escape(url)} v({u.semver}) ({u.commit}) ", libs.read_text())
    new, sha = u.latest(url, "v")
    if u.number(new) <= u.number(old):
        continue
    u.change(name, old, new, u.compare(repo, "v" + old, "v" + new))
    u.replace(libs, f"{url} v{old} {before}", f"{url} v{new} {sha}")

if u.body:
    u.finish("benchmark libraries")
