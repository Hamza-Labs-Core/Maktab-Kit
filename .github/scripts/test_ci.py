"""Guard CI cache writes and build profiles."""
import re
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def workflow(name):
    return (ROOT / f".github/workflows/{name}.yml").read_text(encoding="utf-8")


class WorkflowTests(unittest.TestCase):
    def test_dev_dependencies(self):
        profile = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["profile"]
        self.assertEqual(profile["dev"], {"package": {"*": {"opt-level": 2}}})

    def check_debug(self, header):
        for key in ("PROFILE_DEV_DEBUG", "PROFILE_TEST_DEBUG", "INCREMENTAL"):
            self.assertIn(f'CARGO_{key}: "0"', header)

    def check_cache(self, job):
        caches = [s for s in job.split("\n      - ") if "Swatinem/rust-cache@" in s]
        self.assertEqual(len(caches), 1)
        self.assertRegex(caches[0], r"rust-cache@[a-f0-9]{40}\b")
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' }}", caches[0])

    def test_release_flags_are_step_local(self):
        ci = workflow("ci")
        step = next(s for s in ci.split("\n      - ") if "Run maktab-setup tests in release mode" in s)
        for key, value in (("LTO", "false"), ("CODEGEN_UNITS", "16"), ("OPT_LEVEL", "2")):
            self.assertIn(f'CARGO_PROFILE_RELEASE_{key}: "{value}"', step)
        self.assertEqual(ci.count("CARGO_PROFILE_RELEASE_"), 3)

    def test_matrix(self):
        ci = workflow("ci")
        jobs = dict(re.findall(r"^  (sticks|checks|unchanged):\n(.*?)(?=^  [\w-]+:|\Z)", ci, re.M | re.S))
        for name in ("sticks", "checks", "unchanged"):
            self.check_cache(jobs[name])
            if name != "sticks":
                self.check_debug(jobs[name].split("    steps:")[0])
        gallery = set()
        for step in jobs["checks"].split("\n      - "):
            linux = "runner.os == 'Linux'" in step.split("run:")[0]
            binary = re.search(r"cargo run -p maktab-kit-gallery --bin (\w+)", step)
            if binary:
                self.assertTrue(linux, binary[1])
                gallery.add(binary[1])
            feature = re.search(r"run: cargo (?:test|clippy).* --features ([\w,]+)", step)
            if feature:
                self.assertEqual(linux, feature[1] in {"console", "shared", "caret", "recovery", "recovery,ooxml"})
            if "run: cargo test --no-fail-fast --workspace" in step or "run: cargo clippy --workspace" in step:
                self.assertFalse(linux)
        self.assertEqual(len(gallery), 9)
        loop = ci.split("for brand in bareed nosos jadawel wathaeq rosoom shara2e7; do")[1].split("done")[0]
        self.assertIn("--ignored --exact tests::screenshots", loop)
        self.assertIn("rendered_header_contrast_meets_wcag_aa_in_en_and_ar", loop)
        self.assertNotRegex(loop, r"--bin maktab-setup\s*\n")


if __name__ == "__main__":
    unittest.main()
