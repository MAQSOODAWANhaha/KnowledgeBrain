"""Authorize and route the tender bridge command envelope."""
import asyncio

from docreader.integrations.web import WebBridge, WebError, _uuid
from docreader.jobs.settings import Settings
from docreader.tender.status import AuthoringJobStatus, status_row


async def handle_command(payload, blob=b""):
    if not isinstance(payload, dict):
        raise WebError("INVALID_COMMAND", "请求必须为对象。")
    bridge = WebBridge(Settings.from_env())
    await bridge.setup()
    action = payload.get("action")
    try:
        project_id = await bridge.authorize(payload, write=action in {
            "document.put", "analysis.start", "analysis.confirm", "analysis.correct", "analysis.retry", "authoring.start", "authoring.resume", "authoring.pending.update", "outline.start", "outline.save", "docx.review.start"})
    except WebError as error:
        if error.code != "PROJECT_ENDED":
            raise
        from docreader.integrations.web_replay import replay_ended
        payload = {**payload, "project_id": _uuid(payload["project_id"]),
                   "owner_user_id": _uuid(payload["owner_user_id"])}
        if action == "document.put":
            return await bridge.put_document(payload, blob), b""
        return await replay_ended(bridge, payload), b""
    payload = {**payload, "project_id": project_id, "owner_user_id": _uuid(payload["owner_user_id"])}
    if action == "document.put":
        return await bridge.put_document(payload, blob), b""
    if action == "workbench":
        return await bridge.workbench(project_id, payload.get("execution_id"),
                                      defer_material_text=payload.get("defer_material_text") is True), b""
    if action in {"analysis.start", "analysis.status"}:
        if action == "analysis.start":
            return await bridge.start_analysis(payload), b""
        run = await bridge.latest_run(project_id)
        return {"analysis": await bridge.analysis_view(run, project_id) if run else None}, b""
    if action in {"analysis.review", "analysis.confirm", "analysis.correct"}:
        from docreader.integrations.web_analysis import analysis_review, confirm_analysis, correct_analysis
        operation = {"analysis.review": analysis_review, "analysis.confirm": confirm_analysis,
                     "analysis.correct": correct_analysis}[action]
        return await operation(bridge, payload), b""
    if action in {"analysis.recovery", "analysis.retry"}:
        from docreader.integrations.web_recovery import analysis_recovery, retry_analysis
        operation = analysis_recovery if action == "analysis.recovery" else retry_analysis
        return await operation(bridge, payload), b""
    if action == "authoring.start":
        return await bridge.start_authoring(payload), b""
    if action in {"docx.review.start", "docx.review.status"}:
        from docreader.integrations.web_saved_review import start_review, review_status
        if action == "docx.review.start":
            return await start_review(bridge, payload, blob), b""
        return await review_status(bridge, payload), b""
    if action == "outline.start":
        return await bridge.start_outline(payload), b""
    if action == "outline.save":
        return await bridge.save_outline(payload), b""
    if action == "outline.status":
        return await bridge.outline_view(project_id), b""
    if action == "outline.history":
        from docreader.integrations.web_outline import outline_history
        return await outline_history(bridge, project_id), b""
    if action == "outline.detail":
        from docreader.integrations.web_outline import outline_detail
        return await outline_detail(bridge, project_id, payload.get("revision_id")), b""
    if action in {"authoring.resume", "authoring.cancel"}:
        return await bridge.update_job(payload, cancel=action.endswith("cancel")), b""
    if action == "authoring.status":
        if payload.get("execution_id"):
            job = await bridge.job(project_id, payload["execution_id"])
        else:
            async with bridge.store.transaction() as conn:
                job = status_row(await (await conn.execute("SELECT * FROM tender_authoring_jobs WHERE project_id=%s "
                                               "AND COALESCE(payload->>'operation','document')='document' "
                                               "ORDER BY created_at DESC,execution_id DESC LIMIT 1", (project_id,))).fetchone(), AuthoringJobStatus)
        return {"authoring": await bridge.authoring_view(job) if job else None}, b""
    if action == "authoring.report":
        from docreader.tender.authoring_report import read_authoring_report

        await bridge.job(project_id, payload.get("execution_id"))  # project ownership
        execution = await bridge.authoring.get_execution(payload["execution_id"], missing_ok=True)
        dispositions = await bridge.authoring.list_gap_dispositions(payload["execution_id"]) if execution else ()
        return {"report": await read_authoring_report(bridge.artifacts, execution, gap_dispositions=dispositions) if execution else None}, b""
    if action == "authoring.pending.update":
        return await bridge.update_pending_item(payload), b""
    if action == "artifact.get":
        kind = payload.get("kind")
        if kind not in {"docx", "package"}:
            raise WebError("INVALID_ARTIFACT_KIND", "只能读取此任务的 Word 或交付包。")
        document = await bridge.result(project_id, payload.get("execution_id"))
        reference = document[f"{kind}_ref"]
        data = await asyncio.to_thread(bridge.artifacts.read_bytes, reference)
        return {"media_type": reference["media_type"], "sha256": reference["sha256"], "size": len(data)}, data
    if action in {"material.original", "material.text"}:
        document = await bridge.result(project_id, payload.get("execution_id"))
        basis = await asyncio.to_thread(bridge.artifacts.read_json, document["basis_ref"]) if document.get("basis_ref") else {}
        material = next((value for value in basis.get("materials", [])
                         if value["material_id"] == payload.get("material_id")), None)
        if material is None:
            raise WebError("MATERIAL_NOT_FOUND", "此编制成果中的资料不存在。", 404)
        if action == "material.text":
            return {"text": await bridge.material_text(material)}, b""
        reference = material.get("original_ref")
        if reference is None:
            locator = material.get("locator") or {}
            if (locator.get("kind") == "search_excerpt" and locator.get("source_sha256")
                    and locator.get("source_document_id") == locator.get("document_id")):
                return {"selected_original": {key: locator.get(key) for key in
                    ("product_id", "version_id", "document_id", "source_sha256")},
                    "file_name": locator.get("file_name") or material.get("title") or "资料原件"}, b""
            raise WebError("MATERIAL_ORIGINAL_UNAVAILABLE", "此资料没有可读取的原件。", 409)
        data = await asyncio.to_thread(bridge.artifacts.read_bytes, reference)
        name = material.get("locator", {}).get("file_name") or material.get("title") or "资料原件"
        return {"media_type": reference["media_type"], "sha256": reference["sha256"], "size": len(data), "file_name": name}, data
    if action in {"docx.outline", "docx_outline"}:
        from docreader.tender.word_navigation import read_docx_outline

        known = []
        if payload.get("execution_id"):
            document = await bridge.result(project_id, payload["execution_id"])
            known = (await asyncio.to_thread(bridge.artifacts.read_json, document["outline_ref"])).get("chapters", [])
        return await asyncio.to_thread(read_docx_outline, blob, known_chapters=known), b""
    raise WebError("UNKNOWN_COMMAND", "不支持的项目操作。")
