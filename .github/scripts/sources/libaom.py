from pathlib import Path
import sys

import update as u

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
u.run("git", "checkout", "-q", "--detach", "FETCH_HEAD", cwd=tree)
if u.run("git", "rev-parse", "HEAD", cwd=tree) != sha:
    sys.exit("libaom tag moved during checkout")
span = f"{before}..{sha}"
u.change("libaom", old, new, f"{url}/+log/{span}")
u.scan(u.run("git", "log", "--format=%s", span, cwd=tree))
headers = u.run("git", "diff", "--name-only", "--no-renames", span, "--", "aom/*.h", cwd=tree)
u.body.append("Check layout.c and the bindings in src if public headers changed.\n"
              "Changed headers\n" + ("\n".join(map(u.clean, headers.splitlines()))[:6000] or "None"))

for notice in sorted(Path("third_party/libaom").iterdir()):
    upstream = tree / notice.name
    if notice.name.startswith("LICENSE-"):
        upstream = tree / "third_party" / notice.name.removeprefix("LICENSE-") / "LICENSE"
    if not upstream.is_file():
        sys.exit(f"missing upstream notice {upstream.relative_to(tree)}")
    if notice.read_bytes() != upstream.read_bytes():
        notice.write_bytes(upstream.read_bytes())
        u.body.append(f"Updated {notice}")

major, minor, patch = u.number(base)
bump = f"{major}.{minor}.{patch + 1}"
for path in [manifest, "Cargo.lock"]:
    u.replace(path, f"{base}+libaom.{old}", f"{bump}+libaom.{new}")
server = Path("crates/starfold-server/Cargo.toml")
requirement = u.match(r"^starfold-aom-sys = .*", server.read_text())
if f'version = "={base}"' not in requirement:
    sys.exit("starfold-aom-sys requirement does not match the crate")
u.replace(server, requirement, requirement.replace(f'"={base}"', f'"={bump}"'))
for path in [crate / "build.rs", crate / "src/lib.rs", "README.md", "THIRD_PARTY.md"]:
    u.replace(path, before, sha)
    u.replace(path, "v" + old, "v" + new)
u.replace(crate / "src/lib.rs", f'contains("{old}")', f'contains("{new}")')
u.run("git", "update-index", "--cacheinfo", f"160000,{sha},{crate}/aom")

checker = u.work / "check"
u.run("rustc", "--edition=2021", Path(__file__).with_name("check-aom.rs"), "-o", checker)
failure = None
for path in sorted((crate / "patches").glob("*.patch")):
    failure = u.rebuild(path.name, checker, tree, path)
    if failure:
        break
u.finish(f"libaom {new}", failure)
