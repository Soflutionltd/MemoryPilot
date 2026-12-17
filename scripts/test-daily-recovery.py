"""Exercise the daily policy without connecting to a vault or a cloud."""
import datetime
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("daily", Path(__file__).with_name("daily-recovery.py"))
daily = importlib.util.module_from_spec(spec)
spec.loader.exec_module(daily)


class BackupTests(unittest.TestCase):
    def test_refuse_wrong_vault_before_field_access(self):
        with patch.object(daily, "request"), patch.object(daily, "vault") as vault:
            vault.return_value = {"items": [{"account_id": "other"}]}
            with self.assertRaises(RuntimeError):
                daily.recovery_key(None, {"title": "test", "account_id": "expected"})
            self.assertEqual(vault.call_count, 1)

    def test_daily_versions_and_failed_verification(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            state = root / "state.json"
            (root / "reference.json").write_text("{}")
            old = root / "previous"
            old.mkdir()
            with (patch.multiple(daily, ROOT=root, CLOUD=root, STATE=state),
                  patch.object(daily, "signed"), patch.object(daily, "recovery_key"),
                  patch.object(daily.subprocess, "Popen"), patch.object(daily, "recover") as recover):
                recover.side_effect = [{"memories": 3}, {"memories": 2}]
                with self.assertRaises(RuntimeError):
                    daily.backup()
                self.assertFalse(state.exists())
                recover.side_effect = None
                recover.return_value = {"memories": 3}
                daily.backup()
                self.assertEqual(json.loads(state.read_text())["date"], datetime.date.today().isoformat())
                daily.backup()
                self.assertEqual(recover.call_count, 4)
                self.assertTrue(old.is_dir())


if __name__ == "__main__":
    unittest.main()
