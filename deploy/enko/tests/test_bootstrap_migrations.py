import hashlib
import importlib.util
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "deploy/enko/scripts/bootstrap_migrations.py"


def load_module():
    spec = importlib.util.spec_from_file_location("bootstrap_migrations", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class BootstrapMigrationTests(unittest.TestCase):
    def test_parses_sqlx_filename(self):
        module = load_module()
        version, description = module.parse_migration_name(Path("20260226000004_seed_item_data.sql"))
        self.assertEqual(20260226000004, version)
        self.assertEqual("seed item data", description)

    def test_checksum_matches_sqlx_sha384(self):
        module = load_module()
        sql = b"CREATE TABLE demo(id bigint);\n"
        self.assertEqual(hashlib.sha384(sql).digest(), module.sqlx_checksum(sql))

    def test_unwraps_large_guarded_item_seed_for_streaming(self):
        module = load_module()
        sql = b"""-- exported seed data
-- rows: 2

DO $$
BEGIN
  IF (SELECT COUNT(*) FROM item) = 0 THEN
    INSERT INTO item VALUES (1);
    INSERT INTO item VALUES (2);
  END IF;
END $$;
"""
        module.LARGE_SQL = 1
        transformed, guard_table = module.prepare_sql(sql)
        self.assertEqual("item", guard_table)
        self.assertNotIn(b"DO $$", transformed)
        self.assertIn(b"INSERT INTO item VALUES (1);", transformed)
        self.assertIn(b"INSERT INTO item VALUES (2);", transformed)

    def test_splits_multiline_bulk_insert_into_small_statements(self):
        module = load_module()
        sql = b"""INSERT INTO item (id, name)
VALUES
(1, 'a'),
(2, 'b'),
(3, 'c'),
(4, 'd'),
(5, 'e');
"""
        transformed = module.split_bulk_inserts(sql, rows_per_statement=2)
        self.assertEqual(3, transformed.count(b"INSERT INTO item"))
        self.assertIn(b"(2, 'b');", transformed)
        self.assertIn(b"(4, 'd');", transformed)
        self.assertIn(b"(5, 'e');", transformed)

    def test_rejects_unrecognized_large_do_block(self):
        module = load_module()
        sql = b"DO $$ BEGIN PERFORM 1; END $$;" + b" " * (8 * 1024 * 1024)
        with self.assertRaisesRegex(ValueError, "large DO block"):
            module.prepare_sql(sql)

    def test_large_autocommit_requires_reset_statement(self):
        module = load_module()
        module.validate_restartable_bulk(b"-- full replacement\nDELETE FROM item;\nINSERT INTO item VALUES (1);\n")
        module.validate_restartable_bulk(b"TRUNCATE TABLE item;\nINSERT INTO item VALUES (1);\n")
        with self.assertRaisesRegex(ValueError, "restart-safe"):
            module.validate_restartable_bulk(b"INSERT INTO item VALUES (1);\n")

    def test_batches_large_migration_after_autocommitted_reset(self):
        module = load_module()
        sql = b"DELETE FROM item;\nINSERT INTO item VALUES (1);\nINSERT INTO item VALUES (2);\nINSERT INTO item VALUES (3);\n"
        batched = module.batch_transactions(sql, statements_per_tx=2)
        self.assertTrue(batched.startswith(b"DELETE FROM item;\nBEGIN;\n"))
        self.assertEqual(2, batched.count(b"BEGIN;"))
        self.assertEqual(2, batched.count(b"COMMIT;"))
        self.assertTrue(batched.endswith(b"COMMIT;\n"))

    def test_large_restartable_migration_uses_autocommit(self):
        module = load_module()
        with patch.object(module.subprocess, "run") as run:
            module.run_migration(b"DELETE FROM item;\n", transactional=False)
        command = run.call_args.args[0]
        self.assertNotIn("--single-transaction", command)

    def test_regular_migration_uses_single_transaction(self):
        module = load_module()
        with patch.object(module.subprocess, "run") as run:
            module.run_migration(b"CREATE TABLE demo(id bigint);\n", transactional=True)
        command = run.call_args.args[0]
        self.assertIn("--single-transaction", command)

    def test_appends_sqlx_metadata_inside_transaction_input(self):
        module = load_module()
        original = b"CREATE TABLE demo(id bigint);\n"
        rendered = module.render_migration(
            sql=original,
            version=20260101000000,
            description="create demo",
            checksum=hashlib.sha384(original).digest(),
            execute_body=True,
        )
        self.assertIn(original, rendered)
        self.assertIn(b"INSERT INTO _sqlx_migrations", rendered)
        self.assertIn(hashlib.sha384(original).hexdigest().encode(), rendered)
        self.assertIn(b"20260101000000", rendered)


if __name__ == "__main__":
    unittest.main()
