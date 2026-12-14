"""Rebuild the restricted Lua guest with Lua 5.4.9 and the WASI SDK."""

import argparse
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
    with (ROOT / "rules.wasm").open("ab") as guest:
        guest.write(bytes((0, len(section))) + section)


if __name__ == "__main__":
    main()
