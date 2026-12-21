from pathlib import Path
import re
import subprocess
import sys
import tarfile

import update as u

url = "https://code.videolan.org/videolan/x264"
root = Path("third_party/x264")
port = root / "vcpkg-port/portfile.cmake"
old = u.match(rf"^set\(ref ({u.commit})\)$", port.read_text())
rev = u.versions["X264_REV"]
if old != u.versions["X264_COMMIT"]:
    sys.exit("x264 pins disagree")
tree = u.work / "stable"
u.run("git", "clone", "-q", "--single-branch", "--branch", "stable", url + ".git", tree)
sha = u.run("git", "rev-parse", "HEAD", cwd=tree)
if old == sha:
    sys.exit()
u.run("git", "merge-base", "--is-ancestor", old, sha, cwd=tree)
count = u.run("git", "rev-list", "--count", "HEAD", cwd=tree)
if int(count) <= int(rev[1:]):
    sys.exit("x264 revision did not increase")
new = "r" + count
u.change("x264", rev, new, f"{url}/-/compare/{old}...{sha}")
u.scan(u.run("git", "log", "--format=%s", f"{old}..{sha}", cwd=tree))

archive = root / f"x264-{sha}.tar.gz"
u.download(f"{url}/-/archive/{sha}/{archive.name}", archive)
with tarfile.open(archive) as tar:
    header = tar.extractfile(f"x264-{sha}/x264.h").read().decode()
abi = u.match(r"^#define X264_BUILD\s+([0-9]+)$", header)
(root / f"x264-{old}.tar.gz").unlink()
u.run("git", "add", "-f", archive)
u.pin("X264_COMMIT", sha)
u.pin("X264_REV", new)
u.replace(port, old, sha)
u.replace(port, u.match(r"^ +SHA512 ([0-9a-f]{128})$", port.read_text()), u.digest(archive, 512))
manifest = root / "vcpkg-port/vcpkg.json"
u.replace(manifest, u.match(rf'"version": "(0\.[0-9]+\.{rev[1:]})"', manifest.read_text()),
          f"0.{abi}.{count}")
build = root / "build.sh"
u.replace(build, old, sha)
u.replace(build, f"{rev[1:]} {old[:7]}", f"{count} {sha[:7]}")
u.replace(build, "for " + rev, "for " + new)
u.replace(root / "README.md", old, sha)
for path in [root / "README.md", "README.md", "THIRD_PARTY.md", "docs/content/docs/install/server.mdx"]:
    u.replace(path, rev, new)
log = Path("CHANGELOG.md")
intro, sep, rest = log.read_text().partition("## Unreleased")
current, heading, history = rest.partition("\n## ")
log.write_text(intro + sep + current.replace(rev, new) + heading + history)

files = [archive, build, root / "README.md", *root.glob("patches/*"), *root.glob("vcpkg-port/*")]
for bits in (256, 512):
    sums = "".join(f"{u.digest(p, bits)}  {p.relative_to(root)}\n" for p in sorted(files))
    (root / f"SHA{bits}SUMS").write_text(sums)

for name, feed, version in [
    ("Debian unstable", "https://sources.debian.org/api/src/x264/",
     lambda d: next(v["version"] for v in d["versions"] if "sid" in v["suites"])),
    ("Homebrew", "https://formulae.brew.sh/api/formula/x264.json", lambda d: d["versions"]["stable"]),
    ("vcpkg", "https://raw.githubusercontent.com/microsoft/vcpkg/master/ports/x264/vcpkg.json",
     lambda d: d["version"]),
]:
    try:
        value = u.clean(version(u.api(feed)))
    except (subprocess.CalledProcessError, ValueError, KeyError, TypeError, StopIteration):
        value = "unavailable"
    u.body.append(f"{name} ships {value}" if value != "unavailable" else f"{name} unavailable")

failure = u.rebuild("x264 patches", build, "--check-patches", u.work / "out")
if failure:
    patches = re.findall(r"^applying (patches/.*)$", failure[1], re.M)
    if not patches:
        sys.exit("x264 check failed before applying patches")
    failure = patches[-1], failure[1]
else:
    overlay = u.work / "port"
    u.run(build, "--vcpkg-port", overlay)
    version = overlay / "version.diff.in"
    version.write_text(version.read_text().replace("@revision@", count).replace("@short_ref@", sha[:7]))
    patches = u.match(r"^\s*PATCHES\s+([^)]+)\)", port.read_text()).split()
    patches[0] = version.name
    for name in patches:
        failure = u.rebuild(name, "git", "-C", tree, "apply", overlay / name)
        if failure:
            break
u.finish(f"x264 {new}", failure)
