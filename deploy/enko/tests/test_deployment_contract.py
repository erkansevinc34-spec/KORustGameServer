from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[3]
DOCKERFILE = ROOT / "Dockerfile.enko"
COMPOSE = ROOT / "compose.enko.yml"
RUNTIME_COMPOSE = ROOT / "deploy/enko/compose.dokploy.runtime.yml"
DOCKERIGNORE = ROOT / "Dockerfile.enko.dockerignore"
MIGRATIONS = ROOT / "migrations"
PORTAL = ROOT / "deploy/enko/portal"
E2E_DOCKERFILE = ROOT / "deploy/enko/Dockerfile.e2e"
E2E_HARNESS = ROOT / "crates/ko-game/examples/e2e_moradon.rs"


class EnkoDeploymentContractTests(unittest.TestCase):
    def test_dockerfile_copies_root_migrations_and_runs_non_root(self):
        text = DOCKERFILE.read_text()
        self.assertIn("COPY --chown=koserver:koserver migrations/ ./migrations/", text)
        self.assertNotIn("crates/ko-db/migrations", text)
        self.assertIn("USER koserver", text)
        self.assertIn("HEALTHCHECK", text)
        self.assertIn('CMD ["./ko-server"]', text)

    def test_dockerfile_limits_rust_parallelism(self):
        text = DOCKERFILE.read_text()
        self.assertRegex(text, r"CARGO_BUILD_JOBS=(1|2)\b")
        self.assertIn("cargo build --locked --release -p ko-server", text)

    def test_compose_contains_postgres_and_persistent_volume(self):
        text = COMPOSE.read_text()
        self.assertRegex(text, r"(?m)^\s{2}postgres:\s*$")
        self.assertIn("postgres:16-alpine", text)
        self.assertIn("enko-postgres-data:/var/lib/postgresql/data", text)
        self.assertRegex(text, r"(?m)^volumes:\s*\n\s{2}enko-postgres-data:")
        self.assertIn("pg_isready", text)

    def test_streaming_migrator_gates_game_server(self):
        text = COMPOSE.read_text()
        self.assertIn("  migrate:", text)
        self.assertIn("condition: service_completed_successfully", text)
        self.assertIn("Dockerfile.enko-migrator", text)

    def test_compose_does_not_publish_game_ports_by_default(self):
        text = COMPOSE.read_text()
        self.assertNotRegex(text, r"(?m)^\s+ports:\s*$")
        self.assertNotIn("network_mode: host", text)
        self.assertIn("expose:", text)
        self.assertIn('"15001"', text)
        self.assertIn('"15100-15109"', text)

    def test_compose_uses_isolated_internal_network_and_resource_limits(self):
        text = COMPOSE.read_text()
        self.assertRegex(text, r"(?ms)^networks:\s*\n\s{2}enko-backend:\s*\n\s+internal:\s*true")
        self.assertNotIn("coolify", text.lower())
        self.assertIn("cpus:", text)
        self.assertIn("mem_limit:", text)

    def test_compose_requires_password_without_embedding_it(self):
        text = COMPOSE.read_text()
        self.assertIn("${POSTGRES_PASSWORD:?POSTGRES_PASSWORD is required}", text)
        self.assertNotRegex(text, r"(?i)(password|postgres_password):\s*(admin|postgres|password|1234)\b")
        self.assertNotIn("***", text)

    def test_dokploy_runtime_uses_immutable_local_images(self):
        text = RUNTIME_COMPOSE.read_text()
        self.assertIn("image: enko-korust:879b8c64", text)
        self.assertIn("image: enko-migrator:879b8c64", text)
        self.assertIn("image: enko-portal:d104589e", text)
        self.assertEqual(3, text.count("pull_policy: never"))
        self.assertNotRegex(text, r"(?m)^\s+ports:")

    def test_enko_migration_sets_game_version_2603(self):
        migration = MIGRATIONS / "20261129000001_enko_game_version_2603.sql"
        text = migration.read_text()
        self.assertIn("game_version = 2603", text)
        self.assertIn("WHERE server_no = 1", text)

    def test_portal_has_healthcheck_and_honest_api_fallback(self):
        dockerfile = (PORTAL / "Dockerfile").read_text()
        nginx = (PORTAL / "nginx.conf").read_text()
        self.assertIn("HEALTHCHECK", dockerfile)
        self.assertIn("location = /healthz", nginx)
        self.assertIn("return 503", nginx)
        self.assertNotIn("players\":999", nginx)

    def test_protocol_e2e_harness_covers_moradon_and_npcs_without_publishing_ports(self):
        dockerfile = E2E_DOCKERFILE.read_text()
        harness = E2E_HARNESS.read_text()
        self.assertIn("--example e2e_moradon", dockerfile)
        self.assertNotIn("EXPOSE", dockerfile)
        for marker in (
            "verify_login_server",
            "verify_game_server",
            "WizNewChar",
            "WizSelChar",
            "WizGamestart",
            "WizReqNpcIn",
            "zone != 21",
            "version != 2603",
        ):
            self.assertIn(marker, harness)

    def test_build_context_excludes_runtime_secrets_and_git(self):
        text = DOCKERIGNORE.read_text()
        for pattern in (".git", ".env", "*.pem", "*.key", "target"):
            self.assertIn(pattern, text)


if __name__ == "__main__":
    unittest.main()
