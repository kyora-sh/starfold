import hashlib
from pathlib import PurePosixPath
import re
import subprocess
import sys
import tarfile


def check_blobs(tar, files, tree, sha):
    entries = subprocess.check_output(["git", "ls-tree", "-rzt", sha], cwd=tree)
    blobs = {}
    paths = []
    for entry in entries.decode().split("\0")[:-1]:
        info, path = entry.split("\t", 1)
        mode, kind, oid = info.split()
        paths.append(path)
        if kind != "tree":
            if mode not in ("100644", "100755"):
                sys.exit("unsupported x264 git entry")
            blobs[path] = oid

    # the clone's index contains the attributes from sha, including directory rules.
    attrs = subprocess.check_output(["git", "check-attr", "--cached", "-z", "--stdin",
                                     "export-ignore", "export-subst"], cwd=tree,
                                    input="".join(p + "\0" for p in paths).encode())
    fields = iter(attrs.decode().split("\0"))
    enabled = {(p, key) for p, key, value in zip(fields, fields, fields) if value == "set"}
    for path, oid in blobs.items():
        member = files.pop(path, None)
        if member is None:
            if any((str(p), "export-ignore") in enabled for p in [path, *PurePosixPath(path).parents]):
                continue
            sys.exit("missing x264 file")
        if (path, "export-subst") in enabled:
            continue
        digest = hashlib.sha1(f"blob {member.size}\0".encode())
        with tar.extractfile(member) as f:
            while chunk := f.read(65536):
                digest.update(chunk)
        if digest.hexdigest() != oid:
            sys.exit("x264 archive differs from git")
    if files:
        sys.exit("extra x264 file")


def x264_abi(stream, sha, tree=None):
    root = f"x264-{sha}"
    names = set()
    files = {}
    with tarfile.open(fileobj=stream, mode="r:gz") as tar:
        for member in tar:
            name = member.name
            parts = name.split("/")
            if (parts[0] != root or len(parts) == 1 and not member.isdir()
                    or any(p in ("", ".", "..", ".git") for p in parts)
                    or member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE)
                    or name in names):
                sys.exit("unsafe x264 archive member")
            names.add(name)
            if member.isfile():
                files["/".join(parts[1:])] = member
        header = files.get("x264.h")
        if not header:
            sys.exit("missing x264.h")
        if tree:
            check_blobs(tar, files, tree, sha)
        abi, = re.findall(rb"^#define X264_BUILD[ \t]+([0-9]+)$", tar.extractfile(header).read(), re.M)
        return abi.decode()
