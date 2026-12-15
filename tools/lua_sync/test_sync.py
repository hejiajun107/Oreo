"""Unit tests for stream comparison. Run beside lua_sync.py."""
import copy
import unittest
import json
import tempfile
from pathlib import Path

if __package__:
    from .lua_sync import compare, compare_rows, difference
else:
    from lua_sync import compare, compare_rows, difference


def row():
    return {
        "frame": 7, "before": 19, "checksum": 8, "digests": [10],
        "slots": [{
            "slot": "Mod", "started": True, "disabled": False,
            "globals": 1, "pages": [11, 22], "rng": [0, 1, 2, 77], "ops": 555, "budget": 999,
            "calls": {"events": 2, "event_order": 177, "first_events": [[1], [2]],
                      "draws": 12, "random_order": 12},
        }],
    }


class Comparison(unittest.TestCase):
    def test_embedded_map_does_not_inflate_probe_counts(self):
        frame = row()
        extra = copy.deepcopy(frame["slots"][0])
        extra["slot"] = "Map"
        extra["calls"].update(draws=5, events=3)
        frame["slots"].append(extra)
        report = compare_rows(iter([[], frame]), iter([[], frame]))
        self.assertEqual((report["draws"], report["events"]), (17, 5))
        self.assertEqual((report["probe_draws"], report["probe_events"]), (12, 2))

    def test_event_order_and_rng(self):
        a = row()
        b = copy.deepcopy(a)
        b["slots"][0]["calls"]["first_events"].reverse()
        b["slots"][0]["calls"]["event_order"] += 1
        self.assertEqual(difference(a, b)[:2], ("Mod", "event[0]"))
        b = copy.deepcopy(a)
        b["slots"][0]["rng"][3] += 1
        self.assertEqual(difference(a, b)[:2], ("Mod", "rng"))

    def test_first_frame_even_if_rolling_checksum_agrees(self):
        header = [{"slot": "Mod", "sha256": "a"}]
        a, b = row(), row()
        b["slots"][0]["pages"][1] += 1
        prev = dict(row(), frame=6)
        report = compare_rows(iter([header, prev, a]), iter([header, prev, b]))
        self.assertEqual(report["field"], "memory.page[1]")
        self.assertEqual(report["frame"], 7)
        self.assertEqual(report["frames"], 1)

    def test_matching_failure_is_not_success(self):
        a = row()
        a["slots"][0]["disabled"] = True
        self.assertEqual(compare_rows(iter([[], a]), iter([[], a]))["status"], "stopped")
        self.assertEqual(compare_rows(iter([[], row()]), iter([[]]))["status"], "incomplete")

    def test_missing_frame_invalid_even_when_both_sides_match(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sync.jsonl"
            header = {"format": 1, "modules": [{"slot": "Mod", "sha256": "a" * 64}]}
            path.write_text("\n".join(map(json.dumps, [header, row(), dict(row(), frame=9)])))
            with self.assertRaisesRegex(ValueError, "nonconsecutive"):
                compare(path, path)

    def test_module_and_shared_state(self):
        report = compare_rows(iter([["one"]]), iter([["two"]]))
        self.assertEqual(report["field"], "module_identity")
        a = row()
        b = copy.deepcopy(a)
        b["slots"][0]["calls"]["draws"] += 1
        self.assertEqual(difference(a,b)[:2], ("Mod","draws"))

    def test_other_simulation_state(self):
        self.assertEqual(difference(row(), dict(row(), before=1))[:2], ("match", "before"))
        self.assertEqual(difference(row(), dict(row(), digests=[55]))[:2], ("shared", "digests"))


if __name__ == "__main__":
    unittest.main()
