import tomllib

import update as u


def bump(key, name, new, repo, prefix="", notes=None):
    old = u.versions[key]
    u.check(u.semver, new)
    if u.number(new) <= u.number(old):
        return
    if notes:
        u.scan(notes)
    if name == "Rust":
        link = f"https://github.com/{repo}/releases/tag/{new}"
    else:
        link = u.compare(repo, prefix + old, prefix + new)
    u.change(name, old, new, link)
    u.pin(key, new)


def same_major(key, values):
    major = u.versions[key].split(".")[0]
    return u.newest(v for v in values if v.startswith(major + "."))


rust = tomllib.loads(u.get("https://static.rust-lang.org/dist/channel-rust-stable.toml"))
stable = rust["pkg"]["rust"]["version"].split()[0]
if u.number(stable) > u.number(u.versions["RUST_TOOLCHAIN"]):
    notes = u.get("https://raw.githubusercontent.com/rust-lang/rust/stable/RELEASES.md")
    bump("RUST_TOOLCHAIN", "Rust", stable, "rust-lang/rust",
         notes=notes.partition("Version " + u.versions["RUST_TOOLCHAIN"] + " ")[0])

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

if u.body:
    u.finish("pinned tools")
