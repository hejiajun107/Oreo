"""Rebuild the restricted Lua guest with Lua 5.4.9 and the WASI SDK."""

import argparse
import json
import struct
import pathlib
import re
import shutil
import subprocess
import tempfile


ROOT = pathlib.Path(__file__).resolve().parent
EXCLUDED_SOURCES = {
    "lua.c", "luac.c", "linit.c", "liolib.c", "loslib.c", "loadlib.c",
    "ldblib.c", "lcorolib.c", "lmathlib.c",
}
EXCLUDED_BASE = {"dofile", "load", "loadfile", "print", "pcall", "xpcall"}


def delivery_offset(data):
    """Locate the reserved buffer in a wasm32 active data segment, outside script storage."""
    marker = b"OREO_LUA_EVENT_BUFFER_V1"
    if data.count(marker) != 1:
        raise ValueError("Expected a unique delivery marker")
    pos = data.index(marker)

    def leb(i):
        value = shift = 0
        while True:
            b = data[i]
            value |= (b & 127) << shift
            i += 1
            if b < 128:
                return value, i
            shift += 7

    i = 8
    while i < len(data):
        kind = data[i]
        size, j = leb(i+1)
        i = j+size
        if kind != 11:
            continue
        count, j = leb(j)
        for _ in range(count):
            if data[j:j+2] != bytes([0, 65]):
                raise ValueError("Expected active data in memory 0")
            address, j = leb(j+2)
            length, j = leb(j+1)
            if j <= pos < j+length:
                return address + pos-j
            j += length
    raise ValueError("Missing delivery buffer")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lua_source", type=pathlib.Path, help="Lua 5.4.9 source tree")
    parser.add_argument("compiler", type=pathlib.Path, help="WASI SDK clang or Zig")
    parser.add_argument("--sysroot", type=pathlib.Path)
    parser.add_argument("--resource-dir", type=pathlib.Path)
    parser.add_argument("--linker", type=pathlib.Path)
    parser.add_argument("--builtins", type=pathlib.Path, help="provide the WASI compiler builtins archive explicitly")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory() as work:
        source = pathlib.Path(work) / "lua"
        shutil.copytree(args.lua_source / "src", source)
        api = (ROOT / "api.lua").read_text(encoding="utf-8")
        (source / "api.inc").write_text("static const char api_source[] = " + json.dumps(api) + ";")
        base = source / "lbaselib.c"
        original = base.read_text(encoding="utf-8")
        pattern = r'^\s*\{"(' + "|".join(sorted(EXCLUDED_BASE)) + r')", [^\n]+\n'
        restricted, count = re.subn(pattern, "\n", original, flags=re.MULTILINE)
        if count != len(EXCLUDED_BASE):
            raise ValueError(f"Expected {len(EXCLUDED_BASE)} Lua library entries, found {count}")
        base.write_text(restricted, encoding="utf-8")
        errors = source / "ldo.c"
        text = errors.read_text(encoding="utf-8")
        if text.count("#include <setjmp.h>") != 1:
            raise ValueError("Expected Lua's setjmp include")
        errors.write_text(text.replace("#include <setjmp.h>\n", ""), encoding="utf-8")
        inputs = sorted(path for path in source.glob("*.c") if path.name not in EXCLUDED_SOURCES)
        zig = args.compiler.stem.lower() == "zig"
        target = ["cc", "-target", "wasm32-wasi"] if zig else ["--target=wasm32-wasip1"]
        command = [
            str(args.compiler), *target, "-O2", "-DNDEBUG", "-mno-reference-types",
            "-ffunction-sections", "-fdata-sections", "-I", str(source),
            "-include", str(ROOT / "config.h"),
        ]
        for flag, value in (
            ("--sysroot=", args.sysroot), ("-resource-dir=", args.resource_dir),
        ):
            if value:
                command.append(flag + str(value.resolve()))
        inputs.insert(0, ROOT / "rules.c")
        # Strip relocation padding (in particular call_indirect's reserved
        # zero byte) for the game's reference-types-free Wasm validator.
        link = ["--no-entry", "--export-memory", "--gc-sections", "--strip-all",
                "--compress-relocations", "-z", "stack-size=131072"]
        output = ["-o", str(ROOT / "rules.wasm")]
        if args.linker:
            if not args.sysroot or not args.builtins:
                parser.error("--linker requires --sysroot and --builtins")
            objects = []
            for path in inputs:
                bitcode = pathlib.Path(work) / (path.stem + ".bc")
                subprocess.run([*command, "-emit-llvm", "-c", str(path), "-o", str(bitcode)], check=True)
                objects.append(str(bitcode))
            libc = args.sysroot / "lib" / "wasm32-wasip1" / "libc.a"
            subprocess.run([str(args.linker), *link, *objects, str(libc), str(args.builtins), *output], check=True)
        else:
            subprocess.run([*command, "-nostartfiles", "-Wl," + ",".join(link), *map(str, inputs), *output], check=True)

    # Version 1, one notification. Keep the Lua guest and model_frame_ui.c in sync.
    section = b"\x0bvera.notify\x01\x01\0\0\0\x09\0OreoFrame"
    offset = delivery_offset((ROOT / "rules.wasm").read_bytes())
    delivery = b"\x0dvera.delivery" + struct.pack("<BII", 1, offset, 64*120)
    with (ROOT / "rules.wasm").open("ab") as guest:
        guest.write(bytes((0, len(delivery))) + delivery)
        guest.write(bytes((0, len(section))) + section)


if __name__ == "__main__":
    main()
