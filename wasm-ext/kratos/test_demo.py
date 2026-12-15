"""Exercise the example generator without game files or a Rust toolchain."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from demo import HERE, merge_demo

EXAMPLE = (HERE / "example.ini").read_bytes()
BASE = b"; \x94\xe1\xdb\r\n[General] ; defaults\r\nKey=1\r\n[htnk]\r\nStrength=400"


class DemoTest(unittest.TestCase):
    def test_retains_other_keys_encoding_and_comments(self):
        for bom in (b"", b"\xef\xbb\xbf"):
            output = merge_demo(bom + BASE, EXAMPLE)
            self.assertTrue(output.startswith(bom + b"; \x94\xe1\xdb\r\n[General] ; defaults\r\n"))
            self.assertIn(b"KratosWasm=yes\r\nKey=1", output)
            self.assertIn(b"[htnk]\r\nAttachEffectTypes=OreoKDemo\r\nStrength=400", output)
            self.assertIn(b"[OreoKDemo]\r\nDuration=150", output)

    def test_incomplete_or_ambiguous_inputs(self):
        for data in (
            b"[General]\n", b"\xff\xfe\0", BASE + b"\n[General]\n", BASE + b"\n[Oreokdemo]\n",
            BASE + b"\nATTACHEFFECTTYPES=Other\n", merge_demo(BASE, EXAMPLE),
        ):
            with self.assertRaises(ValueError):
                merge_demo(data, EXAMPLE)

    def test_no_overwrite(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "rulesmd.ini"
            folder = Path(temp) / "Mods" / "KratosDemo"
            source.write_bytes(BASE)
            args = [sys.executable, "-B", HERE / "demo.py", source, folder]
            subprocess.run(args, check=True, capture_output=True)
            self.assertEqual(source.read_bytes(), BASE)
            self.assertIn(b"Name=KratosDemo", (folder / "mod.ini").read_bytes())
            created = folder / "rulesmd.ini"
            self.assertEqual(created.read_bytes(), merge_demo(BASE, EXAMPLE))
            created.write_bytes(b"existing mod")
            self.assertNotEqual(subprocess.run(args, capture_output=True).returncode, 0)
            self.assertEqual(created.read_bytes(), b"existing mod")


if __name__ == "__main__":
    unittest.main()
