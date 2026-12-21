import json
import sys
from urllib.parse import quote

import update as u

old = u.versions["VCPKG_BASELINE"]
before = u.versions["VCPKG_COMMIT"]
new, sha = u.latest("https://github.com/microsoft/vcpkg.git", pattern=r"[0-9]{4}\.[0-9]{2}\.[0-9]{2}")
if new <= old:
    if new == old and before != sha:
        sys.exit("vcpkg tag moved")
    sys.exit()

ports = f"https://raw.githubusercontent.com/microsoft/vcpkg/{sha}/ports"
opus = u.check(u.semver, u.api(f"{ports}/opus/vcpkg.json")["version"])
checksum = u.match(r"^\s*SHA512 ([0-9a-f]{128})\s*$", u.get(f"{ports}/opus/portfile.cmake"))
ref = u.match(rf"^\s*REF ({u.commit})\s*$", u.get(f"{ports}/libyuv/portfile.cmake"))
win, previous = u.match(rf"^opus-({u.semver})-vcpkg\.tar\.gz ([0-9a-f]{{128}})$", u.linked.read_text())
yuv = u.match(rf"^libyuv-({u.commit})\.tar\.gz$", u.linked.read_text())
u.change("vcpkg", old, new, u.compare("microsoft/vcpkg", before, sha))
if u.number(opus) < u.number(win):
    sys.exit("Windows Opus version decreased")
if win != opus:
    u.change("Windows Opus", win, opus, u.compare("xiph/opus", "v" + win, "v" + opus))
else:
    u.body.append("Windows Opus checksum changed" if previous != checksum else "Windows Opus unchanged")
if yuv != ref:
    url = "https://chromium.googlesource.com/libyuv/libyuv"
    log = f"{url}/+log/{yuv}..{ref}"
    u.change("libyuv", yuv, ref, log)
    page = log + "?format=JSON"
    while page:
        data = json.loads(u.get(page).removeprefix(")]}'"))
        for item in data["log"]:
            u.scan(item["message"].partition("\n")[0])
        page = log + "?format=JSON&s=" + quote(data["next"]) if data.get("next") else None
else:
    u.body.append("libyuv unchanged")

u.pin("VCPKG_BASELINE", new)
u.pin("VCPKG_COMMIT", sha)
u.replace(u.linked, f"vcpkg-ports-{before}.tar.gz", f"vcpkg-ports-{sha}.tar.gz")
u.replace(u.linked, f"opus-{win}-vcpkg.tar.gz {previous}", f"opus-{opus}-vcpkg.tar.gz {checksum}")
u.replace(u.linked, f"libyuv-{yuv}.tar.gz", f"libyuv-{ref}.tar.gz")
u.finish(f"vcpkg {new}")
