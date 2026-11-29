# EnKo Dokploy deployment

This deployment targets the existing Dokploy project `TdTUL_nQ--nmOh0oxKYas` and the verified source commit `5ee5b737a42f87ccb951ac54ff5eaa4007820902`.

## Safety defaults

- PostgreSQL and the game server share only the internal `enko-backend` network.
- No game port is published on the host by default.
- PostgreSQL data uses the named volume `enko-postgres-data`.
- The application container is non-root, read-only, has all Linux capabilities dropped, and has CPU/RAM limits.
- `POSTGRES_PASSWORD` is required at runtime and must be URL-safe because the current server accepts a single `DATABASE_URL` value.
- The three large SQL migrations remain deployment artifacts outside Git commits; do not replace them with Git LFS pointer text.
- A one-shot migrator streams oversized seed files through `psql`, records their original SQLx SHA-384 checksums, and gates server startup. `ENKO_FRESH_DATABASE=1` is deliberately required before it can reset a partially imported fresh seed.

## Validation

```bash
python3 -m unittest discover -s deploy/enko/tests -p 'test_*.py'
POSTGRES_PASSWORD=test-only-url-safe-secret \
  docker compose -f compose.enko.yml config --quiet
```

## Controlled local start

Create an untracked `.env` from `.env.example` and generate a URL-safe secret. Do not commit it. Starting the stack applies all 238 migrations automatically before opening the game listeners.

```bash
docker compose --env-file deploy/enko/.env -f compose.enko.yml up -d --build
```

The initial deployment is internal-only. Publishing TCP `15001` and `15100-15109`, setting `GAME_SERVER_IP`, changing DNS, or connecting `enko.entegresis.com` requires a separate reviewed exposure plan.

## Version note

The repository describes v2603 client compatibility, while migration `20260315000002_game_version_2599.sql` intentionally sets the executable protocol version to `2599` for the referenced v2600 client and patch series. Do not overwrite this value until the exact EnKo client executable and `Server.ini` are tested together.

## Backup and rollback

Before any public exposure:

1. Create a PostgreSQL custom-format dump.
2. Archive and checksum the named volume.
3. Restore both into disposable resources.
4. Keep the previous image tag and Compose file available.
5. Roll back by stopping the new Compose project and restoring the verified dump/volume; no other Dokploy project is involved.
