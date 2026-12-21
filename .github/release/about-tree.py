"""Check the x264 build's normal dependencies against cargo-about's allowlist."""

import re
import subprocess
import sys
import tomllib
from pathlib import Path

accepted = set(tomllib.loads(Path(__file__).with_name("about.toml").read_text())["accepted"])
# alternatives to Apache-2.0 in constant_time_eq
accepted.update(["CC0-1.0", "MIT-0"])
for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-gnu"):
    tree = subprocess.check_output([
        "cargo", "tree", "--color", "never", "--locked", "--features", "x264", "--target", target,
        "--edges", "normal", "--prefix", "none", "--format", "{p}\t{l}",
    ], text=True)
    for line in tree.splitlines():
        crate, expression = line.removesuffix(" (*)").split("\t")
        if crate.startswith("starfold v") and expression == "MIT AND BSD-2-Clause AND OFL-1.1":
            continue
        licences = re.split(r" AND | OR |/", expression.replace("(", "").replace(")", ""))
        if not set(licences) <= accepted:
            sys.exit(f"::error::{target}: {crate} has an unapproved licence: {expression}")
    print(f"{target}: x264 dependency licences checked")
