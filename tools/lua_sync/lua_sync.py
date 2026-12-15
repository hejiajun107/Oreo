"""Compare two Oreo OREO_LUA_SYNC_LOG streams or start a local two-player test."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from itertools import zip_longest

FIELDS = ("started", "disabled", "calls", "rng", "ops", "budget", "globals", "pages")


def rows(path):
    with Path(path).open(encoding="utf-8") as stream:
        header = json.loads(next(stream, ""))
        if header["format"] != 1:
            raise ValueError("unknown trace version")
        identities = header["modules"]
        if not identities:
            raise ValueError(f"{path}: no rules modules")
        for item in identities:
            if item["slot"] not in ("Mod", "Map") or len(item["sha256"]) != 64:
                raise ValueError(f"{path}: invalid module identity")
        yield identities
        last = None
        for line in stream:
            row = json.loads(line)
            frame = row["frame"]
            if last is not None and frame != last + 1:
                raise ValueError(f"{path}: nonconsecutive frames {last} -> {frame}")
            if [m["slot"] for m in row["slots"]] != [m["slot"] for m in identities]:
                raise ValueError(f"{path}: module list changed at {frame}")
            for slot in row["slots"]:
                if not all(k in slot["calls"] for k in (
                    "draws", "random_order", "events", "event_order", "first_events"
                )):
                    raise ValueError(f"{path}: incomplete calls at {frame}")
            last = frame
            yield row


def difference(a, b):
    for left, right in zip(a["slots"], b["slots"], strict=True):
        for field in FIELDS:
            x, y = left[field], right[field]
            if x == y:
                continue
            if field == "pages":
                i, (x, y) = next((i, pair) for i, pair in enumerate(zip_longest(x, y))
                                 if pair[0] != pair[1])
                field = f"memory.page[{i}]"
            elif field == "calls":
                key = next(k for k in ("events", "event_order", "first_events", "draws", "random_order")
                           if x[k] != y[k])
                if key == "event_order" and x["first_events"] != y["first_events"]:
                    i, (x, y) = next((i, pair) for i, pair in enumerate(
                        zip_longest(x["first_events"], y["first_events"])) if pair[0] != pair[1])
                    field = f"event[{i}]"
                else:
                    x, y, field = x[key], y[key], key
            return left["slot"], field, x, y
    for key in ("before", "digests", "checksum"):
        if a[key] != b[key]:
            return ("shared" if key == "digests" else "match", key, a[key], b[key])
    return None


def compare(path_a, path_b):
    left, right = rows(path_a), rows(path_b)
    try:
        return compare_rows(left, right)
    finally:
        left.close()
        right.close()


def compare_rows(left, right):
    a, b = next(left), next(right)
    if a != b:
        return dict(status="different", field="module_identity", left=a, right=b)
    summary = dict(status="equal", frames=0, draws=0, events=0,
                   probe_draws=0, probe_events=0, peak_ops=0, modules=a)
    digest = hashlib.sha256()
    for a, b in zip_longest(left, right):
        if a is None or b is None:
            return dict(summary, status="incomplete", reason="unequal trace lengths")
        frame = a["frame"]
        if frame != b["frame"]:
            return dict(summary, status="incomplete", reason="different frame ranges")
        diff = difference(a, b)
        if diff:
            slot, field, x, y = diff
            return dict(summary, status="different", frame=frame, module=slot, field=field,
                        left=x, right=y, checksum=[a["checksum"], b["checksum"]])
        for slot in a["slots"]:
            if slot["disabled"]:
                return dict(summary, status="stopped", frame=frame, module=slot["slot"])
            summary["events"] += slot["calls"]["events"]
            summary["draws"] += slot["calls"]["draws"]
            # Embedded map scripts have their own event queue and RNG.
            if slot["slot"] == "Mod":
                summary["probe_draws"] += slot["calls"]["draws"]
                summary["probe_events"] += slot["calls"]["events"]
            summary["peak_ops"] = max(summary["peak_ops"], slot["ops"])
        digest.update(a["checksum"].to_bytes(4, "little"))
        summary.setdefault("first", frame)
        summary["last"] = frame
        summary["frames"] += 1
    if not summary["frames"]:
        raise ValueError("empty frame stream")
    summary["checksum_sha256"] = digest.hexdigest()
    return summary


def prepare(w, i, ports, args):
    mod = w / "Mods" / "SyncProbe"
    mod.mkdir(parents=True)
    (w / ".oreo-sync-probe").touch(exist_ok=False)
    (mod / "mod.ini").write_text("[Mod]\nName=SyncProbe\nVersion=1\n", encoding="ascii")
    shutil.copyfile(Path(__file__).with_name("sync_probe.lua"), mod / "rules.lua")
    shutil.copyfile(args.ui, mod / "ui.wasm")
    if args.mismatch and i:
        with (mod / "rules.lua").open("ab") as f:
            f.write(b"\n-- deliberately different source\n")
    shutil.copyfile(args.map, w / "spawnmap.ini")
    width, height = [(1024, 768), (1280, 720)][i]
    settings = f"""[VERA]
SkipIntro=yes
FullScreen=no
GameResolution={width}x{height}
HighRefreshRateInBattle={['no','yes'][i]}
VSync={['yes','no'][i]}
[Video]
FullScreen=no
ScreenWidth={width}
ScreenHeight={height}
[Intro]
Play=no
[Audio]
SoundVolume=0
VoiceVolume=0
ScoreVolume=0
InGameMusic=no
"""
    for name in ("VERA.INI", "RA2MD.ini"):
        (w / name).write_text(settings, encoding="ascii")
    config = f"""[paths]
ra2_dir = {json.dumps(args.data.resolve().as_posix(), ensure_ascii=False)}
settings_dir = "."
[graphics]
vxl_breakup = {['true','false'][i]}
ts_voxel_lighting = {['false','true'][i]}
"""
    (w / "config.toml").write_text(config, encoding="utf8")
    ini = f"""[Settings]
Name=Player{i}
Side={i}
Color={5-i}
PlayerCount=2
SourceIndex={i}
Seed={args.seed}
GameSpeed=0
Scenario=spawnmap.ini
SpecialHouseIsAlly=No
Credits=10000
AIPlayers=0
Host={['True','False'][i]}
Port={ports[i]}
FrameSendRate=3
[Other1]
Name=Player{1-i}
Side={1-i}
Color={4+i}
SourceIndex={1-i}
Ip=127.0.0.1
Port={ports[1-i]}
[SpawnLocations]
Multi1={i}
Multi2={1-i}
"""
    (w / "spawn.ini").write_text(ini, encoding="ascii")


def duel(args):
    if not args.exe.is_file() or not args.data.is_dir() or not args.map.is_file():
        raise ValueError("check --exe, --data and --map")
    if args.frames < 60 or args.timeout < 1:
        raise ValueError("use at least 60 frames and a positive timeout")
    args.out.mkdir(exist_ok=True, parents=True)
    root = Path(tempfile.mkdtemp(prefix="sync-", dir=args.out.resolve()))
    print(root, file=sys.stderr, flush=True)
    dirs = [root / "host", root / "guest"]
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as a, \
            socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as b:
        for s in (a,b):
            s.bind(("127.0.0.1", 0))
        ports = [s.getsockname()[1] for s in (a,b)]
        for i, w in enumerate(dirs):
            prepare(w, i, ports, args)
    procs = []
    try:
        for i, w in enumerate(dirs):
            env = dict(os.environ, OREO_LUA_SYNC_PROBE="1", OREO_LUA_SYNC_LOG=str(w / "sync.jsonl"),
                       VERA20K_SPAWN_LEAVE_AT_FRAME=str(args.frames),
                       VERA20K_SPAWN_HIDDEN_WINDOW="1", VERA20K_GRAPHICS_API="vulkan",
                       RAYON_NUM_THREADS=str([1,4][i]), RUST_LOG="info")
            with (w / "console.log").open("wb") as f:
                procs.append(subprocess.Popen(
                    [str(args.exe.resolve()), "--mod", "SyncProbe", "-SPAWN", "-WIN"],
                    cwd=w, env=env, stdout=f, stderr=subprocess.STDOUT,
                    creationflags=getattr(subprocess,"CREATE_NO_WINDOW",0)))
        deadline = time.monotonic()+args.timeout
        while any(p.poll() is None for p in procs):
            if args.mismatch:
                for w, proc in zip(dirs, procs):
                    path = w / "spawn_result.json"
                    if proc.poll() is None or not path.exists():
                        continue
                    result = json.loads(path.read_text(encoding="utf-8-sig"))
                    if (result.get("result") == "failed" and result.get("frames") == 0
                            and "different rules files" in (result.get("reason") or "")
                            and not any((d / "sync.jsonl").exists() for d in dirs)):
                        report = dict(status="rejected", side=w.name, result=result)
                        (root / "report.json").write_text(json.dumps(report,indent=2),encoding="utf8")
                        return report
            if time.monotonic() >= deadline:
                raise ValueError(f"match timeout, inspect {root}")
            time.sleep(0.2)
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
            p.wait()
    results = [json.loads((w / "spawn_result.json").read_text(encoding="utf-8-sig")) for w in dirs]
    if args.mismatch:
        rejected = any(r.get("result") == "failed" and r.get("frames") == 0
                       and "different rules files" in (r.get("reason") or "") for r in results)
        status = "rejected" if rejected and not any((w/"sync.jsonl").exists() for w in dirs) else "unexpected"
        report = dict(status=status, results=results)
        (root / "report.json").write_text(json.dumps(report,indent=2),encoding="utf8")
        return report
    summary = compare(*(w / "sync.jsonl" for w in dirs))
    summary["results"] = results
    summary["seed"] = args.seed
    if summary["status"] == "equal" and (
        any(p.returncode for p in procs)
        or any(r["exit_code"] != 0 or r["mode"]!="direct" or r["source_index"]!=i
               or r["frames"] < args.frames or r["frames"] != summary["last"]
               for i, r in enumerate(results))
        or summary["first"] != 0 or summary["probe_draws"] != 12 * summary["frames"]
        or summary["probe_events"] == 0
    ):
        summary["status"] = "incomplete"
    (root / "report.json").write_text(json.dumps(summary,indent=2),encoding="utf8")
    return summary


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cmd = cli.add_subparsers(dest="cmd", required=True)
    diff = cmd.add_parser("compare")
    diff.add_argument("left", type=Path)
    diff.add_argument("right", type=Path)
    run = cmd.add_parser("stress")
    for key in ("exe","data","map","out"):
        run.add_argument("--"+key, type=Path, required=True)
    run.add_argument("--ui", type=Path, default=Path(__file__).resolve().parents[2] / "wasm-ext/lua/ui.wasm")
    run.add_argument("--frames", type=int, default=1200)
    run.add_argument("--timeout", type=int, default=240)
    run.add_argument("--seed", type=int, default=77)
    run.add_argument("--mismatch", action="store_true")
    args = cli.parse_args()
    try:
        result = compare(args.left, args.right) if args.cmd == "compare" else duel(args)
    except (OSError, ValueError, TypeError, KeyError, IndexError) as error:
        print(f"Invalid or incomplete run: {error}", file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return 0 if result["status"] in ("equal", "rejected") else 1


if __name__=="__main__":
    sys.exit(main())
