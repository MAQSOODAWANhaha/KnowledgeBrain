use super::*;

pub(super) async fn resolve_vid(
    pool: &sqlx::PgPool,
    product_id: Uuid,
    version_id: &str,
) -> Result<Uuid, ApiErr> {
    knowledge::resolve_product_version_id(pool, product_id, version_id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| {
            if version_id == "current" {
                validation("no current version")
            } else {
                not_found("version")
            }
        })
}

pub(super) async fn require_ws(ws: Uuid, actor: &Actor) -> Result<(), ApiErr> {
    let pool = pg().await?;
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_workspaces WHERE id=$1 AND owner_user_id=$2 AND deleted_at IS NULL)",
    ).bind(ws).bind(actor.user_id()).fetch_one(&pool).await.map_err(pg_err)?;
    if !owned {
        return Err(not_found("workspace"));
    }
    Ok(())
}

#[derive(Deserialize)]
pub(super) struct NewWorkspace {
    name: String,
    slug: String,
    #[serde(default)]
    kind: Option<String>,
}

pub(super) async fn create_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewWorkspace>,
) -> Result<(StatusCode, Json<WorkspaceView>), ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let kind = match body.kind.as_deref() {
        Some("company") => knowledge::WorkspaceKind::Company,
        _ => knowledge::WorkspaceKind::ProductLine,
    };
    let pool = pg().await?;
    if knowledge::workspace_slug_taken(&pool, uid, &body.slug)
        .await
        .map_err(pg_err)?
    {
        return Err(fail(StatusCode::CONFLICT, "CONFLICT", "slug taken"));
    }
    if kind == knowledge::WorkspaceKind::Company
        && knowledge::company_workspace_id(&pool, uid)
            .await
            .map_err(pg_err)?
            .is_some()
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "CONFLICT",
            "company workspace already exists",
        ));
    }
    let ws = Workspace {
        id: Uuid::new_v4(),
        owner_user_id: uid,
        name: body.name,
        slug: body.slug,
        kind,
        retrieval: Default::default(),
    };
    knowledge::insert_workspace_kind(&pool, ws.id, uid, &ws.name, &ws.slug, ws.kind.as_str())
        .await
        .map_err(pg_err)?;
    Ok((StatusCode::CREATED, Json(WorkspaceView::from(&ws))))
}

#[derive(Serialize)]
pub(super) struct WorkspaceView {
    id: Uuid,
    name: String,
    slug: String,
    kind: knowledge::WorkspaceKind,
}

impl WorkspaceView {
    fn from(w: &Workspace) -> Self {
        Self {
            id: w.id,
            name: w.name.clone(),
            slug: w.slug.clone(),
            kind: w.kind,
        }
    }
}

pub(super) async fn list_workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkspaceView>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    knowledge::ensure_company_workspace(&pool, actor.user_id())
        .await
        .map_err(pg_err)?;
    let rows = knowledge::list_workspaces(&pool, actor.user_id())
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    let out = rows.iter().map(WorkspaceView::from).collect();
    Ok(Json(out))
}

pub(super) async fn get_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkspaceView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    require_ws(id, &actor).await?;
    let w = knowledge::load_workspace(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("workspace"))?;
    Ok(Json(WorkspaceView::from(&w)))
}

#[derive(Deserialize)]
pub(super) struct PatchWs {
    name: Option<String>,
}

pub(super) async fn patch_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchWs>,
) -> Result<Json<WorkspaceView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let mut w = knowledge::load_workspace(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("workspace"))?;
    if let Some(name) = body.name {
        w.name = name;
        knowledge::update_workspace_name(&pool, id, &w.name)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    }
    Ok(Json(WorkspaceView::from(&w)))
}

pub(super) async fn delete_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let vids = knowledge::version_ids_for_workspace(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    knowledge::cancel_active_docs_for_versions(&pool, &vids)
        .await
        .map_err(pg_err)?;
    for vid in vids {
        require_enqueued(platform::enqueue_kb_delete(vid).await, "workspace deletion")?;
    }
    knowledge::retire_workspace(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    Ok(StatusCode::ACCEPTED)
}

pub(super) async fn get_retrieval(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<knowledge::RetrievalConfig>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let w = knowledge::load_workspace(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("workspace"))?;
    Ok(Json(w.retrieval))
}

pub(super) async fn patch_retrieval(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<knowledge::RetrievalConfig>,
) -> Result<Json<knowledge::RetrievalConfig>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    knowledge::load_workspace(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("workspace"))?;
    knowledge::set_retrieval_config(
        &pool,
        id,
        body.vector_threshold,
        body.keyword_threshold,
        body.embedding_top_k as i32,
    )
    .await
    .map_err(pg_err)?;
    Ok(Json(body))
}

#[derive(Deserialize)]
pub(super) struct KindQ {
    kind: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct NewProduct {
    name: String,
    slug: String,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Serialize)]
pub(super) struct ProductView {
    id: Uuid,
    workspace_id: Uuid,
    kind: ProductKind,
    name: String,
    slug: String,
    current_version_id: Option<Uuid>,
}

impl ProductView {
    fn from(p: &Product) -> Self {
        Self {
            id: p.id,
            workspace_id: p.workspace_id,
            kind: p.kind,
            name: p.name.clone(),
            slug: p.slug.clone(),
            current_version_id: p.current_version_id,
        }
    }
}

pub(super) async fn list_products(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<KindQ>,
) -> Result<Json<Vec<ProductView>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let rows = knowledge::list_products_in_workspace(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    let out = rows
        .iter()
        .filter(|p| match q.kind.as_deref() {
            Some("library") => p.kind == ProductKind::Library,
            Some("product") => p.kind == ProductKind::Product,
            _ => true,
        })
        .map(ProductView::from)
        .collect();
    Ok(Json(out))
}

pub(super) async fn create_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NewProduct>,
) -> Result<(StatusCode, Json<ProductView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let (view, pid, pname, pslug, pkind) = {
        if knowledge::product_slug_taken(&pool, id, &body.slug)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        {
            return Err(fail(StatusCode::CONFLICT, "CONFLICT", "slug taken"));
        }
        let ws_kind = knowledge::load_workspace(&pool, id)
            .await
            .ok()
            .flatten()
            .map(|w| w.kind)
            .unwrap_or_default();
        let kind = if ws_kind == knowledge::WorkspaceKind::Company {
            ProductKind::Library
        } else {
            match body.kind.as_deref() {
                Some("library") => ProductKind::Library,
                _ => ProductKind::Product,
            }
        };
        let p = Product {
            id: Uuid::new_v4(),
            workspace_id: id,
            kind,
            name: body.name,
            slug: body.slug,
            current_version_id: None,
            embedding_model_id: platform::embedding_model(),
        };
        let view = ProductView::from(&p);
        let pid = p.id;
        let pname = p.name.clone();
        let pslug = p.slug.clone();
        let pkind = match p.kind {
            ProductKind::Library => "library",
            ProductKind::Product => "product",
        };
        (view, pid, pname, pslug, pkind)
    };
    knowledge::insert_product(&pool, pid, id, pkind, &pname, &pslug, None)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    Ok((StatusCode::CREATED, Json(view)))
}

pub(super) async fn get_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ProductView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    Ok(Json(ProductView::from(&p)))
}

#[derive(Deserialize)]
pub(super) struct PatchProduct {
    name: Option<String>,
}

pub(super) async fn patch_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchProduct>,
) -> Result<Json<ProductView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let mut p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    if let Some(name) = body.name {
        p.name = name;
        knowledge::update_product_name(&pool, id, &p.name)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    }
    Ok(Json(ProductView::from(&p)))
}

pub(super) async fn delete_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    if p.kind == ProductKind::Library && p.slug == "library" {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "default library cannot be deleted",
        ));
    }
    let vids = knowledge::version_ids_for_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    knowledge::cancel_active_docs_for_versions(&pool, &vids)
        .await
        .map_err(pg_err)?;
    for vid in vids {
        require_enqueued(platform::enqueue_kb_delete(vid).await, "product deletion")?;
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
pub(super) struct NewVersion {
    label: String,
    clone_from: Option<Uuid>,
    #[serde(default)]
    diffs: Vec<clone_diff::DiffIn>,
    #[serde(default)]
    make_current: bool,
}

mod clone_diff {
    use serde::Deserialize;
    use uuid::Uuid;
    #[derive(Deserialize)]
    pub struct DiffIn {
        pub op: String,
        pub source_document_id: Option<Uuid>,
    }
}

#[derive(Serialize)]
pub(super) struct VersionView {
    id: Uuid,
    product_id: Uuid,
    label: String,
    status: VersionStatus,
    current: bool,
    chunk_size: usize,
    chunk_overlap: usize,
    chunk_strategy: String,
    enable_parent_child: bool,
    parent_chunk_size: usize,
    child_chunk_size: usize,
    vector_enabled: bool,
    keyword_enabled: bool,
    wiki_enabled: bool,
    graph_enabled: bool,
    extract_enabled: bool,
    question_enabled: bool,
    enable_multimodel: bool,
    asr_enabled: bool,
    embedding_model_id: String,
    summary_model_id: String,
    wiki_synthesis_model_id: String,
    asr_model_id: String,
    question_count: usize,
    question_custom_instructions: String,
    table_metadata_instructions: String,
}

pub(super) fn version_view_for(
    current_version_id: Option<Uuid>,
    v: &ProductVersion,
) -> VersionView {
    let current = current_version_id == Some(v.id);
    VersionView {
        id: v.id,
        product_id: v.product_id,
        label: v.label.clone(),
        status: v.status,
        current,
        chunk_size: v.chunk_size,
        chunk_overlap: v.chunk_overlap,
        chunk_strategy: v.chunk_strategy.clone(),
        enable_parent_child: v.enable_parent_child,
        parent_chunk_size: v.parent_chunk_size(),
        child_chunk_size: v.child_chunk_size(),
        vector_enabled: v.vector_enabled,
        keyword_enabled: v.keyword_enabled,
        wiki_enabled: v.wiki_enabled,
        graph_enabled: v.graph_enabled,
        extract_enabled: v.extract_enabled,
        question_enabled: v.question_enabled,
        enable_multimodel: v.enable_multimodel,
        asr_enabled: v.asr_enabled,
        embedding_model_id: v.embedding_model_id.clone(),
        summary_model_id: v.summary_model_id.clone(),
        wiki_synthesis_model_id: v.wiki_synthesis_model_id.clone(),
        asr_model_id: v.asr_model_id.clone(),
        question_count: v.question_count(),
        question_custom_instructions: v.question_custom_instructions.clone(),
        table_metadata_instructions: v.table_metadata_instructions.clone(),
    }
}

pub(super) async fn list_versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<VersionView>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let versions = knowledge::list_versions_for_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    let out = versions
        .iter()
        .map(|v| version_view_for(p.current_version_id, v))
        .collect();
    Ok(Json(out))
}

pub(super) async fn create_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NewVersion>,
) -> Result<(StatusCode, Json<VersionView>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    if knowledge::version_label_taken(&pool, id, &body.label)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
    {
        return Err(fail(StatusCode::CONFLICT, "CONFLICT", "label taken"));
    }
    let clone_from = body.clone_from;
    if let Some(source) = clone_from {
        resolve_vid(&pool, id, &source.to_string()).await?;
    }
    let make_current = body.make_current;
    let diffs: Vec<serde_json::Value> = body
        .diffs
        .iter()
        .map(|d| json!({"op": d.op, "source_document_id": d.source_document_id}))
        .collect();
    let mut v = ProductVersion::new(id, body.label);
    v.cloned_from = clone_from;
    if clone_from.is_some() {
        v.status = VersionStatus::Cloning;
    }
    let view_id = v.id;
    let label = v.label.clone();
    if let Some(src) = clone_from {
        knowledge::insert_version_cloning(&pool, view_id, id, &label, src)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    } else {
        knowledge::insert_version(
            &pool,
            view_id,
            id,
            &label,
            knowledge::VersionStatus::Active,
            None,
        )
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    }
    let mut current = p.current_version_id;
    if current.is_none() {
        knowledge::set_product_current(&pool, id, view_id)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
        current = Some(view_id);
    }
    if let Some(src) = clone_from {
        require_enqueued(
            platform::enqueue_version_clone(src, view_id, json!(diffs), make_current).await,
            "version clone",
        )?;
    }
    if let Some(loaded) = knowledge::load_version(&pool, view_id).await.ok().flatten() {
        v = loaded;
    }
    Ok((StatusCode::CREATED, Json(version_view_for(current, &v))))
}

pub(super) async fn get_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
) -> Result<Json<VersionView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let vid = knowledge::resolve_product_version_id(&pool, id, &version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| {
            if version_id == "current" {
                validation("no current version")
            } else {
                not_found("version")
            }
        })?;
    let v = knowledge::load_version(&pool, vid)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("version"))?;
    Ok(Json(version_view_for(p.current_version_id, &v)))
}

#[derive(Deserialize, Default)]
pub(super) struct PatchVersion {
    status: Option<VersionStatus>,
    chunk_size: Option<usize>,
    chunk_overlap: Option<usize>,
    chunk_strategy: Option<String>,
    enable_parent_child: Option<bool>,
    parent_chunk_size: Option<usize>,
    child_chunk_size: Option<usize>,
    separators: Option<Vec<String>>,
    token_limit: Option<usize>,
    languages: Option<Vec<String>>,
    vector_enabled: Option<bool>,
    keyword_enabled: Option<bool>,
    wiki_enabled: Option<bool>,
    graph_enabled: Option<bool>,
    extract_enabled: Option<bool>,
    question_enabled: Option<bool>,
    enable_multimodel: Option<bool>,
    asr_enabled: Option<bool>,
    embedding_model_id: Option<String>,
    summary_model_id: Option<String>,
    wiki_synthesis_model_id: Option<String>,
    asr_model_id: Option<String>,
    vlm_model_id: Option<String>,
    vlm_config: Option<serde_json::Value>,
    question_count: Option<usize>,
    question_custom_instructions: Option<String>,
    table_metadata_instructions: Option<String>,
}

pub(super) fn apply_patch_version(v: &mut ProductVersion, body: &PatchVersion) {
    if let Some(st) = body.status {
        v.status = st;
    }
    if let Some(n) = body.chunk_size.filter(|n| *n > 0) {
        v.chunk_size = n;
    }
    if let Some(n) = body.chunk_overlap.filter(|n| *n > 0) {
        v.chunk_overlap = n;
    }
    if let Some(st) = body.chunk_strategy.clone().filter(|s| !s.is_empty()) {
        v.chunk_strategy = st;
    }
    if let Some(b) = body.enable_parent_child {
        v.enable_parent_child = b;
    }
    if let Some(n) = body.parent_chunk_size.filter(|n| *n > 0) {
        v.parent_chunk_size = n;
    }
    if let Some(n) = body.child_chunk_size.filter(|n| *n > 0) {
        v.child_chunk_size = n;
    }
    if let Some(s) = body.separators.clone().filter(|s| !s.is_empty()) {
        v.chunk_separators = s;
    }
    if let Some(n) = body.token_limit.filter(|n| *n > 0) {
        v.chunk_token_limit = n;
    }
    if let Some(l) = body.languages.clone().filter(|l| !l.is_empty()) {
        v.chunk_languages = l;
    }
    if let Some(b) = body.vector_enabled {
        v.vector_enabled = b;
    }
    if let Some(b) = body.keyword_enabled {
        v.keyword_enabled = b;
    }
    if let Some(b) = body.wiki_enabled {
        v.wiki_enabled = b;
    }
    if let Some(b) = body.graph_enabled {
        v.graph_enabled = b;
    }
    if let Some(b) = body.extract_enabled {
        v.extract_enabled = b;
    }
    if let Some(b) = body.question_enabled {
        v.question_enabled = b;
    }
    if let Some(n) = body.question_count {
        v.question_count = if n == 0 { 3 } else { n.min(10) };
    }
    if let Some(s) = body.question_custom_instructions.clone() {
        v.question_custom_instructions = s;
    }
    if let Some(s) = body.table_metadata_instructions.clone() {
        v.table_metadata_instructions = s;
    }
    if let Some(b) = body.enable_multimodel {
        v.enable_multimodel = b;
    }
    if let Some(b) = body.asr_enabled {
        v.asr_enabled = b;
    }
    if let Some(m) = body.embedding_model_id.clone().filter(|s| !s.is_empty()) {
        v.embedding_model_id = m;
    }
    if let Some(m) = body.summary_model_id.clone().filter(|s| !s.is_empty()) {
        v.summary_model_id = m;
    }
    if let Some(m) = body.wiki_synthesis_model_id.clone() {
        v.wiki_synthesis_model_id = m;
    }
    if let Some(m) = body.asr_model_id.clone() {
        v.asr_model_id = m;
    }
    if let Some(m) = body.vlm_model_id.clone().filter(|s| !s.is_empty()) {
        v.vlm_model_id = m;
    }
    if let Some(cfg) = body.vlm_config.clone() {
        v.vlm_config = cfg;
    }
}

pub(super) fn version_config_of(v: &ProductVersion) -> knowledge::VersionConfig {
    knowledge::VersionConfig {
        status: Some(v.status),
        chunking: Some(json!({
            "chunk_size": v.chunk_size,
            "chunk_overlap": v.chunk_overlap,
            "strategy": v.chunk_strategy,
            "enable_parent_child": v.enable_parent_child,
            "parent_chunk_size": v.parent_chunk_size(),
            "child_chunk_size": v.child_chunk_size(),
            "separators": v.chunk_separators,
            "token_limit": v.chunk_token_limit,
            "languages": v.chunk_languages,
            "parser_engine_rules": v.parser_engine_rules,
            "table_metadata_instructions": v.table_metadata_instructions,
        })),
        indexing: Some(json!({
            "vector": v.vector_enabled,
            "keyword": v.keyword_enabled,
            "wiki": v.wiki_enabled,
            "graph": v.graph_enabled,
        })),
        image_processing: Some(json!({"enable_multimodel": v.enable_multimodel})),
        embedding_model_id: Some(v.embedding_model_id.clone()),
        summary_model_id: Some(v.summary_model_id.clone()),
        asr_model_id: Some(v.asr_model_id.clone()),
        asr_config: Some(json!({"enabled": v.asr_enabled})),
        extract_config: Some(json!({"enabled": v.extract_enabled})),
        wiki_config: Some(json!({
            "synthesis_model_id": v.wiki_synthesis_model_id,
        })),
        question_generation_config: Some(json!({
            "enabled": v.question_enabled,
            "question_count": v.question_count(),
            "custom_instructions": v.question_custom_instructions,
        })),
        vlm_model_id: Some(v.vlm_model_id.clone()),
        vlm_config: Some(v.vlm_config.clone()),
    }
}

pub(super) async fn patch_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
    Json(body): Json<PatchVersion>,
) -> Result<Json<VersionView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let vid = resolve_vid(&pool, id, &version_id).await?;
    let mut v = knowledge::load_version(&pool, vid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("version"))?;
    let old_embedding = v.embedding_model_id.clone();
    apply_patch_version(&mut v, &body);
    if v.embedding_model_id != old_embedding {
        let live = platform::embedding_model();
        if live.trim().is_empty() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "EMBEDDING_UNCONFIGURED",
                "embedding model is not configured",
            ));
        }
        if v.embedding_model_id.trim() != live.trim() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "EMBEDDING_MISMATCH",
                "embedding_model_id must be the configured embedding model",
            ));
        }
        let has = knowledge::version_has_chunk_embeddings(&pool, vid)
            .await
            .map_err(pg_err)?;
        if has && old_embedding != v.embedding_model_id {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "EMBEDDING_MISMATCH",
                "cannot change embedding_model_id after vectors exist",
            ));
        }
    }
    knowledge::update_version_config(&pool, vid, version_config_of(&v))
        .await
        .map_err(pg_err)?;
    Ok(Json(version_view_for(p.current_version_id, &v)))
}

pub(super) async fn delete_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, version_id)): Path<(Uuid, String)>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let vid = knowledge::resolve_product_version_id(&pool, id, &version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("version"))?;
    knowledge::cancel_active_docs_for_versions(&pool, &[vid])
        .await
        .map_err(pg_err)?;
    knowledge::set_version_status(&pool, vid, knowledge::VersionStatus::Archived)
        .await
        .map_err(pg_err)?;
    knowledge::clear_product_current_if(&pool, id, vid)
        .await
        .map_err(pg_err)?;
    require_enqueued(platform::enqueue_kb_delete(vid).await, "version deletion")?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
pub(super) struct SetCurrent {
    version_id: Uuid,
}

pub(super) async fn set_current(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<SetCurrent>,
) -> Result<Json<ProductView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let mut p = knowledge::load_product(&pool, id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let v = knowledge::load_version(&pool, body.version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
        .ok_or_else(|| not_found("version"))?;
    if v.product_id != id {
        return Err(validation("version not on product"));
    }
    if v.status != VersionStatus::Active {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_ACTIVE",
            "version is not active",
        ));
    }
    if let Some(err) =
        knowledge::workspace_embedding_conflict(&pool, p.workspace_id, &v.embedding_model_id)
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?
    {
        return Err(fail(StatusCode::BAD_REQUEST, "EMBEDDING_MISMATCH", err));
    }
    knowledge::set_product_current(&pool, id, body.version_id)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))?;
    p.current_version_id = Some(body.version_id);
    p.embedding_model_id = v.embedding_model_id;
    Ok(Json(ProductView::from(&p)))
}

pub(super) fn write_active_status(status: VersionStatus) -> Result<(), ApiErr> {
    if status != VersionStatus::Active {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_ACTIVE",
            "version is not active",
        ));
    }
    Ok(())
}
