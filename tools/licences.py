"""Collects the licences of all code inside Bluelark into crates/bluelark/res/licences.txt."""

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = "x86_64-pc-windows-msvc"


def run(*args):
    done = subprocess.run(["cargo", *args], cwd=ROOT, capture_output=True, text=True, encoding="utf-8", check=True)
    return done.stdout


def main():
    tree = run("tree", "--offline", "-p", "bluelark", "-e", "normal", "--target", TARGET, "--prefix", "none", "--format", "{p}")
    used = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    packages = json.loads(run("metadata", "--offline", "--format-version", "1", "--filter-platform", TARGET))["packages"]
    parts = ["Bluelark contains the following open-source code.\n"]
    texts = {}
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if (package["name"], "v" + package["version"]) not in used or package["source"] is None:
            continue
        name = f'{package["name"]} {package["version"]} ({package["license"]}) {package["repository"] or ""}'
        parts.append(name.rstrip())
        files = [f for f in sorted(Path(package["manifest_path"]).parent.iterdir())
                 if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE"))]
        if not files:
            print("no licence file:", name)
        for file in files:
            text = file.read_text(encoding="utf-8", errors="replace").strip()
            texts.setdefault(text, []).append(package["name"])
    for text, names in texts.items():
        parts.append("\n" + "=" * 80 + "\n" + ", ".join(dict.fromkeys(names)) + "\n" + "=" * 80 + "\n\n" + text)
    out = ROOT / "crates/bluelark/res/licences.txt"
    out.write_text("\n".join(parts) + "\n", encoding="utf-8", newline="\n")
    print(out, len(texts), "licence texts")


main()
