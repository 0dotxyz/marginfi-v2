import copy
import json
from pathlib import Path
import tempfile
import unittest

from prepare_program_idl import prepare_idl


class PrepareProgramIdlTests(unittest.TestCase):
    def test_only_metadata_name_changes_for_both_deployments(self):
        fixture = Path(__file__).resolve().parents[1] / "fuzz/crucible/idls/marginfi_program.json"
        for address in (
            "MFv2hWf31Z9kbCa1snEPYctwafyhdvnV7FZnsebVacA",
            "stag8sTKds2h4KzjUw3zKTsxbqvT4XKHdaR9X9E6Rct",
        ):
            with self.subTest(address=address), tempfile.TemporaryDirectory() as directory:
                original = json.loads(fixture.read_text())
                original["address"] = address
                expected = copy.deepcopy(original)
                expected["metadata"]["name"] = "project0"
                path = Path(directory) / "marginfi.json"
                path.write_text(json.dumps(original))
                prepare_idl(path)
                self.assertEqual(json.loads(path.read_text()), expected)
                first_run = path.read_bytes()
                prepare_idl(path)
                self.assertEqual(path.read_bytes(), first_run)

    def test_unrelated_and_invalid_idls_are_not_overwritten(self):
        for content in (
            '{"metadata": {"name": "mocks"}}',
            '{"metadata": null}',
            '{}',
            'invalid json',
        ):
            with self.subTest(content=content), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "input.json"
                path.write_text(content)
                with self.assertRaises(ValueError):
                    prepare_idl(path)
                self.assertEqual(path.read_text(), content)


if __name__ == "__main__":
    unittest.main()
