"""Local, dependency-free workloads for path stability and repeated checks."""

import hashlib
from pathlib import Path

REVISION = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
LIBRARIES = 12


def package(root, name):
    (root / "src").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
    )


def generator(root):
    package(root, "generator")
    # An independent dependency makes cache installations observable even
    # when an embedded checkout path prevents the generator itself hitting.
    package(root / "helper", "helper")
    (root / "helper/src/lib.rs").write_text("pub const VALUE: u32 = 42;\n")
    with (root / "Cargo.toml").open("a") as manifest:
        manifest.write('[workspace]\n[dependencies]\nhelper = { path = "helper" }\n')
    (root / "schema").write_text("base")
    (root / "build.rs").write_text(
        """use std::{env, fs, path::PathBuf};
fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let location = env::var("CARGO_MANIFEST_DIR").unwrap();
    let schema = fs::read_to_string("schema").unwrap();
    fs::write(out.join("generated"), format!("{location} {schema}")).unwrap();
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=schema");
}
"""
    )
    (root / "src/main.rs").write_text(
        """fn main() {
    let generated = include_str!(concat!(env!("OUT_DIR"), "/generated"));
    println!("{generated} {}", helper::VALUE);
}
"""
    )


def repeated_check(root):
    members = ", ".join(f'"lib{i}"' for i in range(LIBRARIES))
    (root / "Cargo.toml").write_text(
        f'[workspace]\nmembers = [{members}]\nresolver = "3"\n'
    )
    for i in range(LIBRARIES):
        lib = root / f"lib{i}"
        package(lib, f"check{i}")
        value = "1"
        if i:
            with (lib / "Cargo.toml").open("a") as manifest:
                manifest.write(
                    f'[dependencies]\ncheck{i - 1} = {{ path = "../lib{i - 1}" }}\n'
                )
            value = f"check{i - 1}::VALUE + 1"
        (lib / "src/lib.rs").write_text(f"pub const VALUE: u32 = {value};\n")


FIXTURES = {"path-generator": generator, "repeat-check": repeated_check}
