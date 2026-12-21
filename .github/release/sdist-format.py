"""sdist-format.py <sdist>: fails unless every header of the .tar.gz is POSIX ustar or pax, which
PyPI is going to require; uv_build before 0.13 wrote GNU-style headers."""

import gzip
import sys

path = sys.argv[1]
with gzip.open(path) as f:
    data = f.read()
offset = blocks = 0
while offset + 512 <= len(data):
    header = data[offset : offset + 512]
    if header == bytes(512):
        break
    if header[257:265] != b"ustar\x0000":
        sys.exit(f"sdist-format.py: {path} has a header that isn't POSIX ustar at byte {offset}")
    size = int(header[124:136].rstrip(b" \x00") or b"0", 8)
    offset += 512 + (size + 511) // 512 * 512
    blocks += 1
if not blocks:
    sys.exit(f"sdist-format.py: {path} has no tar headers")
print(f"{path}: {blocks} POSIX tar headers")
