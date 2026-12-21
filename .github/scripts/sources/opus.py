import sys

import update as u

old, checksum = u.match(rf"^opus-({u.semver})\.tar\.gz ([a-f0-9]{{64}})$", u.linked.read_text())
formula = u.api("https://formulae.brew.sh/api/formula/opus.json")
stable = formula["urls"]["stable"]
new = u.check(u.semver, formula["versions"]["stable"])
sha = u.check(r"[0-9a-f]{64}", stable["checksum"])
if formula["patches"] or not stable["url"].endswith(f"/opus-{new}.tar.gz"):
    sys.exit("Homebrew Opus needs a review of its patches or archive URL")
if new == old and checksum != sha:
    sys.exit("Homebrew Opus checksum changed without a new version")
if u.number(new) <= u.number(old):
    sys.exit()
u.change("Homebrew Opus", old, new, u.compare("xiph/opus", "v" + old, "v" + new))
u.replace(u.linked, f"opus-{old}.tar.gz {checksum}", f"opus-{new}.tar.gz {sha}")
u.finish(f"Opus {new}")
