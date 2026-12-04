#!/usr/bin/env python3
"""Apply SQLx migrations through psql without one giant parse request.

SQLx sends each migration file as one query. The EnKo seed files are up to
143 MB, which makes PostgreSQL consume several GB while parsing. psql streams
individual statements; this runner records the original SQLx SHA-384 checksum
so the embedded ko-server migrator can verify and skip applied migrations.
"""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import tempfile
from pathlib import Path

LARGE_SQL = 8 * 1024 * 1024
GUARD_HEADER = re.compile(
    rb"\ADO \$\$\s*BEGIN\s*IF \(SELECT COUNT\(\*\) FROM ([a-z_][a-z0-9_]*)\) = 0 THEN\s*",
    re.IGNORECASE,
)
GUARD_FOOTER = re.compile(rb"\s*END IF;\s*END \$\$;\s*\Z", re.IGNORECASE)
LEADING_COMMENTS = re.compile(
    rb"\A(?:(?:[ \t]*--[^\r\n]*(?:\r?\n|$))|[ \t]*(?:\r?\n))+"
)


def parse_migration_name(path: Path) -> tuple[int, str]:
    match = re.fullmatch(r"(\d+)_([^.]+)\.sql", path.name)
    if not match:
        raise ValueError(f"invalid SQLx migration filename: {path.name}")
    return int(match.group(1)), match.group(2).replace("_", " ")


def sqlx_checksum(sql: bytes) -> bytes:
    return hashlib.sha384(sql).digest()


def split_bulk_inserts(sql: bytes, rows_per_statement: int = 25) -> bytes:
    """Split line-oriented multi-row INSERTs into smaller statements."""
    lines = sql.splitlines(keepends=True)
    output: list[bytes] = []
    index = 0
    while index < len(lines):
        line = lines[index]
        if not line.lstrip().upper().startswith(b"INSERT INTO ") or b";" in line:
            output.append(line)
            index += 1
            continue

        header: list[bytes] = []
        cursor = index
        found_values = False
        while cursor < len(lines):
            current = lines[cursor]
            header.append(current)
            cursor += 1
            if b"VALUES" in current.upper():
                found_values = True
                break
            if b";" in current:
                break

        rows: list[bytes] = []
        if found_values:
            while cursor < len(lines) and lines[cursor].lstrip().startswith(b"("):
                current = lines[cursor]
                rows.append(current)
                cursor += 1
                if current.rstrip().endswith(b";"):
                    break

        if not rows or not rows[-1].rstrip().endswith(b";"):
            output.append(line)
            index += 1
            continue

        for offset in range(0, len(rows), rows_per_statement):
            chunk = rows[offset : offset + rows_per_statement]
            output.extend(header)
            for row_index, row in enumerate(chunk):
                newline = b"\r\n" if row.endswith(b"\r\n") else b"\n"
                base = row.rstrip(b"\r\n").rstrip()
                if base.endswith((b",", b";")):
                    base = base[:-1]
                terminator = b";" if row_index == len(chunk) - 1 else b","
                output.append(base + terminator + newline)
        index = cursor

    return b"".join(output)


def prepare_sql(sql: bytes) -> tuple[bytes, str | None]:
    """Return psql-streamable SQL and an optional table-count guard."""
    if len(sql) <= LARGE_SQL:
        return sql, None

    comment_prefix = LEADING_COMMENTS.match(sql)
    body = sql[comment_prefix.end() :] if comment_prefix else sql
    stripped = body.lstrip()
    guard_table: str | None = None
    prepared = sql
    if stripped.upper().startswith(b"DO $$"):
        candidate = stripped
        header = GUARD_HEADER.match(candidate)
        if not header:
            raise ValueError("unrecognized large DO block; refusing unsafe migration rewrite")
        footer = GUARD_FOOTER.search(candidate, header.end())
        if not footer or footer.start() <= header.end():
            raise ValueError("unrecognized large DO block; refusing unsafe migration rewrite")
        guard_table = header.group(1).decode("ascii")
        prepared = candidate[header.end() : footer.start()].lstrip()

    return split_bulk_inserts(prepared), guard_table


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def render_migration(
    *,
    sql: bytes,
    version: int,
    description: str,
    checksum: bytes,
    execute_body: bool,
) -> bytes:
    body = sql if execute_body else b"-- guarded seed already present; body skipped\n"
    if body and not body.endswith(b"\n"):
        body += b"\n"
    metadata = (
        "\nINSERT INTO _sqlx_migrations "
        "(version, description, success, checksum, execution_time) VALUES ("
        f"{version}, {sql_literal(description)}, TRUE, "
        f"decode('{checksum.hex()}', 'hex'), 0);\n"
    ).encode("utf-8")
    return body + metadata


def psql_base() -> list[str]:
    return ["psql", "-X", "--set=ON_ERROR_STOP=1"]


def psql_query(sql: str) -> str:
    result = subprocess.run(
        psql_base() + ["-A", "-t", "-c", sql],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    return result.stdout.strip()


def validate_restartable_bulk(sql: bytes) -> None:
    comment_prefix = LEADING_COMMENTS.match(sql)
    body = sql[comment_prefix.end() :] if comment_prefix else sql
    first = body.lstrip().upper()
    if not (first.startswith(b"DELETE FROM ") or first.startswith(b"TRUNCATE TABLE ")):
        raise ValueError("large autocommit migration is not restart-safe")


def batch_transactions(sql: bytes, statements_per_tx: int = 500) -> bytes:
    """Autocommit the reset, then commit bounded statement batches."""
    output: list[bytes] = []
    reset_seen = False
    statements = 0
    transaction_open = False
    for line in sql.splitlines(keepends=True):
        output.append(line)
        if not line.rstrip().endswith(b";"):
            continue
        if not reset_seen:
            reset_seen = True
            output.append(b"BEGIN;\n")
            transaction_open = True
            continue
        statements += 1
        if statements >= statements_per_tx:
            output.append(b"COMMIT;\nBEGIN;\n")
            statements = 0
    if transaction_open:
        output.append(b"COMMIT;\n")
    return b"".join(output)


def run_migration(payload: bytes, *, transactional: bool) -> None:
    with tempfile.NamedTemporaryFile(prefix="enko-migration-", suffix=".sql") as handle:
        handle.write(payload)
        handle.flush()
        command = psql_base()
        if transactional:
            command.append("--single-transaction")
        command.extend(["--file", handle.name])
        subprocess.run(command, check=True)


def ensure_history_table() -> None:
    psql_query(
        """
CREATE TABLE IF NOT EXISTS _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
    success BOOLEAN NOT NULL,
    checksum BYTEA NOT NULL,
    execution_time BIGINT NOT NULL
)
"""
    )


def applied_migrations() -> dict[int, str]:
    output = psql_query(
        "SELECT version || E'\\t' || encode(checksum, 'hex') "
        "FROM _sqlx_migrations ORDER BY version"
    )
    rows: dict[int, str] = {}
    for line in output.splitlines():
        if not line:
            continue
        version, checksum = line.split("\t", 1)
        rows[int(version)] = checksum
    return rows


def main() -> None:
    migrations_dir = Path(os.environ.get("MIGRATIONS_DIR", "/migrations"))
    paths = sorted(migrations_dir.glob("*.sql"))
    if not paths:
        raise SystemExit(f"no migrations found in {migrations_dir}")

    ensure_history_table()
    applied = applied_migrations()

    for path in paths:
        version, description = parse_migration_name(path)
        original = path.read_bytes()
        checksum = sqlx_checksum(original)
        checksum_hex = checksum.hex()
        if version in applied:
            if applied[version] != checksum_hex:
                raise SystemExit(f"checksum mismatch for applied migration {version}")
            print(f"skip {version} {description}", flush=True)
            continue

        prepared, guard_table = prepare_sql(original)
        transactional = len(original) <= LARGE_SQL
        execute_body = True
        if guard_table and not transactional:
            if os.environ.get("ENKO_FRESH_DATABASE") != "1":
                raise SystemExit(
                    "ENKO_FRESH_DATABASE=1 is required for the restart-safe bulk seed"
                )
            prepared = f'TRUNCATE TABLE "{guard_table}";\n'.encode() + prepared
        elif guard_table:
            count = int(psql_query(f'SELECT COUNT(*) FROM "{guard_table}"'))
            execute_body = count == 0

        if not transactional:
            validate_restartable_bulk(prepared)
            prepared = batch_transactions(prepared)

        print(f"apply {version} {description}", flush=True)
        run_migration(
            render_migration(
                sql=prepared,
                version=version,
                description=description,
                checksum=checksum,
                execute_body=execute_body,
            ),
            transactional=transactional,
        )

    print(f"applied {len(paths)} migrations", flush=True)


if __name__ == "__main__":
    main()
