use super::*;

#[derive(Serialize)]
pub(super) struct DocView {
    id: Uuid,
    product_version_id: Uuid,
    title: String,
    file_name: String,
    object_ref: String,
    parse_status: ParseStatus,
    enable_status: knowledge::EnableStatus,
    index_ready: bool,
    pending_subtasks_count: i32,
    error_message: String,
    description: String,
}

impl DocView {
    fn from(d: &Document) -> Self {
        Self {
            id: d.id,
            product_version_id: d.product_version_id,
            title: d.title.clone(),
            file_name: d.file_name.clone(),
            object_ref: d.object_ref.clone(),
            parse_status: d.parse_status,
            enable_status: d.enable_status,
            index_ready: d.index_ready,
            pending_subtasks_count: d.pending_subtasks_count,
            error_message: d.error_message.clone(),
            description: d.description.clone(),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct DocListQ {
    parse_status: Option<ParseStatus>,
    tag: Option<Uuid>,
    keyword: Option<String>,
}

pub(super) async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    Query(q): Query<DocListQ>,
) -> Result<Json<Vec<DocView>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let vid = resolve_vid(&pool, id, &version_id).await?;
    let keyword = q
        .keyword
        .as_deref()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty());
    let rows = knowledge::list_documents_in_version(&pool, vid, q.parse_status, keyword, q.tag)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    let out = rows.iter().map(DocView::from).collect();
    Ok(Json(out))
}

pub(super) struct PreparedIngest<'a> {
    title: String,
    file_name: String,
    bytes: &'a [u8],
    tag_ids: &'a [Uuid],
    overrides: Option<knowledge::ProcessOverrides>,
    doc_type: &'a str,
    passages: Vec<String>,
}

#[cfg(test)]
static INGEST_INSERT_BARRIER: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Barrier>>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(super) async fn wait_for_ingest_insert_barrier() {
    let barrier = INGEST_INSERT_BARRIER
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .expect("ingest insert barrier lock")
        .clone();
    if let Some(barrier) = barrier {
        barrier.wait().await;
    }
}

pub(super) struct IngestReplayIdentity {
    product_version_id: Uuid,
    title: String,
    file_name: String,
    file_size: i64,
    file_hash: String,
    object_ref: String,
    doc_type: String,
    source_passages: Vec<String>,
    process_overrides: Option<knowledge::ProcessOverrides>,
    tag_ids: Vec<Uuid>,
}

fn normalized_tag_ids(tag_ids: &[Uuid]) -> Vec<Uuid> {
    let mut normalized = tag_ids.to_vec();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
}

pub(super) async fn load_exact_pending_duplicate(
    pool: &sqlx::PgPool,
    document_id: Uuid,
    expected: &IngestReplayIdentity,
) -> Result<Document, ApiErr> {
    let document = knowledge::load_document(pool, document_id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| fail(StatusCode::CONFLICT, "CONFLICT", "duplicate winner missing"))?;
    let tag_ids = knowledge::document_tag_ids(pool, document.id)
        .await
        .map_err(pg_err)?;
    if document.parse_status != ParseStatus::Pending
        || document.product_version_id != expected.product_version_id
        || document.title != expected.title
        || document.file_name != expected.file_name
        || document.file_size != expected.file_size
        || document.file_hash != expected.file_hash
        || document.object_ref != expected.object_ref
        || document.doc_type != expected.doc_type
        || document.source_passages != expected.source_passages
        || document.process_overrides != expected.process_overrides
        || tag_ids != expected.tag_ids
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "CONFLICT",
            format!("duplicate file {}", document.id),
        ));
    }
    Ok(document)
}

pub(super) async fn enqueue_ingest_document(doc: &Document) -> Result<(), ApiErr> {
    if doc.doc_type == "manual" {
        require_enqueued(
            platform::enqueue_manual_process(doc.id, doc.product_version_id, doc.attempt).await,
            "manual document processing",
        )?;
    } else if doc.doc_type == "passage" {
        require_enqueued(
            platform::enqueue_document_process_with(
                doc.id,
                doc.product_version_id,
                doc.attempt,
                doc.source_passages.clone(),
            )
            .await,
            "passage processing",
        )?;
    } else {
        if doc.file_name.ends_with(".csv")
            || doc.file_name.ends_with(".xlsx")
            || doc.file_name.ends_with(".xls")
        {
            require_enqueued(
                platform::enqueue_datatable(doc.id, doc.attempt).await,
                "datatable processing",
            )?;
        }
        require_enqueued(
            platform::enqueue_document_process(doc.id, doc.product_version_id, doc.attempt).await,
            "document processing",
        )?;
    }
    Ok(())
}

pub(super) async fn ingest_prepared(
    actor: &Actor,
    product_id: Uuid,
    version_id: &str,
    input: PreparedIngest<'_>,
) -> Result<Document, ApiErr> {
    let PreparedIngest {
        title,
        file_name,
        bytes,
        tag_ids,
        overrides,
        doc_type,
        passages,
    } = input;
    if is_video(&file_name) {
        return Err(validation("video is not allowed"));
    }
    if !is_valid_file_type(&file_name) {
        return Err(validation("file type not allowed"));
    }
    if bytes.len() > platform::max_file_bytes() {
        return Err(validation("file too large"));
    }
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, product_id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, actor).await?;
    let vid = resolve_vid(&pool, product_id, version_id).await?;
    let version = knowledge::load_version(&pool, vid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("version"))?;
    write_active_status(version.status)?;
    if knowledge::is_frozen_default_library(&pool, product_id)
        .await
        .map_err(pg_err)?
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "CONFLICT",
            "product-line default library is frozen; upload to company workspace",
        ));
    }
    let eff = knowledge::resolve_process_config(&version, overrides.as_ref());
    if is_image_type(&file_name) && (!eff.enable_multimodel || !platform::vlm_configured()) {
        return Err(validation("image requires VLM configuration"));
    }
    if is_audio_type(&file_name) && !eff.asr_enabled {
        return Err(validation("audio requires ASR configuration"));
    }
    let hash = platform::sha256_hex(bytes);
    let expected = IngestReplayIdentity {
        product_version_id: vid,
        title: title.clone(),
        file_name: file_name.clone(),
        file_size: bytes.len() as i64,
        file_hash: hash.clone(),
        object_ref: platform::object_ref(&hash),
        doc_type: if doc_type.is_empty() {
            "file".into()
        } else {
            doc_type.into()
        },
        source_passages: passages.clone(),
        process_overrides: overrides.clone().filter(|value| !value.is_empty()),
        tag_ids: normalized_tag_ids(tag_ids),
    };
    if let Some(existing) =
        knowledge::find_duplicate_document(&pool, vid, &file_name, bytes.len() as i64, &hash)
            .await
            .map_err(pg_err)?
    {
        let existing_document = load_exact_pending_duplicate(&pool, existing, &expected).await?;
        enqueue_ingest_document(&existing_document).await?;
        return Ok(existing_document);
    }
    if !knowledge::tags_belong_to_workspace(&pool, p.workspace_id, tag_ids)
        .await
        .map_err(pg_err)?
    {
        return Err(validation("unknown tag"));
    }
    let (hash, key) = knowledge::put_bytes(bytes)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", e.to_string()))?;
    let mut doc = Document::new(vid, title, file_name.clone(), bytes.len() as i64, hash, key);
    doc.process_overrides = overrides.filter(|o| !o.is_empty());
    if !doc_type.is_empty() {
        doc.doc_type = doc_type.to_string();
    }
    if !passages.is_empty() {
        doc.source_passages = passages.clone();
    }
    let persisted = persist_ingest_row(&pool, &doc, tag_ids, &expected).await?;
    enqueue_ingest_document(&persisted).await?;
    Ok(persisted)
}

pub(super) async fn persist_ingest_row(
    pool: &sqlx::PgPool,
    doc: &Document,
    tag_ids: &[Uuid],
    expected: &IngestReplayIdentity,
) -> Result<Document, ApiErr> {
    let version_in_pg = knowledge::version_exists(pool, doc.product_version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", e.to_string()))?;
    if !version_in_pg {
        return Err(not_found("version"));
    }
    if let Some(existing) = knowledge::find_duplicate_document(
        pool,
        doc.product_version_id,
        &doc.file_name,
        doc.file_size,
        &doc.file_hash,
    )
    .await
    .map_err(pg_err)?
        && existing != doc.id
    {
        return load_exact_pending_duplicate(pool, existing, expected).await;
    }
    #[cfg(test)]
    wait_for_ingest_insert_barrier().await;
    if let Err(e) = knowledge::insert_ingest_document(
        pool,
        knowledge::NewIngestDocument {
            document: knowledge::NewDocument {
                id: doc.id,
                product_version_id: doc.product_version_id,
                title: &doc.title,
                file_name: &doc.file_name,
                file_size: doc.file_size,
                file_hash: &doc.file_hash,
                object_ref: &doc.object_ref,
            },
            doc_type: &doc.doc_type,
            source_passages: &doc.source_passages,
            process_overrides: doc.process_overrides.as_ref(),
            tag_ids,
        },
    )
    .await
    {
        if knowledge::is_unique_violation(&e) {
            let existing = knowledge::find_duplicate_document(
                pool,
                doc.product_version_id,
                &doc.file_name,
                doc.file_size,
                &doc.file_hash,
            )
            .await
            .map_err(pg_err)?
            .ok_or_else(|| {
                fail(
                    StatusCode::CONFLICT,
                    "CONFLICT",
                    "unique insert winner does not match the upload scope",
                )
            })?;
            return load_exact_pending_duplicate(pool, existing, expected).await;
        }
        return Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            e.to_string(),
        ));
    }
    knowledge::open_attempt(pool, doc.id, doc.attempt)
        .await
        .map_err(pg_err)?;
    Ok(doc.clone())
}

pub(super) async fn ingest_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<DocView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let mut file_name = String::from("upload.txt");
    let mut bytes = Vec::new();
    let mut tag_ids = Vec::new();
    let mut overrides = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| validation(&e.to_string()))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "content" {
            if let Some(fnm) = field.file_name().map(|x| x.to_string()) {
                file_name = fnm;
            }
            bytes = field
                .bytes()
                .await
                .map_err(|e| validation(&e.to_string()))?
                .to_vec();
        } else if name == "file_name" {
            file_name = field.text().await.map_err(|e| validation(&e.to_string()))?;
        } else if name == "tag_ids" {
            let t = field.text().await.map_err(|e| validation(&e.to_string()))?;
            if let Ok(v) = serde_json::from_str::<Vec<Uuid>>(&t) {
                tag_ids = v;
            }
        } else if name == "process_config" {
            let t = field.text().await.map_err(|e| validation(&e.to_string()))?;
            overrides = serde_json::from_str::<knowledge::ProcessOverrides>(&t).ok();
        }
    }
    if bytes.is_empty() {
        return Err(validation("empty file"));
    }
    let title = file_name.clone();
    let doc = ingest_prepared(
        &actor,
        id,
        &version_id,
        PreparedIngest {
            title,
            file_name,
            bytes: &bytes,
            tag_ids: &tag_ids,
            overrides,
            doc_type: "file",
            passages: Vec::new(),
        },
    )
    .await?;
    Ok((ingest_status(&doc), Json(DocView::from(&doc))))
}

#[derive(Deserialize)]
pub(super) struct UrlIn {
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

pub(super) async fn ingest_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    Json(body): Json<UrlIn>,
) -> Result<(StatusCode, Json<DocView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    if platform::url_blocked(&body.url) {
        return Err(validation("url failed SSRF check"));
    }
    let name = body.title.unwrap_or_else(|| "remote.md".into());
    let bytes = format!("url:{}", body.url).into_bytes();
    let doc = ingest_prepared(
        &actor,
        id,
        &version_id,
        PreparedIngest {
            title: name.clone(),
            file_name: name,
            bytes: &bytes,
            tag_ids: &[],
            overrides: body.process_config,
            doc_type: "url",
            passages: Vec::new(),
        },
    )
    .await?;
    Ok((ingest_status(&doc), Json(DocView::from(&doc))))
}

fn ingest_status(doc: &Document) -> StatusCode {
    if doc.parse_status == ParseStatus::Failed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    }
}

#[derive(Deserialize)]
pub(super) struct PassageIn {
    title: String,
    passages: Vec<String>,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

pub(super) async fn ingest_passage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    Json(body): Json<PassageIn>,
) -> Result<(StatusCode, Json<DocView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let joined = body.passages.join("\n");
    let file_name = format!("{}.txt", body.title);
    let doc = ingest_prepared(
        &actor,
        id,
        &version_id,
        PreparedIngest {
            title: body.title,
            file_name,
            bytes: joined.as_bytes(),
            tag_ids: &body.tag_ids,
            overrides: body.process_config,
            doc_type: "passage",
            passages: body.passages,
        },
    )
    .await?;
    Ok((ingest_status(&doc), Json(DocView::from(&doc))))
}

#[derive(Deserialize)]
pub(super) struct ManualIn {
    title: String,
    content: String,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

pub(super) async fn ingest_manual(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    Json(body): Json<ManualIn>,
) -> Result<(StatusCode, Json<DocView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    if body.content.trim().is_empty() {
        return Err(validation("content required"));
    }
    let file_name = if body.title.to_ascii_lowercase().ends_with(".md") {
        body.title.clone()
    } else {
        format!("{}.md", body.title)
    };
    let doc = ingest_prepared(
        &actor,
        id,
        &version_id,
        PreparedIngest {
            title: body.title,
            file_name,
            bytes: body.content.as_bytes(),
            tag_ids: &body.tag_ids,
            overrides: body.process_config,
            doc_type: "manual",
            passages: Vec::new(),
        },
    )
    .await?;
    Ok((ingest_status(&doc), Json(DocView::from(&doc))))
}

pub(super) async fn get_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<DocView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let d = knowledge::load_document(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    Ok(Json(DocView::from(&d)))
}

pub(super) async fn document_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let meta = knowledge::load_document(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    let mut chunks = Vec::new();
    let mut markdown = String::new();
    let mut content_issue = None;
    if let Some(generation) = meta.published_generation {
        chunks = knowledge::document_chunks_at(&pool, id, Some(generation))
            .await
            .map_err(pg_err)?;
        let key = format!("{}.{id}.{generation}.md", meta.file_hash);
        match tokio::task::spawn_blocking(move || platform::read_blob(&key))
            .await
            .map_err(pg_err)?
        {
            Ok(bytes) => markdown = String::from_utf8(bytes).map_err(pg_err)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                content_issue = Some("published_markdown_unavailable");
            }
            Err(error) => return Err(pg_err(error)),
        }
    }
    Ok(Json(json!({
        "id": meta.id,
        "title": meta.title,
        "file_name": meta.file_name,
        "object_ref": meta.object_ref,
        "file_hash": meta.file_hash,
        "parse_status": meta.parse_status,
        "index_ready": meta.index_ready,
        "error_message": meta.error_message,
        "description": meta.description,
        "attempt": meta.attempt, "published_generation": meta.published_generation,
        "content_issue":content_issue, "markdown": markdown,
        "chunks": chunks.iter().map(|c| json!({
            "id": c.id,
            "chunk_type": c.chunk_type,
            "content": c.content,
            "context_header": c.context_header,
            "start_at": c.start_at,
            "end_at": c.end_at,
            "generated_questions": c.generated_questions,
        })).collect::<Vec<_>>(),
    })))
}

pub(super) async fn delete_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let d = knowledge::load_document(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    let _ = d;
    knowledge::set_parse_status(&pool, id, knowledge::ParseStatus::Deleting, "")
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    require_enqueued(platform::enqueue_list_delete(id).await, "document deletion")?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, Default)]
pub(super) struct ReparseIn {
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

pub(super) async fn reparse_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<ReparseIn>>,
) -> Result<Json<DocView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let mut doc = knowledge::load_document(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    let v = knowledge::load_version(&pool, doc.product_version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("version"))?;
    if v.status != VersionStatus::Active {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_ACTIVE",
            "version is not active",
        ));
    }
    if let Some(o) = body.as_ref().and_then(|b| b.process_config.clone()) {
        doc.process_overrides = Some(o).filter(|x| !x.is_empty());
        if let Some(o) = &doc.process_overrides {
            knowledge::set_process_overrides(&pool, id, o)
                .await
                .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
        }
    }
    let attempt = knowledge::mark_reparse_queued(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    doc.attempt = attempt;
    doc.parse_status = ParseStatus::Pending;
    doc.enable_status = knowledge::EnableStatus::Disabled;
    require_enqueued(
        platform::enqueue_list_reparse(id, attempt).await,
        "document reparse",
    )?;
    Ok(Json(DocView::from(&doc)))
}

pub(super) async fn cancel_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<DocView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let mut doc = knowledge::load_document(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    knowledge::set_parse_status(&pool, id, knowledge::ParseStatus::Cancelled, "")
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    doc.parse_status = ParseStatus::Cancelled;
    Ok(Json(DocView::from(&doc)))
}

#[derive(Deserialize)]
pub(super) struct TimelineQuery {
    attempt: Option<i32>,
}

pub(super) async fn timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TimelineQuery>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let d = knowledge::load_document(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    let parse_status = d.parse_status;
    let err_msg = d.error_message.clone();
    let mut latest = knowledge::latest_span_attempt(&pool, id)
        .await
        .map_err(pg_err)?;
    if latest <= 0 {
        latest = d.attempt;
    }
    let attempt = q.attempt.filter(|n| *n > 0).unwrap_or(latest);
    let rows: Vec<_> = knowledge::list_spans_attempt(&pool, id, attempt)
        .await
        .map_err(pg_err)?
        .into_iter()
        .map(|r| r.into_span())
        .collect();
    let (trace, current_stage, last_fail) =
        knowledge::obs::build_trace(attempt, parse_status, &rows);
    let last_error = last_fail
        .map(|f| {
            json!({
                "stage": f.name,
                "code": if f.error_message.is_empty() { "FAILED" } else { "STAGE_FAILED" },
                "message": f.error_message,
            })
        })
        .or_else(|| {
            if parse_status == ParseStatus::Failed && !err_msg.is_empty() {
                Some(json!({
                    "stage": knowledge::obs::ROOT_NAME,
                    "code": "PARSE_FAILED",
                    "message": err_msg,
                }))
            } else {
                None
            }
        });
    Ok(Json(json!({
        "document_id": id,
        "attempt": attempt,
        "latest_attempt": latest,
        "parse_status": parse_status,
        "current_stage": current_stage,
        "trace": trace,
        "last_error": last_error,
    })))
}

#[cfg(test)]
mod required_enqueue_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct QueueTestContext(Arc<AtomicUsize>);

    struct QueueTestWorker(Arc<AtomicUsize>);

    impl oxana::FromContext<QueueTestContext> for QueueTestWorker {
        fn from_context(context: &QueueTestContext) -> Self {
            Self(context.0.clone())
        }
    }

    #[async_trait]
    impl oxana::Worker<platform::DocumentProcessJob> for QueueTestWorker {
        type Error = std::io::Error;

        async fn process(
            &self,
            _job: platform::DocumentProcessJob,
            _context: &oxana::JobContext,
        ) -> Result<(), Self::Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn isolated_test_database_url() -> Option<String> {
        let url = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL").ok()?;
        if !url.contains("127.0.0.1:25433/knowledgebrain_test_") {
            panic!("API destructive test requires 127.0.0.1:25433/knowledgebrain_test_*");
        }
        Some(url)
    }

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-support/postgres.rs"
    ));

    async fn reset_test_schema(pool: &sqlx::PgPool) {
        reset_isolated_schema(pool)
            .await
            .expect("reset isolated test schema");
        platform::migrate_database(pool).await.unwrap();
    }

    #[derive(Clone)]
    struct MultipartUploadFixture {
        uri: String,
        content_type: String,
        body: Vec<u8>,
    }

    impl MultipartUploadFixture {
        fn request(&self) -> axum::http::Request<axum::body::Body> {
            axum::http::Request::builder()
                .method("POST")
                .uri(&self.uri)
                .header("x-api-key", "router-acceptance-key")
                .header(axum::http::header::CONTENT_TYPE, &self.content_type)
                .body(axum::body::Body::from(self.body.clone()))
                .unwrap()
        }
    }

    fn multipart_upload_fixture(
        product_id: Uuid,
        version_id: Uuid,
        file_name: &str,
        bytes: &[u8],
    ) -> MultipartUploadFixture {
        let boundary = format!("kb-upload-{}", Uuid::new_v4());
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(b"Content-Type: text/plain\r\n\r\n");
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        MultipartUploadFixture {
            uri: format!("/api/v1/products/{product_id}/versions/{version_id}/documents/file"),
            content_type: format!("multipart/form-data; boundary={boundary}"),
            body,
        }
    }

    async fn response_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn drain_one_document_job() {
        let processed = Arc::new(AtomicUsize::new(0));
        let storage = platform::oxana_connect().unwrap();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let runtime = storage
            .runtime(QueueTestContext(processed.clone()))
            .queue_with_concurrency::<platform::DefaultQueue>(1)
            .worker::<QueueTestWorker, platform::DocumentProcessJob>()
            .shutdown_on(async move {
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        break;
                    }
                }
                Ok(())
            })
            .shutdown_timeout(std::time::Duration::from_secs(5))
            .run();
        let runtime = tokio::spawn(runtime);
        for _ in 0..100 {
            if processed.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        stop_tx.send(true).unwrap();
        runtime.await.unwrap().unwrap();
        assert_eq!(processed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn router_upload_race_and_real_redis_outage_replay_one_identity() {
        use tower::ServiceExt;

        let Some(database_url) = isolated_test_database_url() else {
            eprintln!("skip: KNOWLEDGEBRAIN_TEST_DATABASE_URL is not configured");
            return;
        };
        let Some(live_redis_url) = std::env::var("KNOWLEDGEBRAIN_TEST_REDIS_URL").ok() else {
            eprintln!("skip: isolated Redis acceptance environment is not configured");
            return;
        };
        if !live_redis_url.contains("127.0.0.1:26379") {
            panic!("API queue acceptance requires isolated Redis on 127.0.0.1:26379");
        }
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect(&database_url)
            .await
            .unwrap();
        reset_test_schema(&pool).await;
        unsafe {
            std::env::set_var("DATABASE_URL", &database_url);
            std::env::set_var("REDIS_URL", &live_redis_url);
        }
        let owner = Uuid::new_v4();
        knowledge::insert_user(&pool, owner, &format!("{owner}@example.test"), None)
            .await
            .unwrap();
        let seeded = knowledge::create_workspace_with_library(&pool, owner, "API race", "api-race")
            .await
            .unwrap();
        sqlx::query("UPDATE knowledge_workspaces SET kind='company' WHERE id=$1")
            .bind(seeded.workspace_id)
            .execute(&pool)
            .await
            .unwrap();
        let router = build(AppState {
            jwt_secret: "router-acceptance-secret".into(),
            bootstrap_key: "router-acceptance-key".into(),
        });

        *INGEST_INSERT_BARRIER
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = Some(Arc::new(tokio::sync::Barrier::new(2)));
        let concurrent_upload = multipart_upload_fixture(
            seeded.library_id,
            seeded.library_version_id,
            "same.txt",
            b"same immutable upload",
        );
        let first_request = concurrent_upload.request();
        let second_request = concurrent_upload.request();
        let (first_response, second_response) = tokio::join!(
            router.clone().oneshot(first_request),
            router.clone().oneshot(second_request),
        );
        *INGEST_INSERT_BARRIER.get().unwrap().lock().unwrap() = None;
        let first_response = first_response.unwrap();
        let second_response = second_response.unwrap();
        let first_status = first_response.status();
        let second_status = second_response.status();
        let first_json = response_json(first_response).await;
        let second_json = response_json(second_response).await;
        assert_eq!(first_status, StatusCode::CREATED, "{first_json}");
        assert_eq!(second_status, StatusCode::CREATED, "{second_json}");
        assert_eq!(first_json["id"], second_json["id"]);
        let race_document_id = Uuid::parse_str(first_json["id"].as_str().unwrap()).unwrap();
        let race_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_documents WHERE product_version_id=$1
               AND file_name='same.txt' AND byte_length=$2 AND content_sha256=$3
               AND deleted_at IS NULL",
        )
        .bind(seeded.library_version_id)
        .bind(b"same immutable upload".len() as i64)
        .bind(platform::sha256_hex(b"same immutable upload"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(race_rows, 1);
        let race_span_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_document_processing_spans
             WHERE document_id=$1 AND attempt=1",
        )
        .bind(race_document_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(race_span_count, 6);
        drain_one_document_job().await;

        unsafe {
            std::env::set_var(
                "REDIS_URL",
                std::env::var("KNOWLEDGEBRAIN_TEST_UNAVAILABLE_REDIS_URL")
                    .unwrap_or_else(|_| "redis://127.0.0.1:1".into()),
            );
        }
        let outage_upload = multipart_upload_fixture(
            seeded.library_id,
            seeded.library_version_id,
            "outage.txt",
            b"persist before real redis outage",
        );
        let outage_response = router
            .clone()
            .oneshot(outage_upload.request())
            .await
            .unwrap();
        assert_eq!(outage_response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let outage_json = response_json(outage_response).await;
        assert_eq!(outage_json["error"]["code"], "QUEUE_UNAVAILABLE");
        let outage_document_id: Uuid = sqlx::query_scalar(
            "SELECT id FROM knowledge_documents WHERE product_version_id=$1
               AND file_name='outage.txt' AND deleted_at IS NULL",
        )
        .bind(seeded.library_version_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        unsafe { std::env::set_var("REDIS_URL", &live_redis_url) };
        let replay_response = router.oneshot(outage_upload.request()).await.unwrap();
        assert_eq!(replay_response.status(), StatusCode::CREATED);
        let replay_json = response_json(replay_response).await;
        assert_eq!(replay_json["id"], outage_document_id.to_string());
        let outage_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_documents WHERE product_version_id=$1
               AND file_name='outage.txt' AND byte_length=$2 AND content_sha256=$3
               AND deleted_at IS NULL",
        )
        .bind(seeded.library_version_id)
        .bind(b"persist before real redis outage".len() as i64)
        .bind(platform::sha256_hex(b"persist before real redis outage"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(outage_rows, 1);
        drain_one_document_job().await;
        for bytes in [
            b"same immutable upload".as_slice(),
            b"persist before real redis outage".as_slice(),
        ] {
            let _ = std::fs::remove_file(
                platform::blob_path(&platform::sha256_hex(bytes))
                    .expect("valid configured test object path"),
            );
        }
    }

    #[test]
    fn duplicate_replay_normalizes_tag_set_and_requires_queue_recovery() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        assert_eq!(
            normalized_tag_ids(&[second, first, second]),
            normalized_tag_ids(&[first, second])
        );
        let unavailable = require_enqueued(Ok(None), "pending duplicate replay").unwrap_err();
        assert_eq!(unavailable.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unavailable.1.0.error.code, "QUEUE_UNAVAILABLE");
        assert!(
            require_enqueued(
                Ok(Some("document:process:winner:4".into())),
                "pending duplicate replay",
            )
            .is_ok()
        );
    }

    #[test]
    fn enqueue_requires_a_queue_native_job_identity() {
        assert!(require_enqueued(Ok(Some("job-id".into())), "test task").is_ok());
        for unavailable in [Ok(None), Err("redis unavailable".into())] {
            let error = require_enqueued(unavailable, "test task").unwrap_err();
            assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error.1.0.error.code, "QUEUE_UNAVAILABLE");
            assert!(error.1.0.error.message.contains("remains pending"));
            assert!(error.1.0.error.message.contains("retry"));
        }
    }
}
