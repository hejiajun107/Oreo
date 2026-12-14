"""Build the companion UI guest from model_frame_ui.c using wasm32 clang and wasm-ld."""
from pathlib import Path
import argparse
import struct
import subprocess
import tempfile

def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("clang")
    cli.add_argument("linker")
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    source = Path(__file__).with_name("model_frame_ui.c")
    with tempfile.TemporaryDirectory() as folder:
        obj = Path(folder) / "ui.o"
        subprocess.run([args.clang, "--target=wasm32-wasip1", "-O2", "-mno-reference-types",
                        "-emit-llvm", "-c", str(source), "-o", str(obj)], check=True)
        subprocess.run([args.linker, "--no-entry", "--export-memory", "--initial-memory=262144",
                        "--max-memory=262144", "--strip-all", str(obj), "-o", str(args.output)], check=True)
    # Separate from the statics, the stack, and all per-object slots.
    section = b"\x0dvera.delivery" + struct.pack("<BII", 1, 196608, 32768)
    with args.output.open("ab") as output:
        output.write(bytes((0, len(section))) + section)

if __name__ == "__main__":
    main()
