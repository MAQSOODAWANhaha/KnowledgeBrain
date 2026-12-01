"""Execute durable authoring jobs using the existing execution lease and receipts."""
import asyncio
import logging
from typing import Any

from psycopg.types.json import Jsonb

from docreader.integrations.web import WebBridge, _operation
from docreader.tender.status import AuthoringExecutionStatus, AuthoringJobStatus, status_row

logger = logging.getLogger(__name__)


async def execute_authoring_job(execution_id, settings):
    from docreader.llm.budget import RequestBudget
    from docreader.llm.config import ModelConfig
    from docreader.tender.document_execution import execute_document

    bridge = WebBridge(settings)
    await bridge.setup()
    async with bridge.store.transaction() as conn:
        job = status_row(await (await conn.execute("SELECT * FROM tender_authoring_jobs WHERE execution_id=%s",
                                       (execution_id,))).fetchone(), AuthoringJobStatus)
    if job is None or job["status"] in {AuthoringJobStatus.SUCCEEDED, AuthoringJobStatus.CANCELLED}:
        return
    try:
        await bridge.authorize({"project_id": str(job["project_id"]), "owner_user_id": job["payload"]["owner_user_id"]}, write=True)
        config = ModelConfig.from_env()
        active_config = config.for_outline() if _operation(job) == "outline" else config
        budget = RequestBudget(context_tokens=active_config.chat.context_tokens, model=active_config.chat.model,
                               tokenizer="o200k_base", tokenized_outline_assembly=True, tokenized_authoring=True,
                               reasoning_effort=active_config.chat.reasoning_effort)
        async def wait_for_cancellation():
            # Cancellation can arrive before execute_document creates its row.
            while True:
                current = await bridge.job(str(job["project_id"]), execution_id)
                if current["status"] == AuthoringJobStatus.CANCELLED:
                    execution = await bridge.authoring.get_execution(execution_id, missing_ok=True)
                    if execution is not None:
                        await bridge.authoring.cancel(execution_id)
                    return
                await asyncio.sleep(0.5)

        job_request: dict[str, Any] = job["payload"]["request"]
        request: dict[str, Any] = {key: job_request.get(key) for key in ("previous_execution_id", "review_request")}
        if _operation(job) == "outline":
            request["outline_only"] = True
            if 'requirement_chain_contract' in job_request:
                request['requirement_chain_contract'] = job_request['requirement_chain_contract']
        elif _operation(job) == 'document':
            from docreader.integrations.web_layout import build_web_layout
            request['layout_renderer'] = build_web_layout(execution_id=execution_id)
        if job["payload"].get("outline_ref") is not None:
            request["outline_ref"] = job["payload"]["outline_ref"]
        if job["payload"].get("authoring_input_ref") is not None:
            request["authoring_input_ref"] = job["payload"]["authoring_input_ref"]
        if job["payload"].get("knowledge_selections"):
            from docreader.integrations.web_knowledge import build_web_knowledge
            request["knowledge"] = build_web_knowledge(execution_id=execution_id,
                                                       selections=job["payload"]["knowledge_selections"])
        if _operation(job) == "saved_review":
            from docreader.tender.saved_word_review import execute_saved_review
            options = job["payload"]
            work = asyncio.create_task(execute_saved_review(bridge.store, bridge.artifacts, active_config, budget,
                execution_id=execution_id, snapshot=options["snapshot"], document_ref=options["document_ref"],
                saved_ref=options["saved_ref"], **options["request"]))
        else:
            work = asyncio.create_task(execute_document(bridge.store, bridge.artifacts, active_config, budget, execution_id=execution_id,
                **job["payload"]["identity"], **request, materials=job["payload"]["materials"]))
        cancellation = asyncio.create_task(wait_for_cancellation())
        try:
            done, _ = await asyncio.wait({work, cancellation}, return_when=asyncio.FIRST_COMPLETED)
            if cancellation in done:
                await cancellation
                return
            await work
        finally:
            for task in (work, cancellation):
                task.cancel()
            await asyncio.gather(work, cancellation, return_exceptions=True)
    except Exception as error:
        # A concurrent duplicate owns no lease and must not mark its sibling failed.
        execution = await bridge.authoring.get_execution(execution_id, missing_ok=True)
        if execution and execution["status"] == AuthoringExecutionStatus.RUNNING and execution["lease_live"]:
            return
        async with bridge.store.transaction() as conn:
            await conn.execute("UPDATE tender_authoring_jobs SET status='failed',error=%s,claim_until=NULL,claim_token=NULL,"
                               "updated_at=clock_timestamp() WHERE execution_id=%s AND status<>'cancelled'",
                               (Jsonb({"type": type(error).__name__}), execution_id))
        logger.warning("Authoring execution failed (%s)", type(error).__name__)
        return
    async with bridge.store.transaction() as conn:
        await conn.execute("UPDATE tender_authoring_jobs SET status='succeeded',error=NULL,claim_until=NULL,claim_token=NULL,"
                           "updated_at=clock_timestamp() WHERE execution_id=%s AND status<>'cancelled'", (execution_id,))
