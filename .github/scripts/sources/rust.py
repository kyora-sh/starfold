import tomllib

import update as u

# the toolchain is its own update: a compiler jump can redden CI (new clippy lints) and must not hold back the other tools
old = u.versions["RUST_TOOLCHAIN"]
rust = tomllib.loads(u.get("https://static.rust-lang.org/dist/channel-rust-stable.toml"))
stable = u.check(u.semver, rust["pkg"]["rust"]["version"].split()[0])
if u.number(stable) > u.number(old):
    notes = u.get("https://raw.githubusercontent.com/rust-lang/rust/stable/RELEASES.md")
    u.scan(notes.partition("Version " + old + " ")[0])
    u.change("Rust", old, stable, f"https://github.com/rust-lang/rust/releases/tag/{stable}")
    u.pin("RUST_TOOLCHAIN", stable)
    u.finish("Rust toolchain")
