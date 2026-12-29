import re
import sys

import update as u


def bump(key, name, new, repo, prefix="", notes=None):
    old = u.versions[key]
    u.check(u.semver, new)
    if u.number(new) <= u.number(old):
        return
    if notes:
        u.scan(notes)
    u.change(name, old, new, u.compare(repo, prefix + old, prefix + new))
    u.pin(key, new)


def same_major(key, values):
    major = u.versions[key].split(".")[0]
    return u.newest(v for v in values if v.startswith(major + "."))


for name, repo, prefix in [("uv", "astral-sh/uv", ""), ("bun", "oven-sh/bun", "bun-v")]:
    release = u.api(f"https://api.github.com/repos/{repo}/releases/latest")
    tag = u.check(prefix + u.semver, release["tag_name"])
    bump(name.upper() + "_VERSION", name, tag.removeprefix(prefix), repo, prefix, release["body"] or "")

node = u.api("https://nodejs.org/dist/index.json")
lts = (v["version"].removeprefix("v") for v in node if v["lts"])
bump("NODE_VERSION", "Node", same_major("NODE_VERSION", lts), "nodejs/node", "v")
about = u.api("https://crates.io/api/v1/crates/cargo-about")
bump("CARGO_ABOUT", "cargo-about", about["crate"]["max_stable_version"], "EmbarkStudios/cargo-about")
npm = u.api("https://registry.npmjs.org/npm")
bump("NPM_VERSION", "npm", same_major("NPM_VERSION", npm["versions"]), "npm/cli", "v")
for name in ("twine", "auditwheel"):
    release = u.api(f"https://pypi.org/pypi/{name}/json")
    bump(name.upper() + "_VERSION", name, release["info"]["version"], f"pypa/{name}")

# last: the archive is downloaded without the token
gnu = "https://ftp.gnu.org/gnu/binutils/"
old = u.versions["BINUTILS_VERSION"]
new = max(re.findall(r'"binutils-([0-9]+\.[0-9]+(?:\.[0-9]+)?)\.tar\.xz"', u.get(gnu)), key=u.number)
if u.number(new) > u.number(old):
    u.drop_token()
    archive = f"{gnu}binutils-{new}.tar.xz"
    u.change("binutils", old, new, archive)
    u.pin("BINUTILS_VERSION", new)
    sha = u.download(archive, u.work / "binutils.tar.xz")
    mirror = f"https://sourceware.org/pub/binutils/releases/binutils-{new}.tar.xz"
    if u.download(mirror, u.work / "binutils-mirror.tar.xz") != sha:
        sys.exit("binutils: the two sources differ")
    u.pin("BINUTILS_SHA256", sha)

if u.body:
    u.finish("pinned tools")
