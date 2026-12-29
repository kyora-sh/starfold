import hashlib
import io
import json
import os
from functools import cache
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent / "sources"))
from archive import x264_abi
from edits import (crate, cve, cve_title, dav1d_note, feed_line, header, header_note,
                   libaom_files, libaom_notices, libaom_pin, match, pin_note, x264, x264_files)

source, directory = sys.argv[1:]
artifact = Path(directory)
branch = f"update/{source}"
ref = f"refs/heads/{branch}"
bot = "github-actions[bot]"
email = f"41898282+{bot}@users.noreply.github.com"
pins = ".github/pins.env"
linked = ".github/release/linked-sources.list"
libs = "bench/arms/libs.sh"
semver = r"[0-9]+\.[0-9]+\.[0-9]+"
commit = r"[0-9a-f]{40}"
sha256 = r"[0-9a-f]{64}"
sha512 = r"[0-9a-f]{128}"
tools = {
    "RUST_TOOLCHAIN": ("Rust", "rust-lang/rust", ""),
    "UV_VERSION": ("uv", "astral-sh/uv", ""),
    "BUN_VERSION": ("bun", "oven-sh/bun", "bun-v"),
    "NODE_VERSION": ("Node", "nodejs/node", "v"),
    "CARGO_ABOUT": ("cargo-about", "EmbarkStudios/cargo-about", ""),
    "NPM_VERSION": ("npm", "npm/cli", "v"),
    "TWINE_VERSION": ("twine", "pypa/twine", ""),
    "AUDITWHEEL_VERSION": ("auditwheel", "pypa/auditwheel", ""),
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


@cache
def staged(path):
    return subprocess.check_output(["git", "cat-file", "blob", ":" + path])


@cache
def head(path):
    return subprocess.check_output(["git", "cat-file", "blob", "HEAD:" + path]).decode()


def increase(old, new):
    def number(v):
        return tuple(map(int, v.removeprefix("r").split(".")))
    require(number(new) > number(old), "version did not increase")


def compare(repo, old, new, prefix=""):
    return f"https://github.com/{repo}/compare/{prefix}{old}...{prefix}{new}"


def validate():
    require(source in ("libaom", "x264", "dav1d", "vcpkg", "opus", "bench", "tools", "rust")
            and read("status") == "updated", "invalid source or status")
    base = read("base")
    require(re.fullmatch(commit, base) and base == git("rev-parse", "HEAD"),
            "main moved since preparation. Repeat the run.")
    title, draft = read("title"), read("draft")
    require(draft in ("true", "false"), "invalid draft flag")
    notices = False
    body = read("body", 30000)
    allowed = {"", cve_title}
    diff = artifact / "update.diff"
    require(diff.is_file() and not diff.is_symlink() and 0 < diff.stat().st_size <= 16000000,
            "invalid update diff")
    git("apply", "--cached", "--binary", "--whitespace=nowarn", diff)
    entries = iter(git("diff", "--cached", "--raw", "--no-abbrev", "--no-renames", "-z", "HEAD").split("\0")[:-1])
    paths = {}
    for info, path in zip(entries, entries):
        require(not path.startswith(".github/workflows/"), "refusing changes to .github/workflows")
        paths[path] = info[1:].split()
    require(paths, "empty update")
    links = {}

    def change(name, old, new, url):
        links[url] = f"{name} {old} to {new}"

    def expect(path, text):
        if path in paths:
            mode, after = paths.pop(path)[:2]
            require(mode == after and mode in ("100644", "100755"), f"unexpected mode for {path}")
        require(staged(path) == text.encode(), f"unexpected content in {path}")

    def fields(path, pattern):
        return match(pattern, head(path)), match(pattern, staged(path).decode())

    def assignments(path, rules):
        text = head(path)
        values = {}
        for key, pattern in rules.items():
            old, new = fields(path, rf"^{key}=({pattern})$")
            values[key] = old, new
            if old != new:
                if pattern not in (commit, sha256):
                    increase(old, new)
                text = text.replace(f"{key}={old}\n", f"{key}={new}\n")
        expect(path, text)
        return values

    if source in ("tools", "rust"):
        keys = [key for key in tools if (key == "RUST_TOOLCHAIN") == (source == "rust")]
        rules = dict.fromkeys(keys, semver)
        if source == "tools":
            rules |= {"BINUTILS_VERSION": r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", "BINUTILS_SHA256": sha256}
        values = assignments(pins, rules)
        changed = []
        if source == "tools":
            (old, new), (before, sha) = values.pop("BINUTILS_VERSION"), values.pop("BINUTILS_SHA256")
            require((old != new) == (before != sha), "inconsistent binutils pins")
            if old != new:
                change("binutils", old, new, f"https://ftp.gnu.org/gnu/binutils/binutils-{new}.tar.xz")
                changed.append(f"BINUTILS_VERSION={new}")
        for key, (old, new) in values.items():
            if old == new:
                continue
            name, repo, prefix = tools[key]
            url = (f"https://github.com/{repo}/releases/tag/{new}" if name == "Rust"
                   else compare(repo, old, new, prefix))
            change(name, old, new, url)
            changed.append(f"{key}={new}")
        version = ",".join(changed)
        subject = "Rust toolchain" if source == "rust" else "pinned tools"
    elif source == "bench":
        text = head(libs)
        versions = []
        for name, repo, lib in [("libvpx", "webmproject/libvpx", "libvpx"),
                                ("SVT-AV1", "AOMediaCodec/SVT-AV1", "svt"),
                                ("Kvazaar", "ultravideo/kvazaar", "kvazaar")]:
            url = f"https://github.com/{repo}.git"
            pattern = rf"^\t+fetch {re.escape(url)} v({semver}) ({commit}) {lib}$"
            (old, before), (new, sha) = fields(libs, pattern)
            versions.append(f"{lib}={new}")
            if old != new:
                increase(old, new)
                change(name, old, new, compare(repo, before, sha))
                text = text.replace(f"{url} v{old} {before}", f"{url} v{new} {sha}")
        expect(libs, text)
        version = ",".join(versions)
        subject = "benchmark libraries"
    elif source == "dav1d":
        values = assignments("packages/web/dav1d/build.sh", {
            "DAV1D": semver, "DAV1D_COMMIT": commit, "DAV1D_SHA256": sha256,
            "WASI_SDK": r"[0-9]+", "WASI_SDK_SHA256": sha256})
        old, tag = values["DAV1D"]
        before, sha = values["DAV1D_COMMIT"]
        previous, checksum = values["DAV1D_SHA256"]
        require((old != tag) == (before != sha) == (previous != checksum), "inconsistent dav1d pins")
        if old != tag:
            change("dav1d", old, tag, compare("videolan/dav1d", before, sha))
        old, sdk = values["WASI_SDK"]
        if old != sdk:
            change("wasi-sdk", old, sdk, compare("WebAssembly/wasi-sdk", old, sdk, "wasi-sdk-"))
        else:
            before, sha = values["WASI_SDK_SHA256"]
            require(before == sha, "checksum changed without a new version")
        version = f"{tag}-{sdk}"
        subject = f"dav1d {tag}"
        require(dav1d_note in body, "missing dav1d instructions")
        allowed.update(dav1d_note.splitlines())
        draft = "true"
    elif source == "libaom":
        allowed.update(header_note.splitlines())
        allowed.add("None")
        allowed.update(f"Failed at {p.name}" for p in Path(crate, "patches").glob("*.patch"))
        link = f"{crate}/aom"
        if link in paths:
            mode, after, before, sha, _ = paths.pop(link)
            require(mode == after == "160000" and all(re.fullmatch(commit, v) for v in (before, sha)),
                    "invalid libaom gitlink")
        else:
            before = sha = match(rf"^160000 commit ({commit})\t{link}$", git("ls-tree", "HEAD", "--", link))
        manifest = f"{crate}/Cargo.toml"
        base, old, release = libaom_pin(head(manifest), before)
        require(before != sha or old != release, "missing libaom gitlink")
        _, version, tag = libaom_pin(staged(manifest).decode(), sha)
        require(version == tag, "expected a libaom release")
        increase(release, version)
        if old != release and before != sha:
            allowed.add(pin_note)
        for path, text in libaom_files(head, base, old, version, before, sha):
            expect(path, text)
        for name in libaom_notices:
            path = f"third_party/libaom/{name}"
            if path in paths:
                require(paths.pop(path)[:2] == ["100644", "100644"], "invalid notice mode")
                data = staged(path)
                require(len(data) <= 65536, "invalid notice size")
                try:
                    text = data.decode()
                except UnicodeDecodeError:
                    sys.exit("invalid notice encoding")
                require(not re.search(r"[\x00-\x08\x0b\x0d-\x1f\x7f-\x9f]", text), "invalid notice text")
                notices = True
                allowed.add(f"Updated {path}")
        change("libaom", old, version, f"https://aomedia.googlesource.com/aom/+log/{before}..{sha}")
        subject = f"libaom {version}"
    elif source == "opus":
        (old, previous), (version, sha) = fields(linked, rf"^opus-({semver})\.tar\.gz ({sha256})$")
        increase(old, version)
        expect(linked, head(linked).replace(f"opus-{old}.tar.gz {previous}", f"opus-{version}.tar.gz {sha}"))
        change("Homebrew Opus", old, version, compare("xiph/opus", old, version, "v"))
        subject = f"Opus {version}"
    elif source == "vcpkg":
        values = assignments(pins, {"VCPKG_BASELINE": r"[0-9]{4}\.[0-9]{2}\.[0-9]{2}", "VCPKG_COMMIT": commit})
        old, version = values["VCPKG_BASELINE"]
        before, sha = values["VCPKG_COMMIT"]
        require(old != version and before != sha, "missing vcpkg pins")
        change("vcpkg", old, version, compare("microsoft/vcpkg", before, sha))
        (win, previous), (opus, checksum) = fields(linked, rf"^opus-({semver})-vcpkg\.tar\.gz ({sha512})$")
        yuv, ref = fields(linked, rf"^libyuv-({commit})\.tar\.gz$")
        if win != opus:
            increase(win, opus)
            change("Windows Opus", win, opus, compare("xiph/opus", win, opus, "v"))
        else:
            allowed.add("Windows Opus checksum changed" if previous != checksum else "Windows Opus unchanged")
        if yuv != ref:
            change("libyuv", yuv, ref, f"https://chromium.googlesource.com/libyuv/libyuv/+log/{yuv}..{ref}")
        else:
            allowed.add("libyuv unchanged")
        ports = fields(linked, rf"^vcpkg-ports-({commit})\.tar\.gz$")
        require(ports == (before, sha), "vcpkg commits disagree")
        text = head(linked).replace(f"vcpkg-ports-{before}.tar.gz", f"vcpkg-ports-{sha}.tar.gz")
        text = text.replace(f"opus-{win}-vcpkg.tar.gz {previous}", f"opus-{opus}-vcpkg.tar.gz {checksum}")
        expect(linked, text.replace(f"libyuv-{yuv}.tar.gz", f"libyuv-{ref}.tar.gz"))
        subject = f"vcpkg {version}"
    else:
        values = assignments(pins, {"X264_REV": r"r[0-9]+", "X264_COMMIT": commit})
        rev, version = values["X264_REV"]
        old, sha = values["X264_COMMIT"]
        require(rev != version and old != sha, "missing x264 pins")
        archive = f"{x264}/x264-{sha}.tar.gz"
        previous = f"{x264}/x264-{old}.tar.gz"
        require(paths.pop(previous, [])[:2] == ["100644", "000000"] and
                paths.pop(archive, [])[:2] == ["000000", "100644"], "invalid archive change")
        data = staged(archive)
        abi = x264_abi(io.BytesIO(data), sha)
        for path, text in x264_files(head, old, sha, rev, version, abi, hashlib.sha512(data).hexdigest()):
            expect(path, text)
        files = git("ls-tree", "-r", "--name-only", "HEAD", "--", f"{x264}/patches", f"{x264}/vcpkg-port").splitlines()
        for path in files:
            if path.endswith(".patch"):
                allowed.add(f"Failed at {Path(path).name}")
                if path.startswith(f"{x264}/patches/"):
                    allowed.add(f"Failed at {path[len(x264) + 1:]}")
        allowed.add("Failed at version.diff.in")
        files.extend([archive, f"{x264}/build.sh", f"{x264}/README.md"])
        blobs = {p.removeprefix(x264 + "/"): staged(p) for p in sorted(files)}
        for bits in (256, 512):
            sums = "".join(f"{hashlib.new(f'sha{bits}', b).hexdigest()}  {p}\n" for p, b in blobs.items())
            expect(f"{x264}/SHA{bits}SUMS", sums)
        change("x264", rev, version, f"https://code.videolan.org/videolan/x264/-/compare/{old}...{sha}")
        subject = f"x264 {version}"
    require(not paths, "unexpected path in source update")
    require(title == f"chore: {subject}", "title does not match the update")
    require(links, "missing version change")
    allowed.update(links.values())
    previous = ""
    for line in body.split("\n"):
        if "://" in line:
            require(links.pop(line, None) == previous, "invalid compare link")
        elif line not in allowed:
            require(re.fullmatch(rf"{cve}(?:, {cve}){{0,149}}", line)
                    or source == "libaom" and re.fullmatch(header, line)
                    or source == "x264" and any(line == feed_line(name, line.rpartition(" ")[2])
                                                 for name in ("Debian unstable", "Homebrew", "vcpkg")),
                    "invalid update body")
        previous = line
    require(not links, "missing compare link")
    return title, version, draft == "true", notices, body


def changes(*revs):
    return git("diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", *revs)


title, version, draft, notices, body = validate()
repo = os.environ["GITHUB_REPOSITORY"]
owner = repo.split("/")[0]
marker = f"<!-- source-update {source} {version} -->"
text = (f"{body}\n\n{marker}\n\nAfter reviewing the diff, run\n\n"
        f"gh workflow run ci.yml --ref {branch}\n"
        f"gh workflow run release.yml --ref {branch} -f dry_run=true\n")
query = f"repos/{repo}/pulls?state=all&base=main&head={owner}:{branch}&per_page=100"
pages = json.loads(run("gh", "api", "--paginate", "--slurp", query))
pulls = [pr for page in pages for pr in page if pr["head"]["repo"]["full_name"] == repo]
opened = next((p for p in pulls if p["state"] == "open"), None)
remote = git("ls-remote", "--heads", "origin", ref).partition("\t")[0]
if remote:
    git("fetch", "--quiet", "--no-tags", "origin", ref)
    require(git("rev-parse", "FETCH_HEAD") == remote, "update branch moved during fetch")
    authors = git("log", "--format=%ae %ce", f"HEAD..{remote}").splitlines()
    merged = any(p.get("merged_at") and p["head"]["sha"] == remote for p in pulls)
    if not merged and any(line != f"{email} {email}" for line in authors):
        print(f"::warning::{branch} has human commits. Leaving it alone.")
        sys.exit()

tree = git("write-tree")
unchanged = remote and changes(remote) == changes("HEAD", tree)
if notices:
    reviewed = unchanged and opened and opened["head"]["sha"] == remote and not opened["draft"]
    draft = draft or not reviewed
for pr in pulls:
    current = (pr["body"] or "").replace("\r\n", "\n")
    same = marker in current
    if source not in ("tools", "rust", "dav1d", "bench"):
        same = same or pr["title"] == title
    if same and pr["state"] == "open":
        require(remote and remote == pr["head"]["sha"], "pull request head changed")
        if unchanged and draft == pr["draft"] and text.rstrip("\n") == current.rstrip("\n"):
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

if not unchanged:
    env = os.environ.copy()
    for role in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{role}_NAME"] = bot
        env[f"GIT_{role}_EMAIL"] = email
    new_head = run("git", "commit-tree", tree, "-p", "HEAD", "-m", title, env=env)
    git("-c", "credential.https://github.com.helper=!gh auth git-credential",
        "push", "--quiet", f"--force-with-lease={ref}:{remote}", "origin", f"{new_head}:{ref}")

args = ["--title", title, "--body-file", "-"]
if opened:
    number = str(opened["number"])
    run("gh", "pr", "edit", number, *args, input=text)
    if not draft and opened["draft"]:
        run("gh", "pr", "ready", number)
else:
    run("gh", "pr", "create", "--base", "main", "--head", branch, *args,
        *(["--draft"] if draft else []), input=text)
