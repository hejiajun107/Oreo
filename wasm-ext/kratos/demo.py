"""Create a new demo mod from the owner's unpacked, unmodified rulesmd.ini."""
import argparse
from pathlib import Path

HERE = Path(__file__).resolve().parent


def merge_demo(data, example):
    if b"\0" in data or b"\0" in example:
        raise ValueError("Use an ASCII-compatible rulesmd.ini, not UTF-16 or a MIX file")
    bom = b"\xef\xbb\xbf" if data.startswith(b"\xef\xbb\xbf") else b""

    def records(content):
        current = None
        for index, line in enumerate(content.splitlines(keepends=True)):
            body = line.partition(b";")[0].strip()
            if body.startswith(b"[") and body.endswith(b"]"):
                current = body[1:-1].strip().lower()
                yield index, current, None, None
            elif current and b"=" in body:
                yield index, current, body.partition(b"=")[0].strip().lower(), body

    required = {b"general": {}, b"htnk": {}}
    definition = b"oreokdemo"
    additional = []
    for _, section, key, line in records(example):
        if section == definition:
            if line is not None:
                additional.append(line)
        elif section in required and key:
            required[section][key] = line
    if not all(required.values()) or not additional:
        raise ValueError("Missing demo sections from example.ini")
    positions = {}
    for index, section, key, _ in records(data[len(bom):]):
        if section == definition:
            raise ValueError("[OreoKDemo] already exists")
        if section not in required:
            continue
        if key is None:
            if section in positions:
                raise ValueError(f"Repeated section [{section.decode()}]")
            positions[section] = index
        elif key in required[section] or (section == b"general" and key == b"kratos"):
            raise ValueError(f"Merge the existing [{section.decode()}] {key.decode()} manually")
    if set(positions) != set(required):
        raise ValueError("Expected stock rules with both [General] and [HTNK]")
    newline = b"\r\n" if b"\r\n" in data else b"\n"
    lines = data[len(bom):].splitlines(keepends=True)
    for section, index in sorted(positions.items(), key=lambda item: item[1], reverse=True):
        if not lines[index].endswith(b"\n"):
            lines[index] += newline
        lines.insert(index + 1, newline.join(required[section].values()) + newline)
    return bom + b"".join(lines) + newline * 2 + newline.join([b"[OreoKDemo]", *additional, b""])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rules", type=Path, help="input rulesmd.ini")
    parser.add_argument("out", type=Path, help="new mod folder, e.g. Game/Mods/KratosDemo")
    args = parser.parse_args()
    try:
        rules = merge_demo(args.rules.read_bytes(), (HERE / "example.ini").read_bytes())
        args.out.mkdir(parents=True, exist_ok=False)
        with (args.out / "rulesmd.ini").open("xb") as dest:
            dest.write(rules)
        with (args.out / "mod.ini").open("xb") as dest:
            dest.write(b"[Mod]\r\nName=KratosDemo\r\nVersion=1\r\n")
    except (OSError, ValueError) as err:
        parser.error(str(err))
    print(args.out)


if __name__ == "__main__":
    main()
