import json
import os
from pathlib import Path
import re
import subprocess
import sys

source, directory = sys.argv[1:]
artifact = Path(directory)
branch = f"update/{source}"
ref = f"refs/heads/{branch}"
bot = "github-actions[bot]"
email = f"41898282+{bot}@users.noreply.github.com"
pins = ".github/pins.env"
linked = ".github/release/linked-sources.list"
crate = "crates/starfold-aom-sys"
x264 = "third_party/x264"
dav1d = "packages/web/dav1d"
libs = "bench/arms/libs.sh"
allowed = {
    "libaom": {"README.md", "THIRD_PARTY.md", "Cargo.lock", "crates/starfold-server/Cargo.toml",
               f"{crate}/aom", f"{crate}/build.rs", f"{crate}/src/lib.rs", f"{crate}/Cargo.toml",
               "third_party/libaom/LICENSE", "third_party/libaom/PATENTS", "third_party/libaom/LICENSE-fastfeat",
               "third_party/libaom/LICENSE-vector", "third_party/libaom/LICENSE-x86inc"},
    "x264": {pins, "CHANGELOG.md", "README.md", "THIRD_PARTY.md", "docs/content/docs/install/server.mdx",
             f"{x264}/build.sh", f"{x264}/README.md", f"{x264}/SHA256SUMS", f"{x264}/SHA512SUMS",
             f"{x264}/vcpkg-port/portfile.cmake", f"{x264}/vcpkg-port/vcpkg.json"},
    "opus": {linked},
    "vcpkg": {pins, linked},
    "dav1d": {f"{dav1d}/build.sh", f"{dav1d}/dav1d.wasm", f"{dav1d}/COPYING-dav1d"},
    "bench": {libs},
    "tools": {pins},
}


def require(ok, message):
    if not ok:
        sys.exit(message)


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).rstrip("\n")


def git(*args):
    return run("git", *args)


def read(name, limit=256):
    path = artifact / name
    require(path.is_file() and not path.is_symlink() and 0 < path.stat().st_size <= limit,
            f"invalid update artifact file {name}")
    return path.read_text().removesuffix("\n")


def validate():
    require(source in allowed and read("status") == "updated", "invalid source or status")
    base = read("base")
    require(re.fullmatch(r"[0-9a-f]{40}", base) and base == git("rev-parse", "HEAD"),
            "main moved since preparation. Repeat the run.")
    title, draft = read("title"), read("draft")
    require(draft in ("true", "false"), "invalid draft flag")
    body = read("body", 30000)
    require(re.fullmatch(r"[a-zA-Z0-9 \n.,:/+=_()-]+", body), "invalid update body")
    diff = artifact / "update.diff"
    require(diff.is_file() and not diff.is_symlink() and 0 < diff.stat().st_size <= 16000000,
            "invalid update diff")
    git("apply", "--cached", "--binary", "--whitespace=nowarn", diff)
    paths = git("diff", "--cached", "--no-renames", "--name-only", "-z").split("\0")[:-1]
    require(paths, "empty update")
    for path in paths:
        require(not path.startswith(".github/workflows/"),
                "refusing changes to .github/workflows with GITHUB_TOKEN. Move pins to .github/pins.env")
        if source == "x264" and re.fullmatch(r"third_party/x264/x264-[0-9a-f]{40}\.tar\.gz", path):
            require(git("ls-files", "-s", "--", path)[:6] in ("", "100644"), "invalid archive mode")
            continue
        require(path in allowed[source], "unexpected path in source update")
        require(git("ls-tree", "HEAD", "--", path)[:6] == git("ls-files", "-s", "--", path)[:6],
                "unexpected file mode change")
    semver = r"[0-9]+\.[0-9]+\.[0-9]+"
    changed = {}
    if pins in paths:
        old = Path(pins).read_text().splitlines()
        new = git("show", ":" + pins).splitlines()
        require(len(old) == len(new), "unexpected pin count")
        for a, b in zip(old, new):
            if a == b:
                continue
            key = a.split("=")[0]
            owner = "x264" if key.startswith("X264_") else "vcpkg" if key.startswith("VCPKG_") else "tools"
            value = r"[0-9a-f]{40}" if key.endswith("_COMMIT") else "r[0-9]+" if key == "X264_REV" else semver
            require(owner == source and re.fullmatch(key + "=" + value, b), "invalid pin")
            changed[key] = b.split("=")[1]

    def field(path, pattern):
        require(path in paths, f"missing update to {path}")
        values = re.findall(pattern, git("show", ":" + path), re.M)
        require(len(values) == 1, f"invalid pin in {path}")
        return values[0]

    if source == "tools":
        require(changed, "missing tool pins")
        version = ",".join(f"{key}={value}" for key, value in changed.items())
        subject = "pinned tools"
    elif source == "bench":
        pattern = re.compile(rf"^(\t+fetch https://github\.com/\S+\.git )v({semver}) "
                             r"[0-9a-f]{40} (libvpx|svt|kvazaar)$", re.M)
        old = Path(libs).read_text()
        new = subprocess.check_output(["git", "show", ":" + libs]).decode()
        require(pattern.subn(r"\1\3", old) == pattern.subn(r"\1\3", new), "invalid benchmark pin")
        version = ",".join(f"{name}={tag}" for _, tag, name in pattern.findall(new))
        subject = "benchmark libraries"
    elif source == "dav1d":
        build = f"{dav1d}/build.sh"
        tag = field(build, rf"^DAV1D=({semver})$")
        sdk = field(build, r"^WASI_SDK=([0-9]+)$")
        version = f"{tag}-{sdk}"
        subject = f"dav1d {tag}"
    elif source == "libaom":
        version = field(f"{crate}/Cargo.toml", rf'^version = "{semver}\+libaom\.({semver})"$')
        require(f"{crate}/aom" in paths, "missing libaom gitlink")
        subject = f"libaom {version}"
    elif source == "opus":
        version = field(linked, rf"^opus-({semver})\.tar\.gz [a-f0-9]{{64}}$")
        subject = f"Opus {version}"
    elif source == "x264":
        require("X264_REV" in changed and "X264_COMMIT" in changed, "missing x264 pins")
        require(f"{x264}/x264-{changed['X264_COMMIT']}.tar.gz" in paths, "missing x264 archive")
        version = changed["X264_REV"]
        subject = f"x264 {version}"
    else:
        require("VCPKG_BASELINE" in changed and "VCPKG_COMMIT" in changed, "missing vcpkg pins")
        version = changed["VCPKG_BASELINE"]
        require(re.fullmatch(r"[0-9]{4}\.[0-9]{2}\.[0-9]{2}", version), "invalid vcpkg tag")
        subject = f"vcpkg {version}"
    require(title == f"chore: {subject}", "title does not match the update")
    return title, version, draft == "true", body


def changes(*revs):
    return git("diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", *revs)


def dispatch(head):
    for workflow in ("ci.yml", "release.yml"):
        runs = run("gh", "run", "list", "--workflow", workflow, "--commit", head,
                   "--json", "databaseId", "--jq", "length")
        if int(runs) == 0:
            inputs = ["-f", "dry_run=true"] if workflow == "release.yml" else []
            run("gh", "workflow", "run", workflow, "--ref", branch, *inputs)


title, version, draft, body = validate()
repo = os.environ["GITHUB_REPOSITORY"]
owner = repo.split("/")[0]
marker = f"<!-- source-update {source} {version} -->"
text = body + "\n\n" + marker + "\n"
query = f"repos/{repo}/pulls?state=all&base=main&head={owner}:{branch}&per_page=100"
pages = json.loads(run("gh", "api", "--paginate", "--slurp", query))
pulls = [pr for page in pages for pr in page if pr["head"]["repo"]["full_name"] == repo]
opened = next((p for p in pulls if p["state"] == "open"), None)
remote = git("ls-remote", "--heads", "origin", ref).partition("\t")[0]
if remote:
    git("fetch", "--quiet", "--no-tags", "origin", ref)
    require(git("rev-parse", "FETCH_HEAD") == remote, "update branch moved during fetch")
    authors = git("log", "--format=%ae %ce", f"HEAD..{remote}").splitlines()
    if any(line != f"{email} {email}" for line in authors):
        print(f"::warning::{branch} has human commits. Leaving it alone.")
        sys.exit()

tree = git("write-tree")
unchanged = remote and changes(remote) == changes("HEAD", tree)
for pr in pulls:
    current = (pr["body"] or "").replace("\r\n", "\n")
    same = marker in current
    if source not in ("tools", "dav1d", "bench"):
        same = same or pr["title"] == title
    if same and pr["state"] == "open":
        require(remote and remote == pr["head"]["sha"], "pull request head changed")
        if unchanged and draft == pr["draft"] and text.rstrip("\n") == current.rstrip("\n"):
            dispatch(remote)
            sys.exit()
        break
    if pr["state"] == "closed" and not pr["merged_at"]:
        if same or (unchanged and pr["head"]["sha"] == remote):
            print("Skipping a closed update")
            sys.exit()

if not opened or draft != opened["draft"]:
    if opened and draft:
        run("gh", "pr", "ready", str(opened["number"]), "--undo")
    if unchanged and git("rev-parse", remote + "^") != git("rev-parse", "HEAD"):
        unchanged = False

if unchanged:
    head = remote
else:
    env = os.environ.copy()
    for role in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{role}_NAME"] = bot
        env[f"GIT_{role}_EMAIL"] = email
    head = run("git", "commit-tree", tree, "-p", "HEAD", "-m", title, env=env)
    git("push", "--quiet", f"--force-with-lease={ref}:{remote}", "origin", f"{head}:{ref}")

args = ["--title", title, "--body-file", "-"]
if opened:
    number = str(opened["number"])
    run("gh", "pr", "edit", number, *args, input=text)
    if not draft and opened["draft"]:
        run("gh", "pr", "ready", number)
else:
    run("gh", "pr", "create", "--base", "main", "--head", branch, *args,
        *(["--draft"] if draft else []), input=text)
dispatch(head)
