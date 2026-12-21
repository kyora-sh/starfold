from pathlib import Path
import re
import subprocess
import sys

import update as u
from archive import x264_abi
from edits import x264_files

url = "https://code.videolan.org/videolan/x264"
root = Path("third_party/x264")
port = root / "vcpkg-port/portfile.cmake"
old = u.match(rf"^set\(ref ({u.commit})\)$", port.read_text())
rev = u.versions["X264_REV"]
if old != u.versions["X264_COMMIT"]:
    sys.exit("x264 pins disagree")
feeds = []
for name, feed, version in [
    ("Debian unstable", "https://sources.debian.org/api/src/x264/",
     lambda d: next(v["version"] for v in d["versions"] if "sid" in v["suites"])),
    ("Homebrew", "https://formulae.brew.sh/api/formula/x264.json", lambda d: d["versions"]["stable"]),
    ("vcpkg", "https://raw.githubusercontent.com/microsoft/vcpkg/master/ports/x264/vcpkg.json",
     lambda d: d["version"]),
]:
    try:
        value = version(u.api(feed))
        if not re.fullmatch(r"r?[0-9][A-Za-z0-9.+~:-]{0,63}", value):
            value = "unavailable"
    except (subprocess.CalledProcessError, ValueError, KeyError, TypeError, StopIteration):
        value = "unavailable"
    value = value.replace("~", " (tilde) ")
    feeds.append(f"{name} ships {value}" if value != "unavailable" else f"{name} unavailable")

u.drop_token()
tree = u.work / "stable"
u.run("git", "clone", "-c", "core.symlinks=false", "-q", "--single-branch", "--branch", "stable", url + ".git", tree)
sha = u.check(u.commit, u.run("git", "rev-parse", "HEAD", cwd=tree))
if old == sha:
    sys.exit()
u.run("git", "merge-base", "--is-ancestor", old, sha, cwd=tree)
count = u.run("git", "rev-list", "--count", "HEAD", cwd=tree)
if int(count) <= int(rev[1:]):
    sys.exit("x264 revision did not increase")
new = "r" + count
u.change("x264", rev, new, f"{url}/-/compare/{old}...{sha}")
u.body.extend(feeds)
u.scan(u.run("git", "log", "--format=%s", f"{old}..{sha}", cwd=tree))

archive = root / f"x264-{sha}.tar.gz"
u.download(f"{url}/-/archive/{sha}/{archive.name}", archive)
with archive.open("rb") as stream:
    abi = x264_abi(stream, sha, tree)
(root / f"x264-{old}.tar.gz").unlink()
u.run("git", "add", "-f", archive)
u.pin("X264_COMMIT", sha)
u.pin("X264_REV", new)
u.apply(x264_files, old, sha, rev, new, abi, u.digest(archive, 512))
build = root / "build.sh"
files = [archive, build, root / "README.md", *root.glob("patches/*"), *root.glob("vcpkg-port/*")]
for bits in (256, 512):
    sums = "".join(f"{u.digest(p, bits)}  {p.relative_to(root)}\n" for p in sorted(files))
    (root / f"SHA{bits}SUMS").write_text(sums)

result = subprocess.run([build, "--check-patches", u.work / "out"], stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
failure = None
if result.returncode:
    known = {str(p.relative_to(root)) for p in root.glob("patches/*")}
    for line in result.stdout.decode(errors="replace").splitlines():
        if line.startswith("applying ") and line[9:] in known:
            failure = line[9:]
    if not failure:
        sys.exit("x264 check failed before applying patches")
else:
    overlay = u.work / "port"
    u.run(build, "--vcpkg-port", overlay)
    version = overlay / "version.diff.in"
    version.write_text(version.read_text().replace("@revision@", count).replace("@short_ref@", sha[:7]))
    patches = u.match(r"^\s*PATCHES\s+([^)]+)\)", port.read_text()).split()
    patches[0] = version.name
    for name in patches:
        failure = u.check_patch(name, "git", "-C", tree, "apply", overlay / name)
        if failure:
            break
u.finish(f"x264 {new}", failure)
