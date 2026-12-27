#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Writes the third-party notices and a CycloneDX SBOM for one built program.

Usage: third-party.py <target triple> <name> <program> <source commit> <output folder>
Reads Cargo.lock and the downloaded packages only; it does not use the network.
"""
import hashlib, json, os, pathlib, re, subprocess, sys, uuid

ROOT = pathlib.Path(__file__).resolve().parent.parent
UPSTREAM = ROOT / "release" / "licences"
# Packages that are published without a licence file, and the upstream text to use.
FROM_UPSTREAM = {
    "objc2": ["block2", "objc2", "objc2-app-kit", "objc2-core-foundation", "objc2-encode", "objc2-foundation"],
    "rust-ctor": ["dtor"],
    "lyon": ["lyon", "lyon_algorithms", "lyon_geom", "lyon_path", "lyon_tessellation"],
    "malloc_buf": ["malloc_buf"], "pathfinder": ["pathfinder_geometry", "pathfinder_simd"],
    "profiling": ["profiling"], "seahash": ["seahash"], "stacksafe": ["stacksafe"],
    "svg_fmt": ["svg_fmt"], "taffy": ["taffy"], "zune": ["zune-inflate"],
}
UPSTREAM_OF = {crate: name for name, crates in FROM_UPSTREAM.items() for crate in crates}
# No text and no copyright line anywhere, also not upstream. Apache-2.0 is one of the choices.
AS_APACHE = {"leak", "leaky-cow", "mac"}
NO_TEXT = {"block": "MIT", "pake-cpace": "ISC"}  # Only one licence is offered: its standard text.
ISC = """Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted, provided that the above copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE."""
NAMES = re.compile(r"^(licen[sc]e|copying|notice|copyright|unlicense|ofl|authors|third)", re.I)
SKIP_ENDS = (".rs", ".toml", ".py", ".html", ".json", ".sh")
SKIP_DIRS = {"target", "tests", "test", "examples", "benches", "fuzz"}


def cargo(*args):
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def texts_of(package):
    base = pathlib.Path(package["manifest_path"]).parent
    found = []
    for folder, dirs, files in os.walk(base):
        depth = len(pathlib.Path(folder).relative_to(base).parts)
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS) if depth < 3 else []
        found += [pathlib.Path(folder, f) for f in sorted(files) if NAMES.match(f) and not f.lower().endswith(SKIP_ENDS)]
    if package.get("license_file"):
        named = (base / package["license_file"]).resolve()
        if named.is_file() and named not in [f.resolve() for f in found]:
            found.append(named)
    texts = [f.read_bytes().decode("utf-8", "replace").replace("\r\n", "\n").strip() for f in found if f.stat().st_size < 400_000]
    return [t for t in texts if len(t) >= 20]


def main():
    target, name, program, commit, out = sys.argv[1:6]
    out = pathlib.Path(out)
    digest = hashlib.sha256(pathlib.Path(program).read_bytes()).hexdigest()
    packages = {(p["name"], p["version"]): p for p in json.loads(cargo("metadata", "--locked", "--offline", "--all-features", "--format-version", "1"))["packages"]}
    version = next(v for n, v in packages if n == "momiji-app")
    checksums = {}
    for block in (ROOT / "Cargo.lock").read_text().split("[[package]]")[1:]:
        field = {k: m[1] for k in ("name", "version", "checksum") if (m := re.search(rf'^{k} = "(.*)"', block, re.M))}
        checksums[(field["name"], field["version"])] = field.get("checksum")
    tree = cargo("tree", "--locked", "--offline", "-p", "momiji-app", "--no-default-features", "--features", "native", "--target", target, "-e", "normal,no-proc-macro", "--prefix", "none", "-f", "{p}")
    crates = sorted({(m[1], m[2]) for line in tree.splitlines() if (m := re.match(r"(\S+) v(\S+)", line)) and not m[1].startswith("momiji-")})
    mit = (UPSTREAM / "mit.txt").read_text(encoding="utf-8").strip()
    apache = (ROOT / "LICENSE").read_text(encoding="utf-8").strip()
    numbers, order, entries, components = {}, [], [], []

    def number(text):
        key = re.sub(r"\s+", " ", text)
        if key not in numbers:
            numbers[key] = len(numbers) + 1
            order.append(text)
        return numbers[key]

    for crate in crates:
        package, note = packages[crate], ""
        licence = package["license"] or "see text"
        used = texts_of(package)
        if not used:
            if crate[0] in UPSTREAM_OF:
                used, note = [(UPSTREAM / f"{UPSTREAM_OF[crate[0]]}.txt").read_text(encoding="utf-8").strip()], " (text from the upstream repository)"
            elif crate[0] in AS_APACHE and "Apache-2.0" in licence:
                used, note = [apache], " (used under Apache-2.0; no licence file or copyright line was published)"
            elif NO_TEXT.get(crate[0]) == licence:
                people = ", ".join(re.sub(r"\s*<[^>]*>", "", a) for a in package["authors"])
                head = f"[{crate[0]} {crate[1]} is licensed {licence} by its Cargo.toml. No licence file or copyright line was published. The authors field names: {people}. The standard text of the licence follows.]"
                used, note = [f"{head}\n\n{mit if licence == 'MIT' else ISC}"], " (no licence file or copyright line was published)"
            else:
                sys.exit(f"No licence text for {crate[0]} {crate[1]} ({licence})")
        ids = sorted({number(t) for t in used})
        url = f"https://crates.io/crates/{crate[0]}/{crate[1]}"
        entries.append(f"{crate[0]} {crate[1]}\n    licence: {licence}{note}\n    source:  {url}\n    texts:   {', '.join(map(str, ids))}")
        purl = f"pkg:cargo/{crate[0]}@{crate[1]}"
        component = {"type": "library", "bom-ref": purl, "name": crate[0], "version": crate[1], "purl": purl, "licenses": [{"expression": re.sub(r"\s*/\s*", " OR ", licence)}]}
        if checksums.get(crate):
            component["hashes"] = [{"alg": "SHA-256", "content": checksums[crate]}]
        components.append(component)

    mpl = [c for c in crates if "MPL" in (packages[c]["license"] or "")]
    head = f"""THIRD-PARTY LICENCES / 第三者のライセンス
Momiji Editor {version} ({name})

This program contains the {len(crates)} libraries below. Each keeps its own licence. Where a
licence offers a choice, Momiji Editor uses any one of the offered licences; all texts that
came with the package are given. The numbers refer to the texts in part 2. The program also
contains the Rust standard library: see RUST-STANDARD-LIBRARY-COPYRIGHT.html.

このプログラムは次の {len(crates)} 個のライブラリを含みます。番号は第 2 部の文の番号です。
"""
    for crate, ver in mpl:
        head += f"""
{crate} {ver} is covered by the Mozilla Public License 2.0 and is used without changes. Its
source code is available at https://crates.io/api/v1/crates/{crate}/{ver}/download
and {packages[(crate, ver)]["repository"]}
{crate} {ver} は MPL-2.0 です。変更せずに使っています。ソースは上の場所から入手できます。
"""
    line = "=" * 78
    text = f"{head}\n{line}\nPART 1: LIBRARIES\n{line}\n\n" + "\n".join(entries) + f"\n\n{line}\nPART 2: TEXTS\n{line}\n"
    text += "".join(f"\n----- [{i}] {'-' * 60}\n\n{t}\n" for i, t in enumerate(order, 1))
    out.mkdir(parents=True, exist_ok=True)
    (out / f"THIRD-PARTY-LICENSES-{name}.txt").write_text(text, encoding="utf-8")
    components.append({"type": "library", "bom-ref": "rust-std", "name": "rust-standard-library", "version": re.search(r'channel = "(.+?)"', (ROOT / "rust-toolchain.toml").read_text()).group(1), "licenses": [{"expression": "MIT OR Apache-2.0"}]})
    bom = {
        "bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
        "serialNumber": f"urn:uuid:{uuid.uuid5(uuid.NAMESPACE_URL, 'momiji-editor/' + digest)}",
        "metadata": {"component": {
            "type": "application", "bom-ref": "momiji-editor", "name": "Momiji Editor", "version": version,
            "licenses": [{"license": {"id": "Apache-2.0"}}], "hashes": [{"alg": "SHA-256", "content": digest}],
            "properties": [{"name": "momiji:target", "value": target}, {"name": "momiji:source-commit", "value": commit},
                           {"name": "momiji:scope", "value": "normal dependencies of the locked build; build-time tools are not listed"}]}},
        "components": components,
    }
    (out / f"momiji-editor-{version}-{name}.cdx.json").write_text(json.dumps(bom, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{name}: {len(crates)} libraries, {len(order)} texts, program {digest[:16]}")


main()
