from pathlib import Path
import re
import subprocess
import sys

import update as u
from edits import libaom_files

u.drop_token()
url = "https://aomedia.googlesource.com/aom"
crate = Path("crates/starfold-aom-sys")
manifest = crate / "Cargo.toml"
base, old = u.match(rf'^version = "({u.semver})\+libaom\.({u.semver})"$', manifest.read_text())
before = u.run("git", "rev-parse", f"HEAD:{crate}/aom")
new, sha = u.latest(url, "v")
if u.number(new) <= u.number(old):
    if old == new and before != sha:
        sys.exit("libaom tag moved")
    sys.exit()

tree = u.work / "aom"
u.run("git", "init", "-q", tree)
u.run("git", "fetch", "-q", "--no-tags", url, sha, before, cwd=tree)
u.run("git", "-c", "core.symlinks=false", "checkout", "-q", "--detach", "FETCH_HEAD", cwd=tree)
if u.run("git", "rev-parse", "HEAD", cwd=tree) != sha:
    sys.exit("libaom tag moved during checkout")
span = f"{before}..{sha}"
u.change("libaom", old, new, f"{url}/+log/{span}")
u.scan(u.run("git", "log", "--format=%s", span, cwd=tree))
headers = subprocess.check_output(["git", "diff", "-z", "--name-only", "--no-renames", span,
                                   "--", "aom/*.h"], cwd=tree).decode().split("\0")[:-1]
for name in headers:
    u.check(r"aom/[A-Za-z0-9_]+\.h", name)
u.body.append("Check layout.c and the bindings in src if public headers changed.\n"
              "Changed headers\n" + ("\n".join(headers) or "None"))

for notice in sorted(Path("third_party/libaom").iterdir()):
    path = notice.name
    if path.startswith("LICENSE-"):
        path = f"third_party/{path.removeprefix('LICENSE-')}/LICENSE"
    entry = u.run("git", "ls-tree", sha, "--", path, cwd=tree)
    if not entry:
        sys.exit(f"missing upstream notice {path}")
    u.check(rf"100644 blob {u.commit}\t{re.escape(path)}", entry)
    oid = entry.split()[2]
    content = subprocess.check_output(["git", "cat-file", "blob", oid], cwd=tree)
    if notice.read_bytes() != content:
        notice.write_bytes(content)
        u.body.append(f"Updated {notice}")

u.apply(libaom_files, base, old, new, before, sha)
u.run("git", "update-index", "--cacheinfo", f"160000,{sha},{crate}/aom")

checker = u.work / "check"
u.run("rustc", "--edition=2021", Path(__file__).with_name("check-aom.rs"), "-o", checker)
failure = None
for path in sorted((crate / "patches").glob("*.patch")):
    failure = u.check_patch(path.name, checker, tree, path)
    if failure:
        break
u.finish(f"libaom {new}", failure)
