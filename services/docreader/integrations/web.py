"""Authenticated project adapter over existing analysis and authoring receipts.

The Rust API owns login/project authorization and checks it before this RPC. This
adapter checks ownership again, accepts uploaded bytes rather than caller paths,
and only serves artifacts reached through the project's persisted execution.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
from uuid import UUID, uuid4

from psycopg.types.json import Jsonb

from docreader.integrations.artifacts import ArtifactStore
from docreader.integrations.authoring import read_authoring_input
from docreader.integrations.authoring_store import AuthoringStore
from docreader.integrations.store import Cancelled, Conflict, InvalidConfirmation, Store
from docreader.tender.authoring_pending import build_pending_queue, pending_queue_summary
from docreader.tender.status import (
    AuthoringExecutionStatus, AuthoringGapStatus, AuthoringJobStatus, ProjectStatus, RunStatus, status_row,
)

_INITIALIZED = set()


class WebError(ValueError):
    def __init__(self, code, message, status=400):
        super().__init__(message)
        self.code, self.status = code, status


def _digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                    separators=(",", ":"), allow_nan=False).encode()).hexdigest()


def _uuid(value):
    try:
        return str(UUID(value))
    except (ValueError, TypeError, AttributeError):
        raise WebError("INVALID_ID", "项目或用户标识不正确。") from None


def _request_key(payload):
    key = payload.get("request_key")
    if not isinstance(key, str) or not key.strip() or len(key) > 256:
        raise WebError("REQUEST_KEY_REQUIRED", "此操作需要有效的幂等请求标识。")
    return _digest({"project_id": payload["project_id"], "key": key})


def _identity(row):
    return {key: row[key] for key in ("run_id", "source_version", "domain_revision")}


def _operation(job):
    return job["payload"].get("operation", "document")


def _source_identities(documents):
    return sorted(_digest({key: document.get(key) for key in
                           ("document_id", "document_version", "role", "original_ref")})
                  for document in documents)


def _native_source_profile():
    from docreader.parser.source_contract import parser_version
    from docreader.tender.evidence.references import literal_source_profile
    from docreader.workflow.source_spec import source_spec

    return {"parser_version": parser_version(), "settings": source_spec(),
            "literal_source_profile": literal_source_profile()}


def _analysis_request(payload):
    if set(payload) - {"action", "project_id", "owner_user_id", "request_key"}:
        raise WebError("INVALID_ANALYSIS_OPTIONS", "开始分析仅接受当前项目资料，请移除不支持的请求字段。")


def _outline_request(payload):
    if 'unplaced_targets' in payload:
        raise WebError('INVALID_OUTLINE_OPTIONS', '未安排响应快照由服务端从原始来源保留，请仅提交章节编排。')
    if "expected_revision_id" not in payload:
        raise WebError("OUTLINE_BASE_REQUIRED", "保存大纲需要明确当前修订；首次保存请传空修订。")
    expected = _uuid(payload["expected_revision_id"]) if payload["expected_revision_id"] is not None else None
    source_revision = payload.get("source_revision_id")
    source_execution = payload.get("source_execution_id")
    if (source_revision is None) == (source_execution is None):
        raise WebError("OUTLINE_SOURCE_REQUIRED", "请选择一个已保存修订或已完成任务作为大纲来源。")
    source_revision = _uuid(source_revision) if source_revision is not None else None
    if source_execution is not None and (not isinstance(source_execution, str) or not source_execution.strip()):
        raise WebError("OUTLINE_SOURCE_REQUIRED", "大纲来源任务标识不正确。")
    return {"expected_revision_id": expected, "source_revision_id": source_revision,
            "source_execution_id": source_execution, "chapters": payload.get("chapters"),
            **({"evaluation_decisions": payload["evaluation_decisions"]} if "evaluation_decisions" in payload else {})}


def _authoring_request(payload, *, outline_only=False):
    from docreader.tender.schema import AuthoringReviewRequest
    from docreader.integrations.web_knowledge import normalize_knowledge_selections

    request = {"previous_execution_id": payload.get("previous_execution_id"),
               "review_request": payload.get("review_request")}
    chain = payload.get('requirement_chain_contract')
    if payload.get('directory_planning_contract') is not None or payload.get('reviewed_source_facts_ref') is not None:
        raise WebError('INVALID_OUTLINE_OPTIONS', '旧目录合同与旧原件复核事实已下线，请使用一条要求链生成大纲。')
    if chain is not None:
        from docreader.tender.item_placement import REQUIREMENT_CHAIN_CONTRACT

        if not outline_only or chain != REQUIREMENT_CHAIN_CONTRACT:
            raise WebError('INVALID_OUTLINE_OPTIONS', '一条要求链仅用于自动大纲。')
        request['requirement_chain_contract'] = chain
    try:
        selections = normalize_knowledge_selections(payload.get("knowledge_selections", []))
    except ValueError as error:
        raise WebError("INVALID_KNOWLEDGE_SELECTION", str(error)) from None
    if outline_only and selections:
        raise WebError("INVALID_OUTLINE_OPTIONS", "知识资产仅用于正文编制，请在生成正文时选择。")
    if selections:
        request["knowledge_selections"] = selections
    revision_id, outline_sha256 = payload.get("outline_revision_id"), payload.get("outline_sha256")
    if (revision_id is None) != (outline_sha256 is None) or outline_only and revision_id is not None:
        raise WebError("OUTLINE_REVISION_REQUIRED", "正文生成需要同时指定保存的大纲修订和校验值。")
    if revision_id is not None:
        request.update(outline_revision_id=_uuid(revision_id), outline_sha256=outline_sha256)
    if request["review_request"] is not None:
        request["review_request"] = AuthoringReviewRequest.model_validate(request["review_request"]).model_dump()
    return request


def _evidence_location(evidence, sources):
    """Readable source position for an evidence quote: 1-based physical page, else its heading path."""
    source = sources.get(evidence.get("range_id")) or {}
    page = next((locator["page_ordinal"] for locator in (source.get("physical_locator"), source.get("locator"))
                 if isinstance(locator, dict) and isinstance(locator.get("page_ordinal"), int)), None)
    return {**evidence, "page": None if page is None else page + 1, "heading_path": source.get("heading_path") or None}


class WebBridge:
    def __init__(self, settings):
        self.settings = settings
        self.store = Store(settings.dsn)
        self.authoring = AuthoringStore(settings.dsn)
        self.artifacts = ArtifactStore(settings.artifact_root)

    async def setup(self):
        if self.settings.dsn in _INITIALIZED:
            return
        async with self.store.transaction() as conn:
            if self.settings.dsn in _INITIALIZED:
                return
            await self.store.setup()
            await self.authoring.setup()
            await conn.execute("SELECT document_id FROM tender_document_sources LIMIT 0")
            await conn.execute("SELECT run_id FROM tender_project_analyses LIMIT 0")
            await conn.execute("SELECT execution_id FROM tender_authoring_jobs LIMIT 0")
            await conn.execute("SELECT revision_id FROM tender_outline_revisions LIMIT 0")
            await conn.execute("SELECT gap_id FROM tender_authoring_gap_dispositions LIMIT 0")
        _INITIALIZED.add(self.settings.dsn)

    async def authorize(self, payload, *, write=False):
        project_id, user_id = _uuid(payload.get("project_id")), _uuid(payload.get("owner_user_id"))
        async with self.store.transaction() as conn:
            row = status_row(await (await conn.execute(
                "SELECT id, status FROM tender_projects WHERE id = %s AND owner_user_id = %s",
                (project_id, user_id),
            )).fetchone(), ProjectStatus)
        if row is None:
            raise WebError("PROJECT_NOT_FOUND", "项目不存在或无权访问。", 404)
        if write and row["status"] != ProjectStatus.OPEN:
            raise WebError("PROJECT_ENDED", "项目已结束，仍可读取已有文件。", 409)
        return project_id

    async def lock_project(self, conn, payload):
        row = status_row(await (await conn.execute(
            "SELECT id,status FROM tender_projects WHERE id=%s AND owner_user_id=%s FOR UPDATE",
            (_uuid(payload.get("project_id")), _uuid(payload.get("owner_user_id"))),
        )).fetchone(), ProjectStatus)
        if row is None:
            raise WebError("PROJECT_NOT_FOUND", "项目不存在或无权访问。", 404)
        return row["status"] == ProjectStatus.OPEN

    async def documents(self, project_id):
        async with self.store.transaction() as conn:
            return await (await conn.execute(
                "SELECT d.id AS document_id, d.file_name, d.content_sha256, w.original_ref "
                "FROM tender_documents d LEFT JOIN tender_document_sources w "
                "ON d.id = w.document_id AND d.project_id = w.project_id "
                "WHERE d.project_id = %s ORDER BY w.created_at NULLS LAST, d.id",
                (project_id,),
            )).fetchall()

    async def put_document(self, payload, blob):
        document_id, project_id = _uuid(payload.get("document_id")), payload["project_id"]
        digest = hashlib.sha256(blob).hexdigest()
        async with self.store.transaction() as conn:
            project_open = await self.lock_project(conn, payload)
            row = await (await conn.execute(
                "SELECT file_name, media_type, content_sha256, byte_length FROM tender_documents "
                "WHERE id = %s AND project_id = %s", (document_id, project_id),
            )).fetchone()
            if row is None:
                raise WebError("DOCUMENT_NOT_FOUND", "文件尚未登记在本项目中。", 404)
            if not blob or digest != row["content_sha256"] or len(blob) != row["byte_length"]:
                raise WebError("DOCUMENT_IDENTITY_MISMATCH", "上传内容与已登记文件身份不一致。", 409)
            reference = {"sha256": digest, "relative_path": f"{digest[:2]}/{digest}",
                         "size": len(blob), "media_type": row["media_type"]}
            saved = await (await conn.execute("SELECT * FROM tender_document_sources WHERE document_id = %s",
                                              (document_id,))).fetchone()
            if saved is None:
                if not project_open:
                    raise WebError("PROJECT_ENDED", "项目已结束，仍可读取已有文件。", 409)
                reference = await asyncio.to_thread(self.artifacts.put_bytes, blob, row["media_type"])
                saved = await (await conn.execute(
                    "INSERT INTO tender_document_sources(document_id, project_id, original_ref) "
                    "VALUES (%s,%s,%s) RETURNING *",
                    (document_id, project_id, Jsonb(reference)),
                )).fetchone()
            assert saved is not None
            if str(saved["project_id"]) != project_id or saved["original_ref"] != reference:
                raise Conflict("document already identifies different project content")
        return {"document": {"document_id": document_id, "file_name": row["file_name"]}}

    async def manifest(self, project_id):
        from docreader.tender.evidence import register_manifest
        from docreader.tender.evidence.registration import issue

        documents = await self.documents(project_id)
        if not documents:
            raise WebError("TENDER_DOCUMENT_REQUIRED", "请先上传招标文件，再开始分析或编制。", 409)
        if not any(row["original_ref"] for row in documents):
            raise WebError("TENDER_SOURCE_HANDOFF_REQUIRED", "原件尚未就绪，请在项目资料中重试交接。", 409)
        entries = []
        for row in documents:
            document_id = str(row["document_id"])
            entry = {"document_id": document_id, "document_version": row["content_sha256"],
                     "file_name": row["file_name"]}
            if row["original_ref"]:
                entry["original_ref"] = row["original_ref"]
            else:
                entry["issues"] = [issue("tender_source_handoff_incomplete", document_id,
                                         "原件尚未交接，请在项目资料中重试交接。")]
            entries.append(entry)
        return await asyncio.to_thread(register_manifest, {"schema_version": 1, "documents": entries}, self.artifacts)

    async def latest_run(self, project_id, *, source_only=False):
        async with self.store.transaction() as conn:
            row = await (await conn.execute(
                "SELECT run_id FROM tender_project_analyses WHERE project_id = %s AND source_only = %s "
                "ORDER BY created_at DESC, run_id DESC LIMIT 1", (project_id, source_only),
            )).fetchone()
        return await self.store.get_run(row["run_id"]) if row else None

    async def start_analysis(self, payload):
        from docreader.workflow.persistence import initialize_checkpoints
        from docreader.integrations.web_replay import replay_ended

        _analysis_request(payload)
        reference = await asyncio.to_thread(self.artifacts.put_json, await self.manifest(payload["project_id"]))
        key = _request_key(payload)
        await initialize_checkpoints(self.settings.dsn)
        async with self.store.transaction() as conn:
            if not await self.lock_project(conn, payload):
                return await replay_ended(self, payload)
            row = await self.store.submit(reference, f"web-analysis:{key}", connection=conn)
            await conn.execute(
                "INSERT INTO tender_project_analyses(run_id,project_id,request_key) VALUES(%s,%s,%s) "
                "ON CONFLICT(project_id,request_key) DO NOTHING", (row["run_id"], payload["project_id"], key),
            )
        return {"analysis": await self.analysis_view(await self.store.get_run(row["run_id"]), payload["project_id"])}

    async def sources_current(self, run, registered, *, require_current_pdf=False):
        frozen = [entry for entry in run["artifacts"] if entry["stage"] == "freeze" and not entry["scope"]
                  and entry["source_version"] == run["source_version"] and entry["domain_revision"] == 0]
        if len(frozen) != 1:
            return False
        source = await asyncio.to_thread(self.artifacts.read_json, frozen[0]["artifact_ref"])
        if _source_identities(source["documents"]) != _source_identities(registered["documents"]):
            return False
        if require_current_pdf:
            from docreader.tender.evidence.references import literal_source_profile

            pdfs = [document for document in source["documents"] if document["file_name"].lower().endswith(".pdf")]
            if pdfs:
                profile = await asyncio.to_thread(literal_source_profile)
                for document in pdfs:
                    if not document.get("raw_ref"):
                        return False
                    raw = await asyncio.to_thread(self.artifacts.read_json, document["raw_ref"])
                    if (not raw.get("literal_source_ref")
                            or raw["source_contract"].get("literal_source_profile") != profile):
                        return False
        return True

    async def source_run(self, project_id, *, registered=None):
        """Initialize usable native sources without enqueueing an analysis call."""
        from docreader.tender.evidence import freeze_sources

        registered = registered if registered is not None else await self.manifest(project_id)
        manifest_ref = await asyncio.to_thread(self.artifacts.put_json, registered)
        profile = await asyncio.to_thread(_native_source_profile)
        source_input = {"manifest": manifest_ref, "native_source_profile": profile}
        key = "source-only:" + _digest(source_input)
        async with self.store.transaction() as conn:
            existing = await (await conn.execute(
                "SELECT run_id FROM tender_project_analyses WHERE project_id=%s AND request_key=%s", (project_id, key),
            )).fetchone()
        if existing:
            return await self.store.get_run(existing["run_id"])
        frozen_ref = await freeze_sources(registered, self.artifacts, ocr=None, plan=False)
        run_id = "web-source-" + _digest({"project_id": project_id, **source_input})
        async with self.store.transaction() as conn:
            await conn.execute("INSERT INTO tender_analysis_runs(run_id,request_key) VALUES(%s,%s) ON CONFLICT DO NOTHING",
                               (run_id, run_id))
            await conn.execute(
                "INSERT INTO tender_analysis_source_versions(run_id,source_version,request_key,manifest_ref) VALUES(%s,1,%s,%s) "
                "ON CONFLICT DO NOTHING", (run_id, run_id, Jsonb(manifest_ref)),
            )
            await conn.execute(
                "INSERT INTO tender_analysis_revisions(run_id,source_version,domain_revision,request_key) "
                "VALUES(%s,1,1,%s) ON CONFLICT DO NOTHING", (run_id, run_id),
            )
            await conn.execute(
                "INSERT INTO tender_analysis_artifacts(run_id,source_version,domain_revision,stage,artifact_ref,epoch,metadata) "
                "VALUES(%s,1,0,'freeze',%s,0,%s) ON CONFLICT DO NOTHING",
                (run_id, Jsonb(frozen_ref), Jsonb({"source_only": True, "model_requests": 0,
                                                 "native_source_profile": profile})),
            )
            await conn.execute(
                "INSERT INTO tender_project_analyses(run_id,project_id,request_key,source_only) VALUES(%s,%s,%s,true) "
                "ON CONFLICT DO NOTHING", (run_id, project_id, key),
            )
        return await self.store.get_run(run_id)

    async def materials(self, project_id):
        del project_id
        return []

    async def job(self, project_id, execution_id):
        async with self.store.transaction() as conn:
            row = status_row(await (await conn.execute(
                "SELECT * FROM tender_authoring_jobs WHERE project_id=%s AND execution_id=%s",
                (project_id, execution_id),
            )).fetchone(), AuthoringJobStatus)
        if row is None:
            raise WebError("EXECUTION_NOT_FOUND", "编制任务不存在或不属于此项目。", 404)
        return row

    async def outline_sources_current(self, project_id, outline, *, registered=None):
        reference = outline["authoring_input"].get("frozen_ref")
        if reference is None:
            return False
        frozen = await asyncio.to_thread(self.artifacts.read_json, reference)
        current = registered if registered is not None else await self.manifest(project_id)
        return _source_identities(frozen["documents"]) == _source_identities(current["documents"])

    async def newer_outline_analysis(self, project_id, pinned, registered):
        run = await self.latest_run(project_id)
        if run is None or run["status"] not in (RunStatus.WAITING_CONFIRMATION, RunStatus.ANALYSIS_READY):
            return None
        identity = _identity(run)
        if (identity["run_id"] == pinned["run_id"]
                and (identity["source_version"], identity["domain_revision"])
                <= (pinned["source_version"], pinned["domain_revision"])):
            return None
        try:
            if not await self.sources_current(run, registered, require_current_pdf=True):
                return None
            snapshot = await read_authoring_input(self.store, self.artifacts, **identity,
                                                  checklist_digest=run["checklist_digest"])
        except (Cancelled, InvalidConfirmation, OSError, ValueError):
            return None
        return identity if snapshot["checklist_digest"] and snapshot["verification_ref"] else None

    async def outline_revision(self, project_id, revision_id):
        async with self.store.transaction() as conn:
            row = await (await conn.execute("SELECT * FROM tender_outline_revisions "
                "WHERE project_id=%s AND revision_id=%s", (project_id, _uuid(revision_id)))).fetchone()
        if row is None:
            raise WebError("OUTLINE_REVISION_NOT_FOUND", "大纲修订不存在或不属于此项目。", 404)
        return row

    async def outline_draft(self, row):
        from docreader.tender.schema import AuthoringOutline

        outline = AuthoringOutline.model_validate(await asyncio.to_thread(self.artifacts.read_json, row["outline_ref"])).model_dump(exclude_unset=True)
        project_id = str(row["project_id"])
        pinned = outline["authoring_input"]
        registered = await self.manifest(project_id) if pinned.get("frozen_ref") else None
        current = await self.outline_sources_current(project_id, outline, registered=registered)
        return {"revision_id": str(row["revision_id"]), "revision": row["revision"],
                "parent_id": str(row["parent_id"]) if row["parent_id"] else None,
                "execution_id": row["execution_id"], "sha256": row["outline_ref"]["sha256"], "outline": outline,
                "sources_current": current,
                "newer_analysis_identity": await self.newer_outline_analysis(project_id, pinned, registered) if current else None}

    async def execution_outline(self, project_id, execution_id):
        from docreader.tender.schema import AuthoringOutline

        job = await self.job(project_id, execution_id)
        execution = await self.authoring.get_execution(job["execution_id"], missing_ok=True)
        if not execution or execution["status"] != AuthoringExecutionStatus.SUCCEEDED or not execution["result_ref"]:
            raise WebError("OUTLINE_NOT_READY", "此任务尚未保存完整大纲，请等待完成或恢复原任务。", 409)
        reference = execution["result_ref"]
        value = await asyncio.to_thread(self.artifacts.read_json, reference)
        if _operation(job) == "document":
            reference = value["outline_ref"]
            value = await asyncio.to_thread(self.artifacts.read_json, reference)
        outline = AuthoringOutline.model_validate(value).model_dump(exclude_unset=True)
        return reference, outline

    async def outline_view(self, project_id):
        from docreader.integrations.web_outline import project_context_sources

        async with self.store.transaction() as conn:
            head = await (await conn.execute("SELECT * FROM tender_outline_revisions WHERE project_id=%s "
                "ORDER BY revision DESC LIMIT 1", (project_id,))).fetchone()
        latest, completed, _ = await self.recent_jobs(project_id, "outline")
        if completed is None:
            _, completed, _ = await self.recent_jobs(project_id, "document")
        candidate = None
        if completed:
            reference, outline = await self.execution_outline(project_id, completed["execution_id"])
            candidate = {"execution_id": completed["execution_id"], "sha256": reference["sha256"], "outline": outline}
        draft = await self.outline_draft(head) if head else None
        source_outline = (
            draft["outline"]
            if draft and draft.get("sources_current", True)
            else (candidate["outline"] if candidate else (draft["outline"] if draft else None))
        )
        context_sources = (
            await asyncio.to_thread(project_context_sources, self.artifacts, source_outline)
            if source_outline is not None
            else None
        )
        return {
            "draft": draft,
            "candidate": candidate,
            "generation": await self.authoring_view(latest) if latest else None,
            "project_context_sources": context_sources,
        }

    async def save_outline(self, payload):
        from docreader.tender.outline_edit import apply_outline_edit
        from docreader.integrations.web_outline import response_catalog, _targets
        from docreader.integrations.web_replay import replay_ended

        request = _outline_request(payload)
        expected, source_revision, source_execution = (request[key] for key in
            ("expected_revision_id", "source_revision_id", "source_execution_id"))
        key, digest = _request_key(payload), _digest(request)
        async with self.store.transaction() as conn:
            if not await self.lock_project(conn, payload):
                return await replay_ended(self, payload)
            saved = await (await conn.execute("SELECT * FROM tender_outline_revisions WHERE project_id=%s AND request_key=%s",
                (payload["project_id"], key))).fetchone()
            if saved:
                if saved["request_digest"] != digest:
                    raise Conflict("request key already identifies a different outline edit")
            else:
                head = await (await conn.execute("SELECT * FROM tender_outline_revisions WHERE project_id=%s "
                    "ORDER BY revision DESC LIMIT 1", (payload["project_id"],))).fetchone()
                if (str(head["revision_id"]) if head else None) != expected:
                    raise WebError("OUTLINE_REVISION_CONFLICT", "大纲已被另一页面保存，请读取最新修订后合并当前修改。", 409)
                if source_revision is not None:
                    source = await self.outline_revision(payload["project_id"], source_revision)
                    base = await asyncio.to_thread(self.artifacts.read_json, source["outline_ref"])
                    source_execution = source["execution_id"]
                else:
                    _, base = await self.execution_outline(payload["project_id"], source_execution)
                    source = None
                catalog = await response_catalog(self, payload["project_id"], base,
                                                  revision=source, execution_id=source_execution)
                assigned = {target['target_id'] for target in _targets(base['chapters'])}
                unplaced = [target for target in catalog if target['target_id'] not in assigned]
                if unplaced or 'unplaced_targets' in base:
                    base = {**base, 'unplaced_targets': unplaced}
                outline = await asyncio.to_thread(apply_outline_edit, base, request["chapters"],
                                                  target_catalog=catalog, artifacts=self.artifacts,
                                                  evaluation_decisions=request.get("evaluation_decisions", ()))
                reference = await asyncio.to_thread(self.artifacts.put_json, outline)
                saved = await (await conn.execute("INSERT INTO tender_outline_revisions "
                    "(revision_id,project_id,revision,parent_id,execution_id,outline_ref,request_key,request_digest) "
                    "VALUES(%s,%s,%s,%s,%s,%s,%s,%s) RETURNING *", (str(uuid4()), payload["project_id"],
                    head["revision"] + 1 if head else 1, expected, source_execution, Jsonb(reference), key, digest))).fetchone()
        return {"draft": await self.outline_draft(saved)}

    async def start_outline(self, payload):
        if any(payload.get(key) is not None for key in ("review_request", "outline_revision_id", "outline_sha256")):
            raise WebError("INVALID_OUTLINE_OPTIONS", "生成大纲时请使用当前招标资料；正文修订选项仅用于正文生成。")
        return await self.start_authoring(payload, outline_only=True)

    async def start_authoring(self, payload, *, outline_only=False):
        from docreader.llm.config import ModelConfig
        from docreader.integrations.web_replay import replay_ended

        key = _request_key(payload)
        execution_id = ("web-outline-" if outline_only else "web-document-") + key
        result_key = "generation" if outline_only else "authoring"
        request = _authoring_request(payload, outline_only=outline_only)
        selections = request.get("knowledge_selections", [])
        revision_id, outline_sha256 = payload.get("outline_revision_id"), payload.get("outline_sha256")
        try:
            existing = await self.job(payload["project_id"], execution_id)
        except WebError as error:
            if error.code != "EXECUTION_NOT_FOUND":
                raise
        else:
            if existing["payload"]["request"] != request:
                raise Conflict("request key already identifies different authoring options")
            return {result_key: await self.authoring_view(existing)}
        ModelConfig.from_env()  # Admission only, never sends a model request.
        registered = await self.manifest(payload["project_id"])
        outline_ref = None
        if revision_id is not None:
            revision = await self.outline_revision(payload["project_id"], request["outline_revision_id"])
            if revision["outline_ref"]["sha256"] != outline_sha256:
                raise WebError("OUTLINE_IDENTITY_MISMATCH", "大纲修订与校验值不一致，请重新读取已保存的大纲。", 409)
            outline_ref = revision["outline_ref"]
            outline = await asyncio.to_thread(self.artifacts.read_json, outline_ref)
            if not await self.outline_sources_current(payload["project_id"], outline):
                raise WebError("SOURCE_CHANGED_REQUIRES_NEW_OUTLINE", "招标资料已更新，请重新生成并保存大纲后生成正文；原稿仍保留。", 409)
            identity = _identity(outline["authoring_input"])
            run = await self.store.get_run(identity["run_id"])
        else:
            run = await self.latest_run(payload["project_id"])
            if run is None or not await self.sources_current(
                    run, registered, require_current_pdf=request["previous_execution_id"] is None):
                run = await self.source_run(payload["project_id"], registered=registered)
            identity = _identity(run)
        if request["previous_execution_id"] is not None:
            previous = await self.job(payload["project_id"], request["previous_execution_id"])
            run = await self.store.get_run(previous["run_id"])
            if (_operation(previous) != ("outline" if outline_only else "document")
                    or (outline_only or outline_ref is not None) and run["run_id"] != identity["run_id"]):
                raise Conflict("authoring predecessor must match the operation and outline analysis run")
            if not await self.sources_current(run, registered):
                raise WebError("SOURCE_CHANGED_REQUIRES_NEW_DRAFT", "招标资料已更新，请生成新稿；旧执行仍可继续恢复。", 409)
            if outline_ref is None:
                identity = _identity(run)
            if request["review_request"] is not None:
                # Selection identities belong to this successful document, not
                # to a newly organized outline or the latest analysis revision.
                document = await self.result(payload["project_id"], previous["execution_id"])
                previous_outline = await asyncio.to_thread(self.artifacts.read_json, document["outline_ref"])
                from docreader.tender.authoring.pipeline import plan_writing_tasks
                targets = {target["target_id"] for task in plan_writing_tasks(previous_outline)
                           for target in task["targets"] if not target.get("manual_fill", False)}
                if set(request["review_request"]["target_ids"]) - targets:
                    raise WebError("REVIEW_TARGET_UNBOUND", "所选响应位置不属于该生成稿，或需要人工填写，请重新选择。", 409)
                if outline_ref is not None and outline_ref != document["outline_ref"]:
                    raise WebError("REVIEW_OUTLINE_CHANGED", "定向复核需沿用所选生成稿的大纲，请单独按新大纲生成正文。", 409)
                outline_ref = document["outline_ref"]
                identity = _identity(previous_outline["authoring_input"])
        data = {"identity": identity, "request": request, "operation": "outline" if outline_only else "document",
                "owner_user_id": payload["owner_user_id"],
                "materials": [] if outline_only else await self.materials(payload["project_id"])}
        if selections:
            data["knowledge_selections"] = selections
        if outline_ref is None:
            snapshot = await read_authoring_input(self.store, self.artifacts, **identity)
            if 'requirement_chain_contract' in request and not snapshot.get('frozen_ref'):
                raise WebError('INVALID_OUTLINE_OPTIONS', '指定大纲合同需要冻结来源，请先完成招标资料冻结。', 409)
            data["authoring_input_ref"] = await asyncio.to_thread(self.artifacts.put_json, snapshot)
        if outline_ref is not None:
            data["outline_ref"] = outline_ref
        async with self.store.transaction() as conn:
            if not await self.lock_project(conn, payload):
                return await replay_ended(self, payload)
            await conn.execute(
                "INSERT INTO tender_authoring_jobs(execution_id,project_id,run_id,payload) "
                "VALUES(%s,%s,%s,%s) ON CONFLICT DO NOTHING",
                (execution_id, payload["project_id"], run["run_id"], Jsonb(data)),
            )
        saved = await self.job(payload["project_id"], execution_id)
        if saved["payload"]["request"] != request:
            raise Conflict("request key already identifies different authoring options")
        return {result_key: await self.authoring_view(saved)}

    async def update_job(self, payload, *, cancel=False):
        from docreader.integrations.web_replay import replay_ended

        job = await self.job(payload["project_id"], payload.get("execution_id"))
        execution = await self.authoring.get_execution(job["execution_id"], missing_ok=True)
        if cancel:
            if execution is not None:
                await self.authoring.cancel(job["execution_id"])
                if execution["status"] == AuthoringExecutionStatus.SUCCEEDED:
                    return {"authoring": await self.authoring_view(job)}
            async with self.store.transaction() as conn:
                await conn.execute("UPDATE tender_authoring_jobs SET status='cancelled',claim_until=NULL,claim_token=NULL,updated_at=clock_timestamp() "
                                   "WHERE execution_id=%s AND status<>'succeeded'", (job["execution_id"],))
        else:
            key = _request_key(payload)
            async with self.store.transaction() as conn:
                if not await self.lock_project(conn, payload):
                    return await replay_ended(self, payload)
                current = status_row(await (await conn.execute("SELECT * FROM tender_authoring_jobs WHERE execution_id=%s FOR UPDATE",
                                                   (job["execution_id"],))).fetchone(), AuthoringJobStatus)
                assert current is not None
                if key not in current["resume_keys"]:
                    if current["status"] == AuthoringJobStatus.CANCELLED or execution and execution["cancel_requested"]:
                        raise Conflict("cancelled document execution cannot be resumed")
                    if current["status"] != AuthoringJobStatus.SUCCEEDED:
                        await conn.execute("UPDATE tender_authoring_jobs SET status='pending',claim_until=NULL,claim_token=NULL,error=NULL,"
                                           "resume_keys=%s,updated_at=clock_timestamp() WHERE execution_id=%s",
                                           (Jsonb([*current["resume_keys"], key]), job["execution_id"]))
        return {"authoring": await self.authoring_view(await self.job(payload["project_id"], job["execution_id"]))}

    async def analysis_view(self, run, project_id=None):
        from docreader.tender.authoring import _OutlineContext
        from docreader.integrations.web_progress import analysis_progress

        snapshot = await read_authoring_input(self.store, self.artifacts, **_identity(run))
        context = await asyncio.to_thread(_OutlineContext, self.artifacts, snapshot)
        verified = self.artifacts.read_json(snapshot["verification_ref"]) if snapshot["verification_ref"] else {}
        sources_current = None
        if project_id:
            submitted = await asyncio.to_thread(self.artifacts.read_json, run["manifest_ref"])
            current = await self.manifest(project_id)
            sources_current = _source_identities(submitted["documents"]) == _source_identities(current["documents"])
        plan_receipt = next((row for row in run["artifacts"] if row["stage"] == "pack-plan" and not row["scope"]
                             and row["domain_revision"] == run["domain_revision"]), None)
        pack_plan = (await asyncio.to_thread(self.artifacts.read_json, plan_receipt["artifact_ref"])
                     if plan_receipt else None)
        items = []
        for entry in context.payload["rules"]:
            item = entry.get("item", entry.get("effective_rule", {}))
            reference = context.rules[entry["rule_id"]]
            items.append({**item, "item_id": item.get("item_id", reference["item_ref"]["item_id"]),
                          "evidence": [_evidence_location(evidence, context.range_sources)
                                       for evidence in item.get("evidence", [])],
                          "rule_id": entry["rule_id"], "rule_ref": reference})
        return {**_identity(run), "status": run["status"], "confirmed": snapshot["confirmation_ref"] is not None,
                "sources_current": sources_current,
                "items": items, "rules": context.payload["rules"], "issues": context.payload["issues"],
                "summary": verified.get("summary", {}), "usage": _usage(run["usage"]),
                "rule_origin": context.rule_origin, "progress": analysis_progress(run, pack_plan)}

    async def authoring_view(self, job):
        from docreader.integrations.web_progress import authoring_progress

        job = status_row(job, AuthoringJobStatus)
        assert job is not None
        execution = await self.authoring.get_execution(job["execution_id"], missing_ok=True)
        status = execution["status"] if execution else job["status"]
        if (status == AuthoringExecutionStatus.FAILED
                and job["status"] in {AuthoringJobStatus.PENDING, AuthoringJobStatus.PUBLISHED}):
            status = job["status"]
        if job["status"] in {AuthoringJobStatus.FAILED, AuthoringJobStatus.CANCELLED} and status != AuthoringExecutionStatus.SUCCEEDED:
            status = job["status"]
        return {"execution_id": job["execution_id"], "status": status, "operation": _operation(job),
                "usage": _usage(execution["requests"]) if execution else None,
                "error": (execution.get("error") or job["error"] if execution else job["error"])
                         if status == AuthoringJobStatus.FAILED else None,
                "progress": authoring_progress(job, execution, status=status)}

    async def result(self, project_id, execution_id):
        job = await self.job(project_id, execution_id)
        if _operation(job) != "document":
            raise WebError("DOCUMENT_EXECUTION_REQUIRED", "大纲任务不提供 Word 或交付包，请从已保存大纲生成正文。", 409)
        execution = await self.authoring.completed_result(job["execution_id"])
        if execution is None:
            raise WebError("ARTIFACT_NOT_READY", "此任务尚无已保存的完整编制产物。", 409)
        return await asyncio.to_thread(self.artifacts.read_json, execution["result_ref"])

    async def recent_jobs(self, project_id, operation):
        async with self.store.transaction() as conn:
            row = await (await conn.execute(
                "WITH jobs AS (SELECT j.*, e.status AS execution_status, e.result_ref IS NOT NULL AS has_result "
                "FROM tender_authoring_jobs j LEFT JOIN tender_authoring_executions e USING (execution_id) "
                "WHERE j.project_id=%s AND COALESCE(j.payload->>'operation','document')=%s) "
                "SELECT (SELECT to_jsonb(j) FROM jobs j ORDER BY created_at DESC,execution_id DESC LIMIT 1) AS latest, "
                "(SELECT to_jsonb(j) FROM jobs j WHERE execution_status='succeeded' AND has_result "
                "ORDER BY created_at DESC,execution_id DESC LIMIT 1) AS completed, "
                "(SELECT to_jsonb(j) FROM jobs j WHERE status IN ('pending','published') "
                "AND COALESCE(execution_status,'pending') NOT IN ('cancelled','succeeded') "
                "ORDER BY created_at DESC,execution_id DESC LIMIT 1) AS active",
                (project_id, operation),
            )).fetchone()
        return row["latest"], row["completed"], row["active"]

    async def workbench(self, project_id, execution_id=None, *, defer_material_text=False):
        run = await self.latest_run(project_id)
        latest, completed, active = await self.recent_jobs(project_id, "document")
        view = await self.authoring_view(latest) if latest else None
        context_id = execution_id or (completed["execution_id"] if completed else None)
        value = {"analysis": await self.analysis_view(run, project_id) if run else None,
                 "authoring": view, "executions": [view] if view else [],
                 "context_execution_id": context_id,
                 "documents": [{"id": str(row["document_id"]), "document_id": str(row["document_id"]),
                                "status": "uploaded"}
                               for row in await self.documents(project_id) if row["original_ref"]],
                 "outline": None, "requirements": None, "units": [], "gaps": [], "pending_queue": [], "materials": [],
                 "coverage": {"state": "unknown", "pending": None, "unreviewed": None, "headline": "覆盖未知"},
                 "artifacts": {"docx_available": False, "package_available": False}}
        completed_id = completed["execution_id"] if completed else None
        completed_document = await self.result(project_id, completed_id) if completed_id else None
        if completed_document:
            word = completed_document.get("docx_ref")
            value["artifacts"] = {"execution_id": completed_id, "docx_available": bool(word),
                                  "package_available": bool(completed_document.get("package_ref"))}
            if word:
                value["generated_docx"] = {"execution_id": completed_id, "sha256": word["sha256"]}
        if context_id:
            document = completed_document if context_id == completed_id else await self.result(project_id, context_id)
            basis = self.artifacts.read_json(document["basis_ref"]) if document.get("basis_ref") else {}
            materials = []
            for material in basis.get("materials", []):
                if defer_material_text:
                    value_without_text = {key: value for key, value in material.items() if key not in {"text", "content_ref"}}
                    materials.append({**value_without_text, "text_available": bool(material.get("content_ref") or material.get("text"))})
                else:
                    materials.append({**material, "text": await self.material_text(material)})
            outline_data = self.artifacts.read_json(document["outline_ref"])
            execution = await self.authoring.completed_result(context_id)
            dispositions = await self.authoring.list_gap_dispositions(context_id)
            created_at = execution["updated_at"] if execution else None
            value.update(outline=outline_data,
                         requirements=self.artifacts.read_json(document["requirements_ref"]) if document.get("requirements_ref") else None,
                         units=[self.artifacts.read_json(ref) for ref in document["unit_refs"]], gaps=document["gaps"],
                         pending_queue=build_pending_queue(outline_data, document["gaps"], dispositions, created_at=created_at),
                         materials=materials)
            from docreader.tender.authoring_coverage import coverage_headline
            stored_coverage = None
            if document.get("coverage_ref"):
                try:
                    stored_coverage = self.artifacts.read_json(document["coverage_ref"])
                except (OSError, ValueError):
                    stored_coverage = None
            value["coverage"] = coverage_headline(stored_coverage, value["outline"])
        else:
            execution = await self.authoring.get_execution(active["execution_id"], missing_ok=True) if active else None
            outlines = [receipt for receipt in execution["receipts"] if receipt["stage"] == "document-outline"
                        and not receipt["scope"]] if execution else []
            if len(outlines) == 1:
                value["outline"] = await asyncio.to_thread(self.artifacts.read_json, outlines[0]["artifact_ref"])
        return value

    async def material_text(self, material):
        if material.get("content_ref"):
            data = await asyncio.to_thread(self.artifacts.read_bytes, material["content_ref"])
            return data.decode("utf-8")
        return material.get("text", "")

    async def update_pending_item(self, payload):
        execution_id = payload.get("execution_id")
        gap_id = payload.get("gap_id")
        if not isinstance(execution_id, str) or not execution_id.strip() or not isinstance(gap_id, str) or not gap_id.strip():
            raise WebError("INVALID_PENDING_ITEM", "请指定要处置的编制执行与待核项。", 400)
        try:
            status = AuthoringGapStatus(payload.get("status"))
        except ValueError:
            raise WebError("INVALID_PENDING_STATUS", "不支持的待核处置状态。", 400) from None
        raw_note = payload.get("note", "")
        if not isinstance(raw_note, str):
            raise WebError("INVALID_PENDING_NOTE", "处置备注必须为文本。", 400)
        note = raw_note.strip()
        if len(note) > 500:
            raise WebError("INVALID_PENDING_NOTE", "处置备注不能超过 500 字。", 400)

        document = await self.result(payload["project_id"], execution_id)
        outline = await asyncio.to_thread(self.artifacts.read_json, document["outline_ref"])
        execution = await self.authoring.get_execution(execution_id, missing_ok=True)
        created_at = (execution.get("updated_at") or execution.get("created_at")) if execution else None
        existing_queue = build_pending_queue(outline, document["gaps"], created_at=created_at)
        if not any(item["gap_id"] == gap_id for item in existing_queue):
            raise WebError("PENDING_ITEM_NOT_FOUND", "此编制成果中不存在该待核事项。", 404)

        async with self.store.transaction() as conn:
            if not await self.lock_project(conn, payload):
                raise WebError("PROJECT_ENDED", "项目已结束，仍可读取已有文件。", 409)
            if status == AuthoringGapStatus.PENDING:
                await conn.execute(
                    "INSERT INTO tender_authoring_gap_dispositions "
                    "(execution_id, project_id, gap_id, status, note, updated_by_user_id, first_handled_at, handled_at) "
                    "VALUES (%s, %s, %s, %s, %s, %s, NULL, NULL) "
                    "ON CONFLICT (execution_id, gap_id) DO UPDATE SET "
                    "status = EXCLUDED.status, note = EXCLUDED.note, updated_by_user_id = EXCLUDED.updated_by_user_id, "
                    "first_handled_at = NULL, handled_at = NULL, updated_at = clock_timestamp()",
                    (execution_id, payload["project_id"], gap_id, status.value, note, payload["owner_user_id"]),
                )
            else:
                await conn.execute(
                    "INSERT INTO tender_authoring_gap_dispositions "
                    "(execution_id, project_id, gap_id, status, note, updated_by_user_id, first_handled_at, handled_at) "
                    "VALUES (%s, %s, %s, %s, %s, %s, clock_timestamp(), clock_timestamp()) "
                    "ON CONFLICT (execution_id, gap_id) DO UPDATE SET "
                    "status = EXCLUDED.status, note = EXCLUDED.note, updated_by_user_id = EXCLUDED.updated_by_user_id, "
                    "first_handled_at = COALESCE(tender_authoring_gap_dispositions.first_handled_at, clock_timestamp()), "
                    "handled_at = clock_timestamp(), updated_at = clock_timestamp()",
                    (execution_id, payload["project_id"], gap_id, status.value, note, payload["owner_user_id"]),
                )

        dispositions = await self.authoring.list_gap_dispositions(execution_id)
        queue = build_pending_queue(outline, document["gaps"], dispositions, created_at=created_at)
        updated_item = next(item for item in queue if item["gap_id"] == gap_id)
        summary = pending_queue_summary(document["gaps"], dispositions, created_at=created_at)
        return {"item": updated_item, "summary": summary}


def _usage(requests):
    # The existing accounting keeps absent supplier usage distinct from zero.
    from docreader.tender.document_execution import _usage as summarize

    return summarize([{**row, "metadata": {**row["metadata"], "logical_request_digest":
        row["metadata"].get("logical_request_digest", row["metadata"].get("request_digest", row["request_id"]))}}
        for row in requests])
