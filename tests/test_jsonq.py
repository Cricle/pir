"""Unit tests for jsonq.py."""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
JSONQ = REPO_ROOT / "jsonq.py"
sys.path.insert(0, str(REPO_ROOT))

import jsonq  # noqa: E402


SAMPLE = {
    "name": "widget",
    "count": 3,
    "enabled": True,
    "tags": ["alpha", "beta", "gamma"],
    "owner": {"login": "octocat", "profile": {"city": "Portland"}},
    "matrix": [[1, 2], [3, 4]],
    "empty": None,
}


class JsonqTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmpdir.cleanup)
        self.dirpath = Path(self.tmpdir.name)

    # helpers -----------------------------------------------------------

    def write_doc(self, name: str, payload=json.dumps(SAMPLE)) -> str:
        path = self.dirpath / name
        path.write_text(payload, encoding="utf-8")
        return str(path)

    def run_main(self, *args: str) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = jsonq.main(list(args))
        return code, out.getvalue(), err.getvalue()

    # tests -------------------------------------------------------------

    def test_nested_keys(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "owner.profile.city")
        self.assertEqual(code, 0, err)
        self.assertEqual(out.strip(), "Portland")
        self.assertEqual(err, "")

    def test_nested_keys_returns_scalar_types(self) -> None:
        fixture = self.write_doc("sample.json")
        for path, expected in (
            ("count", "3"),
            ("enabled", "true"),
            ("empty", "null"),
            ("tags", json.dumps(SAMPLE["tags"], indent=2)),
        ):
            code, out, err = self.run_main(fixture, path)
            self.assertEqual(code, 0, f"{path}: {err}")
            self.assertEqual(out.strip(), expected, path)

    def test_array_index(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "tags.1")
        self.assertEqual(code, 0, err)
        self.assertEqual(out.strip(), "beta")

    def test_nested_array_index(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "matrix.0.1")
        self.assertEqual(code, 0, err)
        self.assertEqual(out.strip(), "2")

    def test_array_index_out_of_range(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "tags.99")
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("out of range", err)

    def test_missing_path(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "owner.nope")
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("nope", err)
        self.assertIn("not found", err)

    def test_missing_top_level_key(self) -> None:
        fixture = self.write_doc("sample.json")
        code, out, err = self.run_main(fixture, "absent")
        self.assertEqual(code, 2)
        self.assertIn("absent", err)

    def test_missing_file(self) -> None:
        code, out, err = self.run_main(str(self.dirpath / "nope.json"), "a.b")
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("file not found", err)

    def test_invalid_json(self) -> None:
        fixture = self.write_doc("broken.json", '{"a": [1, 2,}')
        code, out, err = self.run_main(fixture, "a")
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("invalid JSON", err)

    def test_usage_error(self) -> None:
        code, out, err = self.run_main("only-one-arg")
        self.assertEqual(code, 2)
        self.assertIn("usage:", err)

    def test_cli_subprocess(self) -> None:
        fixture = self.write_doc("sample.json")
        proc = subprocess.run(
            [sys.executable, str(JSONQ), fixture, "owner.login"],
            capture_output=True,
            text=True,
            check=False,
            env={**os.environ, "PYTHONIOENCODING": "utf-8"},
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "octocat")

    def test_cli_subprocess_missing_path_exit_2(self) -> None:
        fixture = self.write_doc("sample.json")
        proc = subprocess.run(
            [sys.executable, str(JSONQ), fixture, "tags.7"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(proc.stdout, "")
        self.assertTrue(proc.stderr.strip())


if __name__ == "__main__":
    unittest.main()
