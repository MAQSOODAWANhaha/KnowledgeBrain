use super::*;

fn map_maint_err(err: knowledge::maintenance::MaintenanceError) -> ApiErr {
    match err.code {
        "VALIDATION" => validation(&err.message),
        "NOT_FOUND" => not_found(&err.message),
        "CONFLICT" => fail(StatusCode::CONFLICT, "CONFLICT", err.message),
        _ => fail(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", err.message),
    }
}

#[derive(Deserialize)]
pub(super) struct ReviseChunkBody {
    content: String,
    #[serde(default)]
    reason: String,
}

pub(super) async fn revise_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((document_id, chunk_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ReviseChunkBody>,
) -> Result<Json<knowledge::maintenance::ReviseChunkResult>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let res = knowledge::maintenance::revise_chunk_content(
        &pool,
        actor.user_id(),
        document_id,
        chunk_id,
        &body.content,
        &body.reason,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(res))
}

pub(super) async fn list_chunk_revs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((document_id, chunk_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<knowledge::maintenance::ChunkRevisionHistory>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let history =
        knowledge::maintenance::list_chunk_revisions(&pool, actor.user_id(), document_id, chunk_id)
            .await
            .map_err(map_maint_err)?;
    Ok(Json(history))
}

#[derive(Deserialize)]
pub(super) struct CreateFaqBody {
    question: String,
    answer: String,
    #[serde(default)]
    standard_citations: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct PatchFaqBody {
    question: Option<String>,
    answer: Option<String>,
    standard_citations: Option<Vec<String>>,
    enabled: Option<bool>,
}

pub(super) async fn list_faqs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<knowledge::maintenance::FaqEntry>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let items = knowledge::maintenance::list_faq_entries(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(items))
}

pub(super) async fn create_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CreateFaqBody>,
) -> Result<(StatusCode, Json<knowledge::maintenance::FaqEntry>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let entry = knowledge::maintenance::create_faq_entry(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
        &body.question,
        &body.answer,
        &body.standard_citations,
    )
    .await
    .map_err(map_maint_err)?;
    Ok((StatusCode::CREATED, Json(entry)))
}

pub(super) async fn patch_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, faq_id)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<PatchFaqBody>,
) -> Result<Json<knowledge::maintenance::FaqEntry>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let entry = knowledge::maintenance::update_faq_entry(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
        faq_id,
        body.question.as_deref(),
        body.answer.as_deref(),
        body.standard_citations.as_deref(),
        body.enabled,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(entry))
}

pub(super) async fn remove_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, faq_id)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    knowledge::maintenance::delete_faq_entry(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
        faq_id,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct CreateSyncSourceBody {
    source_key: String,
    display_name: String,
    #[serde(default)]
    delete_policy: String,
}

#[derive(Deserialize)]
pub(super) struct ApplySyncBody {
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    upserts: Vec<knowledge::maintenance::SyncUpsertItem>,
    #[serde(default)]
    deletes: Vec<String>,
}

pub(super) async fn list_sync_srcs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<knowledge::maintenance::SyncSource>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let items = knowledge::maintenance::list_sync_sources(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(items))
}

pub(super) async fn create_sync_src(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CreateSyncSourceBody>,
) -> Result<(StatusCode, Json<knowledge::maintenance::SyncSource>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let source = knowledge::maintenance::register_sync_source(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
        &body.source_key,
        &body.display_name,
        &body.delete_policy,
    )
    .await
    .map_err(map_maint_err)?;
    Ok((StatusCode::CREATED, Json(source)))
}

pub(super) async fn apply_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, source_id)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<ApplySyncBody>,
) -> Result<Json<knowledge::maintenance::SyncBatchReceipt>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let receipt = knowledge::maintenance::apply_sync_batch(
        &pool,
        VersionScope {
            owner_user_id: actor.user_id(),
            product_id,
            version_id,
        },
        source_id,
        &body.cursor,
        &body.upserts,
        &body.deletes,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(receipt))
}
