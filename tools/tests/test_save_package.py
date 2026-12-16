"""Check the save catalog Cargo distributes against the build script's inputs."""
from pathlib import Path
import subprocess
import tempfile
import unittest


class SavePackageTests(unittest.TestCase):
    def test_packaged_definitions_match_workspace(self):
        root = Path(__file__).resolve().parents[2]
        package = root / "crates" / "ws-saves"
        expected = {f.name for f in (package / "data").glob("*.json")}
        self.assertTrue(expected)
        with tempfile.TemporaryDirectory() as target:
            listing = subprocess.check_output(
                [
                    "cargo", "package", "--list", "--locked", "--offline",
                    "--allow-dirty", "--target-dir", target, "-p", "ws-saves",
                ],
                cwd=root,
                text=True,
            )
        actual = {
            path.name for path in map(Path, listing.splitlines())
            if path.parent == Path("data") and path.suffix == ".json"
        }
        self.assertEqual(expected, actual)
