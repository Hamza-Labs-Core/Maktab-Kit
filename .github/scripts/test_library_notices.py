# SPDX-License-Identifier: MPL-2.0
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import library_notices as notices

LONG = "Permission is hereby granted, free of charge. " * 12


class Library(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.at = Path(temp.name)

    def package(self, name="lib", license="MIT", source="registry+x", files=(), **more):
        folder = self.at / name
        folder.mkdir(exist_ok=True)
        for file, text in dict(files).items():
            (folder / file).parent.mkdir(parents=True, exist_ok=True)
            (folder / file).write_text(text, encoding="utf-8")
        return {
            "name": name, "version": "1.0.0", "license": license, "source": source,
            "manifest_path": str(folder / "Cargo.toml"), "repository": f"https://x/{name}",
            "license_file": None, **more,
        }

    def write(self, *packages, by_hand=()):
        found = {(p["name"], p["version"]): p for p in packages}
        return notices.write("App", found, by_hand)

    def test_a_library_without_a_text_is_reported(self):
        for files in ({}, {"LICENSE": ""}, {"LICENSE": "../LICENSE"}, {"LICENSE": "MIT OR Apache-2.0"}):
            name = f"lib{len(files)}{len(str(files))}"
            out, missing = self.write(self.package(name, files=files))
            self.assertEqual(len(missing), 1, files)
            self.assertIn(f"{name} 1.0.0 (MIT)", missing[0])

    def test_a_text_for_tests_or_scripts_does_not_count(self):
        package = self.package(files={"tests/LICENSE": LONG, "scripts/COPYING": LONG})
        self.assertEqual(len(self.write(package)[1]), 1)

    def test_a_library_without_a_named_license_is_reported(self):
        self.assertEqual(len(self.write(self.package(license=None, files={"LICENSE": LONG}))[1]), 1)

    def test_with_a_choice_mit_is_taken_and_with_and_all_are(self):
        files = {"LICENSE-MIT": LONG + "mit", "LICENSE-APACHE": LONG + "apache", "NOTICE": "holder"}
        out, missing = self.write(self.package(license="MIT OR Apache-2.0", files=files))
        self.assertFalse(missing)
        self.assertIn(LONG + "mit", out)
        self.assertIn("holder", out)
        self.assertNotIn(LONG + "apache", out)
        out, _ = self.write(self.package(license="MIT AND Apache-2.0", files=files))
        self.assertIn(LONG + "apache", out)

    def test_code_inside_a_library_brings_its_license(self):
        files = {"LICENSE": LONG, "c-code/LICENSE": "C " + LONG, "x/LICENSES/BSD.txt": "BSD " + LONG}
        out, _ = self.write(self.package(files=files))
        self.assertIn("C " + LONG.strip(), out)
        self.assertIn("BSD " + LONG.strip(), out)

    def test_one_text_is_printed_once_for_all_its_libraries(self):
        out, _ = self.write(*(self.package(n, files={"LICENSE": LONG}) for n in ("a", "b")))
        self.assertEqual(out.count(LONG.strip()), 1)
        self.assertIn("Used by: a 1.0.0, b 1.0.0", out)

    def test_the_most_exact_text_by_hand_wins(self):
        by_hand = [
            {"crates": ["lib-*"], "files": ["lyon.txt"]},
            {"crates": ["lib-x"], "files": ["taffy.txt"]},
        ]
        out, missing = self.write(self.package("lib-x"), by_hand=by_hand)
        self.assertFalse(missing)
        self.assertIn("Visly", out)
        self.assertNotIn("Silva", out)

    def test_our_own_libraries_name_their_source(self):
        ours = "git+https://github.com/Hamza-Labs-Core/Nosos?rev=1#2"
        out, missing = self.write(
            self.package("nosos-text", "MPL-2.0", ours), self.package("app", "MPL-2.0", None)
        )
        self.assertFalse(missing)
        self.assertIn("nosos-text: https://github.com/Hamza-Labs-Core/Nosos\n", out)
        self.assertNotIn("app:", out)
        self.assertIn("Mozilla Public License Version 2.0", out)

    def test_every_text_by_hand_is_there_and_used(self):
        entries = json.loads((notices.HERE / "missing.json").read_text(encoding="utf-8"))
        used = {"rust.txt", "missing.json"}
        for entry in entries:
            self.assertTrue(entry["source"] and entry["crates"] and entry["files"])
            for file in entry["files"]:
                self.assertGreater(len(notices.read(notices.HERE / file)), 400, file)
                used.add(file)
        self.assertEqual({p.name for p in notices.HERE.iterdir()}, used)


if __name__ == "__main__":
    unittest.main()
