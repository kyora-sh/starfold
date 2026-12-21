import gzip
import re
import subprocess
import sys
import tarfile


def check_archive(path, tree, sha):
    entries = subprocess.check_output(["git", "ls-tree", "-r", "-z", sha], cwd=tree)
    if any(not entry.startswith((b"100644 ", b"100755 ")) for entry in entries.split(b"\0")[:-1]):
        sys.exit("unsupported x264 git entry")
    args = ["git", "-c", "tar.umask=0002", "archive", "--format=tar", f"--prefix=x264-{sha}/", sha]
    with gzip.open(path) as archive, subprocess.Popen(args, cwd=tree, stdout=subprocess.PIPE) as git:
        while True:
            chunk = git.stdout.read(65536)
            if archive.read(65536) != chunk:
                sys.exit("x264 archive differs from git")
            if not chunk:
                break
        if git.wait():
            sys.exit("git archive failed")


def abi(header):
    version, = re.findall(rb"^#define X264_BUILD[ \t]+([0-9]+)$", header, re.M)
    return version.decode()


def x264_abi(stream, sha):
    root = f"x264-{sha}"
    names = set()
    total = 0
    header = None
    with tarfile.open(fileobj=stream, mode="r:gz") as tar:
        for member in tar:
            name = member.name
            parts = name.split("/")
            total += member.size
            if (parts[0] != root or name == root and not member.isdir()
                    or any(p.lower() in ("", ".", "..", ".git") for p in parts)
                    or member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE)
                    or any(k in ("path", "linkpath") or k.startswith("GNU.sparse") for k in member.pax_headers)
                    or name in names or member.size < 0 or total > 64_000_000):
                sys.exit("unsafe x264 archive member")
            names.add(name)
            if name == f"{root}/x264.h" and member.isfile():
                if member.size > 1_000_000:
                    sys.exit("oversized x264.h")
                header = tar.extractfile(member).read()
    if root not in names or header is None:
        sys.exit("missing x264 root or x264.h")
    return abi(header)
