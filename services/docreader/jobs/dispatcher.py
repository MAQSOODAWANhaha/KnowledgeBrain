"""Database command claims remain recoverable when Redis publish or workers fail."""
import asyncio
import logging
import psycopg

from docreader.integrations.store import Store
from docreader.jobs.settings import Settings

logger = logging.getLogger(__name__)


async def dispatch_once(store, send, *, redeliver_seconds=60):
    commands = await store.claim_commands(redeliver_seconds=redeliver_seconds)
    published = 0
    for cmd in commands:
        try:
            await asyncio.to_thread(send, cmd["run_id"], cmd["command_id"], cmd["source_version"])
        except Exception as error:
            # Do not log arbitrary broker URLs/passwords contained in exception text.
            await store.publish_failed(cmd["command_id"], cmd["claim_token"], type(error).__name__, retryable=True)
            logger.warning("Command publish failed (%s) for command %s", type(error).__name__, cmd["command_id"])
        else:
            await store.mark_published(cmd["command_id"], cmd["claim_token"])
            published += 1
    return published


async def dispatch_forever():
    from docreader.jobs.tasks import tender_authoring, tender_command

    settings = Settings.from_env()
    store = Store(settings.dsn)
    delay = 2
    while True:
        try:
            await dispatch_once(store, tender_command.send, redeliver_seconds=settings.redeliver_seconds)
            await dispatch_authoring(store, tender_authoring.send, redeliver_seconds=settings.redeliver_seconds)
            delay = 2
        except (psycopg.OperationalError, psycopg.InterfaceError, ConnectionError, TimeoutError) as error:
            logger.warning("Dispatcher infrastructure unavailable (%s)", type(error).__name__)
            delay = min(delay * 2, 30)
        await asyncio.sleep(delay)


async def dispatch_authoring(store, send, *, redeliver_seconds=60):
    """Publish the claimed jobs outside the transaction."""
    async with store.transaction() as conn:
        if (await (await conn.execute("SELECT to_regclass('tender_authoring_jobs') AS name")).fetchone())["name"] is None:
            return 0
        jobs = await (await conn.execute(
            "WITH candidates AS ("
            " SELECT j.execution_id FROM tender_authoring_jobs j LEFT JOIN tender_authoring_executions e "
            " ON e.execution_id=j.execution_id WHERE (j.status='pending' OR (j.status='published' "
            " AND j.claim_until < clock_timestamp())) AND (e.execution_id IS NULL OR "
            " (e.status NOT IN ('succeeded','cancelled') AND (e.lease_until IS NULL OR e.lease_until < clock_timestamp()))) "
            " ORDER BY j.created_at,j.execution_id LIMIT 20 FOR UPDATE OF j SKIP LOCKED"
            ") UPDATE tender_authoring_jobs j SET status='published',claim_token=gen_random_uuid(), "
            "claim_until=clock_timestamp()+%s*interval '1 second' FROM candidates c "
            "WHERE j.execution_id=c.execution_id RETURNING j.execution_id,j.claim_token,j.created_at",
            (redeliver_seconds,),
        )).fetchall()
    published = 0
    for job in sorted(jobs, key=lambda job: (job["created_at"], job["execution_id"])):
        try:
            await asyncio.to_thread(send, job["execution_id"])
            published += 1
        except Exception as error:
            async with store.transaction() as conn:
                await conn.execute(
                    "UPDATE tender_authoring_jobs SET status='pending',claim_until=NULL,claim_token=NULL "
                    "WHERE execution_id=%s AND status='published' AND claim_token=%s",
                    (job["execution_id"], job["claim_token"]),
                )
            logger.warning("Authoring queue unavailable (%s)", type(error).__name__)
    return published


if __name__ == "__main__":
    asyncio.run(dispatch_forever())
