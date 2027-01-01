"""Run the staging wrapper on temporary files with a local psql stand-in."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parent


class SeedWrapper(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name)
        for name in ("generate_seed.py", "cleanup.sql"):
            shutil.copyfile(SOURCE / name, root / name)
        script = (SOURCE / "run-seed.sh").read_text()
        self.assertEqual(script.count("/opt/xboard-rust/.env"), 2)
        (root / "run-seed.sh").write_text(script.replace("/opt/xboard-rust/.env", "./test.env"))
        (root / "test.env").write_text(
            'DATABASE_URL=ignored\nexport DATABASE_URL="postgresql://tester:fake%20value@[::1]:5433/testdb?sslmode=require"\n'
        )
        # Do not depend on the host's psql installation, config or hostname.
        for name, command in {
            "hostname": 'echo "staging"',
            "psql": """
[[ $PGSSLMODE == require && $PGPASSWORD == 'fake value' ]]
[[ "$*" == '-h ::1 -p 5433 -U tester -d testdb '* ]]
if [[ $9 == -tA ]]; then
  echo query >> calls
  echo "$SITE"
  exit "$QUERY_STATUS"
fi
[[ $9 == -v && ${10} == ON_ERROR_STOP=1 && ${11} == -f && -s ${12} ]]
echo "${12}" >> calls
exit "$WRITE_STATUS"
""",
        }.items():
            path = root / name
            path.write_text("#!/bin/bash\nset -eu\n" + command + "\n")
            path.chmod(0o700)

    def invoke(self, *args, **overrides):
        env = dict(PATH=f"{self.root}:{os.environ['PATH']}", SEED_CONFIRM="staging",
                   SITE="https://staging.example.org", QUERY_STATUS="0", WRITE_STATUS="0")
        result = subprocess.run(["bash", "run-seed.sh", *args], cwd=self.root,
                                env={**env, **overrides}, capture_output=True, text=True, timeout=15)
        self.assertNotIn("fake value", result.stdout + result.stderr)
        calls = self.root / "calls"
        return result.returncode, calls.read_text().splitlines() if calls.exists() else []

    def test_generate_then_clean(self):
        self.assertEqual(self.invoke(), (0, ["query", "seed.sql"]))
        self.assertEqual((self.root / "cleanup.sql").read_bytes(), (SOURCE / "cleanup.sql").read_bytes())
        self.assertEqual((self.root / "seed-credentials.txt").stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.invoke("clean"), (0, ["query", "seed.sql", "query", "cleanup.sql"]))

    def test_invalid_mode_and_missing_confirmation(self):
        self.assertEqual(self.invoke("bad"), (2, []))
        self.assertEqual(self.invoke(SEED_CONFIRM=""), (1, []))

    def test_configuration_failure_stops_before_database(self):
        (self.root / "test.env").unlink()
        self.assertEqual(self.invoke(), (1, []))

    def test_query_failure_stops_before_generation(self):
        self.assertEqual(self.invoke(QUERY_STATUS="3"), (1, ["query"]))
        self.assertFalse((self.root / "seed.sql").exists())

    def test_unexpected_site_stops_before_cleanup(self):
        self.assertEqual(self.invoke("clean", SITE="https://panel.example.org"), (1, ["query"]))

    def test_sql_error_is_reported(self):
        self.assertEqual(self.invoke("clean", WRITE_STATUS="3"), (3, ["query", "cleanup.sql"]))
        self.assertFalse((self.root / "seed.sql").exists())


if __name__ == "__main__":
    unittest.main()
