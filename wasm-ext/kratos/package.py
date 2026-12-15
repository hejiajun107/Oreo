"""Build a reproducible Kratos guest SDK without any retail inputs."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import zipfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
SCHEMA = "src/rules/kratos_ae/abi.rs"
GUIDE = "docs/zh-CN/kratos-wasm.md"
CONTENTS = [SCHEMA, GUIDE, "LICENSE-GPL", "LICENSES/KratosPP.txt", "docs/zh-CN/kratos.md"]
CONTENTS += [
    "wasm-ext/kratos/" + path
    for path in (
        "kratos.wasm", "src/lib.rs", "README.md", "build.py", "package.py", "example.ini",
        "demo.py", "test_demo.py", "test.mjs", "fixtures/catalog.ini",
    )
]


def checked_files():
    for cmd in (
        [sys.executable, "-B", "build.py", "--check"],
        ["node", "test.mjs"],
        [sys.executable, "-B", "test_demo.py"],
    ):
        subprocess.run(cmd, cwd=HERE, check=True)
    files = {}
    for path in CONTENTS:
        data = (ROOT / path).read_bytes()
        files[path] = data if path.endswith(".wasm") else data.replace(b"\r\n", b"\n")
    tests = files["wasm-ext/kratos/test.mjs"].decode()
    guide = files[GUIDE].decode()
    schema = files[SCHEMA].decode().split("pub mod kind {")[1].split("}")[0]
    pairs = re.findall(r'^\s*\[(\d+),\s*"(\w+)"', tests, re.M)
    rows = re.findall(r"^\| (\d+) \| (\w+) \|", guide, re.M)
    ids = re.findall(r"pub const ([A-Z_]+): i32 = (\d+);", schema)
    expected = [(i, name.replace("_", "").lower()) for name, i in ids if i != "0"]
    if (
        len(pairs) != 44 or rows != pairs
        or expected != [(i, name.lower()) for i, name in pairs]
        or files["wasm-ext/kratos/example.ini"].decode().strip() not in guide
    ):
        raise ValueError("Check the 44 IDs and sample in the schema, guest tests and guide")
    metadata = {
        "name": "Oreo Kratos WASM",
        "abi": re.search(r"pub const ABI: i64 = (0x[\da-fA-F_]+)", files[SCHEMA].decode())[1],
        "engine": "https://github.com/ppap11404/Oreo",
        "activation": "[General] KratosWasm=yes",
        "guest": "wasm-ext/kratos/kratos.wasm",
        "embedded": True,
        "effects": [{"id": int(index), "name": name} for index, name in pairs],
        "sha256": {path: hashlib.sha256(data).hexdigest() for path, data in sorted(files.items())},
    }
    files["manifest.json"] = (json.dumps(metadata, indent=2) + "\n").encode()
    return files


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="new zip file")
    args = parser.parse_args()
    files = checked_files()
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(args.out, "x") as archive:
        for path, data in sorted(files.items()):
            entry = zipfile.ZipInfo(path, (1980, 1, 1, 0, 0, 0))
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            archive.writestr(entry, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)
    with zipfile.ZipFile(args.out) as archive:
        if archive.testzip() or {f: archive.read(f) for f in archive.namelist()} != files:
            raise ValueError("Failed to verify the packaged files")
    print(args.out, hashlib.sha256(args.out.read_bytes()).hexdigest())


if __name__ == "__main__":
    main()
