"""Explicit isolated-test initialization from the production SQL baseline."""
import re
from typing import Any, cast
from pathlib import Path

import psycopg

_TENDER_BASELINE = Path(__file__).resolve().parents[3] / "migrations" / "20261028000003_tender.sql"


def _section(source: str, name: str) -> str:
    return source.split(f"-- BEGIN {name}\n", 1)[1].split(f"-- END {name}", 1)[0]


def _gap_dispositions(source: str, *, web: bool) -> str:
    """Isolated schemas have no platform users table; without the web section no projects or jobs either."""
    statement = _section(source, "gap_dispositions")
    statement = statement.replace(" REFERENCES platform_users(id)", "")
    if not web:
        statement = statement.replace(" REFERENCES tender_projects(id)", "")
        statement = re.sub(r",\s*CONSTRAINT tender_authoring_gap_dispositions_job_fk[^;]*?"
                           r"REFERENCES tender_authoring_jobs\(execution_id, project_id\)", "", statement)
    return statement


async def initialize_schema(dsn, sections=("analysis", "authoring")):
    source = _TENDER_BASELINE.read_text()
    async with await psycopg.AsyncConnection.connect(dsn) as conn:
        for section in sections:
            await conn.execute(cast(Any, _section(source, section)))
        if "web" in sections:
            exists = await (await conn.execute("SELECT to_regclass('tender_authoring_gap_dispositions')")).fetchone()
            if exists is not None and exists[0] is None:
                await conn.execute(cast(Any, _gap_dispositions(source, web=True)))


async def initialize_gap_dispositions(dsn):
    """For runtimes without the web section whose authoring reports still read gap dispositions."""
    async with await psycopg.AsyncConnection.connect(dsn) as conn:
        await conn.execute(cast(Any, _gap_dispositions(_TENDER_BASELINE.read_text(), web=False)))
