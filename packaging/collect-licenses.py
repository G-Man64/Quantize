#!/usr/bin/env python3
"""Collect the licence files a Quantize package must ship.

usage: collect-licenses.py OUT_DIR [LIB_DIR]

Copies LICENSE and licenses/ to OUT_DIR and writes RUST-CRATES.txt for the crates built into the
program. With LIB_DIR (the AppImage's bundled libraries) it also writes BUNDLED-LIBRARIES.md and
copies the licence texts of those libraries. That part reads the pacman database.
"""
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACMAN_DB = Path("/var/lib/pacman/local")
SYSTEM_LICENSES = Path("/usr/share/licenses")
NOTICE = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)", re.I)


def collect_crates(out):
    host = re.search(r"^host: (.+)$", subprocess.check_output(["rustc", "-vV"], text=True), re.M)[1]
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", host],
        cwd=ROOT, text=True))
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]

    # Only normal dependencies end up in the program, not build or dev ones.
    seen, todo = {root}, [root]
    while todo:
        for dep in nodes[todo.pop()]["deps"]:
            if dep["pkg"] not in seen and any(k["kind"] is None for k in dep["dep_kinds"]):
                seen.add(dep["pkg"])
                todo.append(dep["pkg"])
    seen.remove(root)

    parts = ["Rust crates built into Quantize, with their licence notices.\n"]
    for p in sorted((packages[i] for i in seen), key=lambda p: (p["name"], p["version"])):
        parts.append(f"{'=' * 80}\n{p['name']} {p['version']}\nLicence: {p['license']}\n"
                     f"Source: https://crates.io/crates/{p['name']}/{p['version']}\n")
        folder = Path(p["manifest_path"]).parent
        files = sorted(f for f in folder.iterdir() if f.is_file() and NOTICE.match(f.name))
        if not files:
            parts.append(f"Authors: {', '.join(p['authors']) or 'see source'}\n"
                         "(The crate has no licence file of its own.)\n")
        for f in files:
            parts.append(f"--- {f.name}\n{f.read_text(errors='replace').strip()}\n")
    (out / "RUST-CRATES.txt").write_text("\n".join(parts))
    print(f"    Collected notices of {len(seen)} Rust crates")


def pacman_package(name):
    """Fields of an installed package, from its `desc` file in the pacman database."""
    version = subprocess.check_output(["pacman", "-Q", name], text=True).split()[1]
    fields = {}
    for block in (PACMAN_DB / f"{name}-{version}" / "desc").read_text().strip().split("\n\n"):
        key, *values = block.split("\n")
        fields[key.strip("%")] = values
    return fields


def collect_libraries(out, libdir, version):
    libs = sorted(f.name for f in libdir.iterdir())
    if not shutil.which("pacman"):
        sys.exit("error: listing the bundled libraries needs pacman. Build on Arch Linux, or use --slim.")
    owners = {}
    for lib in libs:
        owner = subprocess.check_output(["pacman", "-Qqo", f"/usr/lib/{lib}"], text=True).split()[0]
        owners.setdefault(owner, []).append(lib)

    texts = out / "libraries"
    texts.mkdir()
    rows = []
    for name, files in sorted(owners.items()):
        p = pacman_package(name)
        base, ver = p.get("BASE", [name])[0], p["VERSION"][0]
        # Arch's git tags write the epoch with a dash. CachyOS rebuilds add ".1" to the release.
        tag = re.sub(r"(-\d+)\.\d+$", r"\1", ver).replace(":", "-")
        recipe = f"https://gitlab.archlinux.org/archlinux/packaging/packages/{base}/-/tree/{tag}"
        rows.append(f"| {name} | {ver} | {', '.join(p['LICENSE'])} | {', '.join(files)} "
                    f"| [project]({p['URL'][0]}), [build recipe]({recipe}) |")
        if (SYSTEM_LICENSES / name).is_dir():
            shutil.copytree(SYSTEM_LICENSES / name, texts / name)
        for spdx in re.findall(r"[\w.+-]+", " ".join(p["LICENSE"])):
            for folder in ("spdx", "spdx/exceptions"):
                text = SYSTEM_LICENSES / folder / f"{spdx}.txt"
                if text.is_file():
                    shutil.copy(text, texts / text.name)

    (out / "BUNDLED-LIBRARIES.md").write_text(f"""# Libraries bundled in this AppImage

This AppImage contains FFmpeg built with GPL parts (such as x264 and x265), so the AppImage as a whole
is distributed under the GNU General Public License, version 3. See `LICENSE`.

Source code:

- Quantize {version}: https://github.com/G-Man64/Quantize/tree/v{version}
- Libraries: copied unmodified from the packages of Arch Linux or a distribution based on it. Each
  build recipe below names the exact upstream source and holds any patches and build options.

If a source is no longer available, open an issue at https://github.com/G-Man64/Quantize/issues and
we will provide it.

Licence texts are in `libraries/`.

| Package | Version | Licence | Files | Source |
|---|---|---|---|---|
""" + "\n".join(rows) + "\n")
    print(f"    Collected licences of {len(owners)} bundled packages ({len(libs)} libraries)")


def main():
    out = Path(sys.argv[1])
    shutil.rmtree(out, ignore_errors=True)
    shutil.copytree(ROOT / "licenses", out)
    shutil.copy(ROOT / "LICENSE", out / "LICENSE")
    collect_crates(out)
    if len(sys.argv) > 2:
        version = re.search(r'^version = "(.+)"', (ROOT / "Cargo.toml").read_text(), re.M)[1]
        collect_libraries(out, Path(sys.argv[2]), version)


main()
