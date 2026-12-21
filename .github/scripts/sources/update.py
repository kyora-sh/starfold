import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

token = sys.stdin.readline().strip()
work = Path(sys.argv[1]).resolve()
pins = Path(".github/pins.env")
linked = Path(".github/release/linked-sources.list")
versions = dict(line.split("=") for line in pins.read_text().splitlines())
semver = r"[0-9]+\.[0-9]+\.[0-9]+"
commit = r"[0-9a-f]{40}"
body = []
cves = set()


def run(*args, cwd=None, input=None):
    return subprocess.check_output(args, cwd=cwd, input=input).decode(errors="replace").strip()


def get(url):
    options, config = ["-L"], None
    if token and url.startswith("https://api.github.com/"):
        options = ["-q", "--config", "-"]
        config = f'header = "Authorization: Bearer {token}"\n'.encode()
    return run("curl", *options, "-fsS", "--retry", "3", "--max-time", "120",
               "--user-agent", "starfold-source-updates", url, input=config)


def api(url):
    return json.loads(get(url))


def download(url, path):
    run("curl", "-fsSL", "--retry", "3", "--max-time", "600", "-o", path, url)
    return digest(path)


def digest(path, bits=256):
    with path.open("rb") as f:
        return hashlib.file_digest(f, f"sha{bits}").hexdigest()


def match(pattern, text):
    found = re.findall(pattern, text, re.M)
    if len(found) != 1:
        sys.exit(f"expected one match for {pattern}")
    return found[0]


def check(pattern, value):
    if not re.fullmatch(pattern, value):
        sys.exit(f"expected {pattern}")
    return value


def replace(path, old, new):
    path = Path(path)
    text = path.read_text()
    if old not in text:
        sys.exit(f"missing {old} in {path}")
    path.write_text(text.replace(old, new))


def pin(name, new):
    replace(pins, f"{name}={versions[name]}\n", f"{name}={new}\n")


def number(version):
    return tuple(map(int, version.split(".")))


def newest(values, pattern=semver):
    return max((v for v in values if re.fullmatch(pattern, v)), key=number)


def latest(url, prefix="", pattern=semver):
    tags = {}
    for line in run("git", "ls-remote", "--tags", url).splitlines():
        sha, ref = line.split()
        name = ref.removeprefix("refs/tags/")
        if name.startswith(prefix):
            tags[name.removeprefix(prefix)] = sha
    tag = newest(tags, pattern)
    return tag, check(commit, tags.get(tag + "^{}", tags[tag]))


def scan(text):
    cves.update(re.findall(r"\bCVE-[0-9]{4}-[0-9]{4,}\b", text.upper()))


def compare(repo, old, new):
    span = f"{old}...{new}"
    page = 1
    while True:
        data = api(f"https://api.github.com/repos/{repo}/compare/{span}?per_page=100&page={page}")
        for item in data["commits"]:
            scan(item["commit"]["message"].partition("\n")[0])
        if page * 100 >= data["total_commits"]:
            break
        page += 1
    return f"https://github.com/{repo}/compare/{span}"


def change(name, old, new, url):
    body.append(f"{name} {old} to {new}\n{url}")


def clean(text):
    text = text.replace(str(work), "work").replace(str(Path.cwd()) + "/", "")
    text = re.sub(r"(?i)\b(?:fix|close|resolve)(?:d|es|s|ed)?\b", "", text)
    return re.sub(r"[^a-zA-Z0-9 .,:/+=_()-]", " ", text)[:240]


def finish(title, failure=None):
    if cves:
        body.append("CVEs in upstream notes or subjects\n" + ", ".join(sorted(cves))[:3000])
    if failure:
        step, log = failure
        tail = "\n".join("    " + clean(line) for line in log.splitlines()[-15:])
        body.append(f"Failed at {clean(step)}\n\n{tail}")
    run("git", "add", "-u", "--", ".", ":(exclude)crates/starfold-aom-sys/aom")
    (work / "title").write_text(f"chore: {title}\n")
    (work / "body").write_text("\n\n".join(body) + "\n")
    (work / "draft").write_text("true\n" if failure else "false\n")


def rebuild(step, *args):
    with (work / "log").open("wb") as log:
        proc = subprocess.run(args, stdout=log, stderr=subprocess.STDOUT)
    if proc.returncode:
        return step, (work / "log").read_text(errors="replace")
