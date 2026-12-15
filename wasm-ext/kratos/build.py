"""Build the built-in, import-free Kratos decision module with rustc (no crates)."""
import argparse
import hashlib
from pathlib import Path
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent


def build():
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true", help="compare with the checked-in module")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        output = Path(directory) / "guest.wasm"
        subprocess.run([
            "rustc", "--edition=2024", "--target=wasm32-unknown-unknown",
            "--crate-name=kratos", "--crate-type=cdylib", "-Cpanic=abort",
            "-Copt-level=s", "-Ctarget-cpu=mvp", "-Cstrip=symbols", "-Cdebuginfo=0",
            # Strip padded call_indirect table operands rejected by the
            # simulation sandbox's MVP (no reference-types) validator.
            "-Clink-arg=--compress-relocations", "-Clink-arg=--export=__heap_base", "-Clink-arg=--stack-first", "-Clink-arg=-zstack-size=32768",
            "-Clink-arg=--initial-memory=131072", "-Clink-arg=--max-memory=131072",
            "src/lib.rs", "-o", str(output)
        ], cwd=ROOT, check=True)
        binary = output.read_bytes()
    # First 64 KiB: stack + read-only data. Second page: RFC 0001 decision buffer.
    section = b"\x0dvera.delivery" + struct.pack("<BII", 1, 65536, 512)
    binary += bytes([0, len(section)]) + section
    dest = ROOT / "kratos.wasm"
    if args.check:
        if binary != dest.read_bytes():
            raise SystemExit("kratos.wasm differs (check rustc version or rebuild)")
    else:
        dest.write_bytes(binary)
    print(dest.name, len(binary), hashlib.sha256(binary).hexdigest())


if __name__ == "__main__":
    build()
