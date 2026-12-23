import re
import sys

crate = "crates/starfold-aom-sys"
libaom_notices = ("LICENSE", "LICENSE-fastfeat", "LICENSE-x86inc", "PATENTS")
x264 = "third_party/x264"
cve = r"CVE-[0-9]{4}-[0-9]{4,7}"
cve_title = "CVEs in upstream notes or subjects"
header = r"aom/[A-Za-z0-9_]+\.h"
header_note = "Check layout.c and the bindings in src if public headers changed.\nChanged headers"
pin_note = "This release does not contain the pinned commit. Check that its fixes are still included."
dav1d_note = ("dav1d.wasm and COPYING-dav1d are still from the old version.\n"
              "The CI job dav1d builds the new files and uploads them as the artifact dav1d-build.\n"
              "A maintainer commits them to this branch and marks the pull request ready.")


def feed_line(name, value):
    if (isinstance(value, str) and len(value) <= 64 and "www" not in value.lower()
            and re.fullmatch(r"(?:[0-9]+:)?r?[0-9]+(?:[.+~-][0-9A-Za-z]+)*", value)):
        return f"{name} ships {value.replace('~', '-')}"
    return f"{name} unavailable"


def match(pattern, text):
    found = re.findall(pattern, text, re.M)
    if len(found) != 1:
        sys.exit(f"expected one match for {pattern}")
    return found[0]


def replace(text, old, new):
    if old not in text:
        sys.exit(f"missing {old}")
    return text.replace(old, new)


def libaom_pin(text, before):
    version = r"[0-9]+\.[0-9]+\.[0-9]+"
    suffix = r"(?:-[0-9]+-g([0-9a-f]{10,40}))?"
    base, old, release, pin = match(rf'^version = "({version})\+libaom\.(({version}){suffix})"$', text)
    if pin and not before.startswith(pin):
        sys.exit("libaom pin moved")
    return base, old, release


def libaom_files(read, base, old, new, before, sha):
    major, minor, patch = map(int, base.split("."))
    bump = f"{major}.{minor}.{patch + 1}"
    for path in [f"{crate}/Cargo.toml", "Cargo.lock"]:
        yield path, replace(read(path), f"{base}+libaom.{old}", f"{bump}+libaom.{new}")
    server = "crates/starfold-server/Cargo.toml"
    text = read(server)
    requirement = match(r"^starfold-aom-sys = .*", text)
    yield server, text.replace(requirement, replace(requirement, f'version = "={base}"', f'version = "={bump}"'))
    release = old.partition("-")[0]
    for path in [f"{crate}/build.rs", f"{crate}/src/lib.rs"]:
        text = replace(replace(read(path), before, sha), "v" + old, "v" + new)
        # tagging the same commit leaves the version in libaom's CHANGELOG unchanged.
        if path.endswith("lib.rs") and before != sha:
            reported = match(r'^ +assert_eq!\(version, "(v[0-9.]+)"\);$', text)
            text = replace(text, f'"{reported}"', f'"v{new}"')
        yield path, text
    for path in ["docs/content/docs/install/server.mdx", "THIRD_PARTY.md"]:
        text = replace(read(path), before, sha)
        if old != release:
            text = replace(text, f"upstream libaom main (unreleased, after v{release})", f"libaom v{new}")
            text = replace(text, " starfold will move to the next release tag.", "")
        else:
            text = replace(text, "v" + old, "v" + new)
        yield path, text


def x264_files(read, old, sha, rev, new, abi, checksum):
    port = f"{x264}/vcpkg-port/portfile.cmake"
    text = read(port)
    previous = match(r"^ +SHA512 ([0-9a-f]{128})$", text)
    yield port, replace(replace(text, old, sha), previous, checksum)
    manifest = f"{x264}/vcpkg-port/vcpkg.json"
    text = read(manifest)
    previous = match(rf'"version": "(0\.[0-9]+\.{rev[1:]})"', text)
    if int(abi) < int(previous.split(".")[1]):
        sys.exit("x264 ABI decreased")
    yield manifest, replace(text, previous, f"0.{abi}.{new[1:]}")
    build = f"{x264}/build.sh"
    text = replace(read(build), old, sha)
    text = replace(text, f"{rev[1:]} {old[:7]}", f"{new[1:]} {sha[:7]}")
    yield build, replace(text, "for " + rev, "for " + new)
    for path in [f"{x264}/README.md", "THIRD_PARTY.md", "docs/content/docs/install/server.mdx"]:
        text = read(path)
        if path.startswith(x264):
            text = replace(text, old, sha)
        yield path, replace(text, rev, new)
    intro, sep, rest = read("CHANGELOG.md").partition("## Unreleased")
    current, heading, history = rest.partition("\n## ")
    yield "CHANGELOG.md", intro + sep + current.replace(rev, new) + heading + history
