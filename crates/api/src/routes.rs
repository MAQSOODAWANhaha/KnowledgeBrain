use crate::err::{ErrorBody, fail, forbidden, not_found, unauthorized, validation};
use crate::{AppState, HealthBody};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use axum::{Json, Router};

fn get_s<H, T>(h: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    get::<H, T, AppState>(h)
}

fn post_s<H, T>(h: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    post::<H, T, AppState>(h)
}

fn patch_s<H, T>(h: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    patch::<H, T, AppState>(h)
}

fn put_s<H, T>(h: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    put::<H, T, AppState>(h)
}

fn delete_s<H, T>(h: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    delete::<H, T, AppState>(h)
}
use knowledge::{
    ApiKey, Document, ParseStatus, Product, ProductKind, ProductVersion, Tag, VersionStatus,
    Workspace,
};
use platform::{is_audio_type, is_image_type, is_valid_file_type, is_video};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use uuid::Uuid;

pub fn build(state: AppState) -> Router {
    let app = Router::<AppState>::new()
        .route("/health", get_s(health))
        .route("/live", get_s(live))
        .route("/ready", get_s(ready))
        .route("/api/v1/auth/register", post_s(register))
        .route("/api/v1/auth/login", post_s(login))
        .route("/api/v1/me", get_s(me).merge(patch_s(patch_me)))
        .route(
            "/api/v1/workspaces",
            get_s(list_workspaces).merge(post_s(create_workspace)),
        )
        .route(
            "/api/v1/workspaces/{id}",
            get_s(get_workspace)
                .merge(patch_s(patch_workspace))
                .merge(delete_s(delete_workspace)),
        )
        .route(
            "/api/v1/api-keys",
            get_s(list_api_keys).merge(post_s(create_api_key)),
        )
        .route("/api/v1/api-keys/{key_id}", delete_s(delete_api_key));
    let knowledge_routes = Router::<AppState>::new()
        .route(
            "/api/v1/workspaces/{id}/retrieval-config",
            get_s(get_retrieval).merge(patch_s(patch_retrieval)),
        )
        .route(
            "/api/v1/workspaces/{id}/products",
            get_s(list_products).merge(post_s(create_product)),
        )
        .route(
            "/api/v1/products/{id}",
            get_s(get_product)
                .merge(patch_s(patch_product))
                .merge(delete_s(delete_product)),
        )
        .route(
            "/api/v1/products/{id}/versions",
            get_s(list_versions).merge(post_s(create_version)),
        )
        .route(
            "/api/v1/products/{id}/versions/{version_id}",
            get_s(get_version)
                .merge(patch_s(patch_version))
                .merge(delete_s(delete_version)),
        )
        .route("/api/v1/products/{id}/current-version", post_s(set_current))
        .route(
            "/api/v1/products/{id}/versions/{version_id}/documents",
            get_s(list_documents),
        )
        .route(
            "/api/v1/products/{id}/versions/{version_id}/documents/file",
            post_s(ingest_file),
        )
        .route(
            "/api/v1/products/{id}/versions/{version_id}/documents/url",
            post_s(ingest_url),
        )
        .route(
            "/api/v1/products/{id}/versions/{version_id}/documents/passage",
            post_s(ingest_passage),
        )
        .route(
            "/api/v1/products/{id}/versions/{version_id}/documents/manual",
            post_s(ingest_manual),
        )
        .route(
            "/api/v1/documents/{id}",
            get_s(get_document).merge(delete_s(delete_document)),
        )
        .route("/api/v1/documents/{id}/reparse", post_s(reparse_document))
        .route("/api/v1/documents/{id}/cancel", post_s(cancel_document))
        .route("/api/v1/documents/{id}/timeline", get_s(timeline))
        .route("/api/v1/documents/{id}/content", get_s(document_content))
        .route(
            "/api/v1/documents/{id}/chunks/{chunk_id}",
            patch_s(revise_chunk),
        )
        .route(
            "/api/v1/documents/{id}/chunks/{chunk_id}/revisions",
            get_s(list_chunk_revs),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/faqs",
            get_s(list_faqs).merge(post_s(create_faq)),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/faqs/{faq_id}",
            patch_s(patch_faq).merge(delete_s(remove_faq)),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/sync-sources",
            get_s(list_sync_srcs).merge(post_s(create_sync_src)),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/sync-sources/{source_id}/apply",
            post_s(apply_sync),
        )
        .route(
            "/api/v1/workspaces/{id}/tags",
            get_s(list_tags).merge(post_s(create_tag)),
        )
        .route(
            "/api/v1/workspaces/{id}/tags/{tag_id}",
            delete_s(delete_tag),
        )
        .route("/api/v1/documents/{id}/tags", put_s(put_tags))
        .route(
            "/api/v1/products/{id}/versions/{vid}/wiki/pages",
            get_s(wiki_pages),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/wiki/pages/{slug}",
            get_s(wiki_page),
        )
        .route("/api/v1/search", post_s(do_search))
        .route("/api/v1/match", post_s(do_match))
        .route("/api/v1/answer", post_s(do_answer))
        .route(
            "/api/v1/products/{id}/versions/{vid}/wiki/folders",
            get_s(wiki_folders),
        )
        .route(
            "/api/v1/products/{id}/versions/{vid}/files",
            get_s(version_file),
        )
        .route_layer(middleware::from_fn(knowledge_gate));
    let app = app
        .merge(knowledge_routes)
        .merge(crate::tender_routes::router())
        .merge(crate::tender_knowledge::router())
        .merge(crate::tender_render::router())
        .merge(crate::tender_editor::router())
        .route("/api/v1/files", get_s(global_file))
        .route("/api/v1/system/parser-engines", get_s(list_parser_engines))
        .route(
            "/api/v1/models",
            get_s(list_models).merge(post_s(create_model)),
        )
        .route("/api/v1/models/{id}", patch_s(patch_model))
        .route("/api/v1/ops/queues", get_s(list_queues))
        .route("/api/v1/ops/oxana", get_s(ops_oxana))
        .route("/metrics", get_s(metrics))
        .layer(DefaultBodyLimit::max(
            platform::max_file_bytes() + 1024 * 1024,
        ));
    let app = if let Some((storage, catalog)) = platform::dashboard_catalog() {
        let ui = oxana_web::router(oxana_web::OxanaWebState::new(
            storage,
            catalog,
            "/api/v1/ops/oxana/web".into(),
        ));
        app.nest_service(
            "/api/v1/ops/oxana/web",
            ui.layer(middleware::from_fn_with_state(
                state.clone(),
                oxana_admin_gate,
            )),
        )
    } else {
        app
    };
    let app = app.layer(tower_http::cors::CorsLayer::permissive());
    let app = if let Ok(dir) = std::env::var("KNOWLEDGEBRAIN_WEB_ROOT") {
        web_files(app, &dir)
    } else {
        app
    };
    app.with_state(state)
}

fn web_files(app: Router<AppState>, dir: &str) -> Router<AppState> {
    let index = std::path::Path::new(dir).join("index.html");
    let navigation = tower::ServiceBuilder::new()
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods([axum::http::Method::GET, axum::http::Method::HEAD]),
        )
        .service(tower_http::services::ServeDir::new(
            std::path::Path::new(dir).join("onlyoffice-navigation"),
        ));
    app.nest_service("/onlyoffice-navigation", navigation)
        .fallback_service(
            tower_http::services::ServeDir::new(dir)
                .append_index_html_on_directories(true)
                .not_found_service(tower_http::services::ServeFile::new(index)),
        )
}

#[cfg(test)]
mod navigation_static_tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    #[tokio::test]
    async fn navigation_assets_allow_office_origin_without_changing_other_routes() {
        let dir = std::env::temp_dir().join(format!("kb_navigation_{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("onlyoffice-navigation")).unwrap();
        std::fs::write(dir.join("onlyoffice-navigation/config.json"), "{}").unwrap();
        std::fs::write(dir.join("index.html"), "app").unwrap();
        let app = Router::<AppState>::new()
            .route("/api/probe", get_s(|| async { "ok" }))
            .layer(tower_http::cors::CorsLayer::permissive());
        let app = web_files(app, dir.to_str().unwrap()).with_state(AppState {
            jwt_secret: "test".into(),
            bootstrap_key: String::new(),
        });
        let mut results = Vec::new();
        for path in ["/onlyoffice-navigation/config.json", "/api/probe", "/"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("Origin", "http://office.example.test")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            results.push((
                response.status(),
                response
                    .headers()
                    .get("access-control-allow-origin")
                    .cloned(),
            ));
        }
        std::fs::remove_dir_all(dir).unwrap();
        assert!(results.iter().all(|(status, _)| *status == StatusCode::OK));
        assert_eq!(
            results[0].1.as_ref().map(|value| value.as_bytes()),
            Some(b"*".as_slice())
        );
        assert_eq!(
            results[1].1.as_ref().map(|value| value.as_bytes()),
            Some(b"*".as_slice())
        );
        assert!(results[2].1.is_none());
    }
}

async fn knowledge_gate(request: Request, next: Next) -> Result<Response, ApiErr> {
    let enabled = platform::knowledge_enabled().map_err(|_| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "CONFIGURATION",
            "invalid knowledge capability configuration",
        )
    })?;
    if !enabled {
        return Err(fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "CAPABILITY_DISABLED",
            "knowledge capability is not enabled",
        ));
    }
    Ok(next.run(request).await)
}

async fn oxana_admin_gate(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_admin(&state, &actor).await?;
    Ok(next.run(request).await)
}

async fn health(State(_state): State<AppState>) -> Json<HealthBody> {
    Json(HealthBody {
        status: "ok",
        service: "api",
    })
}

async fn live() -> Json<platform::LiveBody> {
    Json(platform::live_body("api"))
}

async fn ready() -> (StatusCode, Json<platform::ReadyBody>) {
    let check = platform::check_readiness(platform::ReleaseComponentKind::Api).await;
    let status = if check.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(platform::ready_body("api", &check)))
}

pub(crate) type ApiErr = (StatusCode, Json<ErrorBody>);

async fn pg() -> Result<sqlx::PgPool, ApiErr> {
    platform::connect()
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string()))
}

fn pg_err(e: impl ToString) -> ApiErr {
    fail(StatusCode::INTERNAL_SERVER_ERROR, "UPSTREAM", e.to_string())
}

async fn resolve_vid(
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

#[derive(Clone)]
pub(crate) enum Actor {
    User(Uuid),
    Key(ApiKey),
}

impl Actor {
    pub(crate) fn user_id(&self) -> Uuid {
        match self {
            Self::User(id) => *id,
            Self::Key(key) => key.owner_user_id,
        }
    }
}

pub(crate) async fn actor_from(headers: &HeaderMap, state: &AppState) -> Result<Actor, ApiErr> {
    if let Some(raw) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !state.bootstrap_key.is_empty() && raw == state.bootstrap_key {
            let username = std::env::var("KB_ADMIN_USERNAME").map_err(|_| unauthorized())?;
            let pool = pg().await?;
            let (id, _, _) = knowledge::find_user_by_email(&pool, username.trim())
                .await
                .map_err(pg_err)?
                .ok_or_else(unauthorized)?;
            return Ok(Actor::User(id));
        }
        let hash = platform::hash_password(raw);
        let Ok(pool) = platform::connect().await else {
            return Err(unauthorized());
        };
        let key = knowledge::find_api_key_by_hash(&pool, &hash)
            .await
            .map_err(pg_err)?
            .ok_or_else(unauthorized)?;
        return Ok(Actor::Key(key));
    }
    let raw = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(unauthorized)?;
    let token = raw.strip_prefix("Bearer ").ok_or_else(unauthorized)?;
    let uid = platform::parse_jwt(token, &state.jwt_secret).map_err(|_| unauthorized())?;
    Ok(Actor::User(uid))
}

async fn user_from(headers: &HeaderMap, state: &AppState) -> Result<Uuid, ApiErr> {
    Ok(actor_from(headers, state).await?.user_id())
}

async fn require_ws(ws: Uuid, actor: &Actor) -> Result<(), ApiErr> {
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
struct AuthBody {
    #[serde(default, alias = "username")]
    email: String,
    #[serde(default)]
    password: String,
}

#[derive(Serialize)]
struct TokenBody {
    token: String,
    user_id: Uuid,
}

async fn register(
    State(_state): State<AppState>,
    Json(_body): Json<AuthBody>,
) -> Result<Json<TokenBody>, ApiErr> {
    Err(fail(
        StatusCode::GONE,
        "GONE",
        "registration is disabled; use the configured account",
    ))
}

async fn login(
    State(state): State<AppState>,
    Json(body): Json<AuthBody>,
) -> Result<Json<TokenBody>, ApiErr> {
    if body.email.trim().is_empty() || body.password.is_empty() {
        return Err(unauthorized());
    }
    let email = body.email.trim().to_owned();
    if !platform::ldap_url().is_empty() {
        let ldap_email = email.clone();
        let password = body.password.clone();
        tokio::task::spawn_blocking(move || platform::ldap_bind(&ldap_email, &password))
            .await
            .map_err(|_| unauthorized())?
            .map_err(|_| unauthorized())?;
        let pool = pg().await?;
        let id = if let Some((id, _, _)) = knowledge::find_user_by_email(&pool, &email)
            .await
            .map_err(pg_err)?
        {
            id
        } else {
            let id = Uuid::new_v4();
            knowledge::insert_user(&pool, id, &email, None)
                .await
                .map_err(pg_err)?;
            id
        };
        let token =
            platform::issue_jwt(id, &state.jwt_secret).map_err(|e| validation(&e.to_string()))?;
        return Ok(Json(TokenBody { token, user_id: id }));
    }
    let pool = pg().await?;
    let (id, _email, password_hash) = knowledge::find_user_by_email(&pool, &email)
        .await
        .map_err(pg_err)?
        .ok_or_else(unauthorized)?;
    let valid = tokio::task::spawn_blocking(move || {
        platform::verify_password(&body.password, &password_hash)
    })
    .await
    .map_err(|_| unauthorized())?;
    if !valid {
        return Err(unauthorized());
    }
    let token =
        platform::issue_jwt(id, &state.jwt_secret).map_err(|e| validation(&e.to_string()))?;
    Ok(Json(TokenBody { token, user_id: id }))
}

#[derive(Serialize)]
struct MeBody {
    id: Uuid,
    email: String,
}

async fn me(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<MeBody>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    let (id, email) = knowledge::find_user_by_id(&pool, uid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("user"))?;
    Ok(Json(MeBody { id, email }))
}

#[derive(Deserialize)]
struct PatchMe {
    email: Option<String>,
}

impl PatchMe {
    fn validate(&self) -> Result<(), ApiErr> {
        if self.email.is_some() {
            return Err(fail(
                StatusCode::CONFLICT,
                "LOGIN_IDENTITY_IMMUTABLE",
                "the login identity cannot be changed through profile updates",
            ));
        }
        Ok(())
    }
}

async fn patch_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PatchMe>,
) -> Result<Json<MeBody>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    // Both LDAP login and configured administrator ownership use this identity.
    body.validate()?;
    let pool = pg().await?;
    let (id, email) = knowledge::find_user_by_id(&pool, uid)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("user"))?;
    Ok(Json(MeBody { id, email }))
}

#[derive(Deserialize)]
struct NewWorkspace {
    name: String,
    slug: String,
    #[serde(default)]
    kind: Option<String>,
}

async fn create_workspace(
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
struct WorkspaceView {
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

async fn list_workspaces(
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

async fn get_workspace(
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
struct PatchWs {
    name: Option<String>,
}

async fn patch_workspace(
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

fn require_enqueued(result: Result<Option<String>, String>, task: &str) -> Result<(), ApiErr> {
    match result {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "QUEUE_UNAVAILABLE",
            format!("{task} remains pending; retry the same request after Redis recovers"),
        )),
        Err(error) => Err(fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "QUEUE_UNAVAILABLE",
            format!("{task} remains pending; retry the same request: {error}"),
        )),
    }
}

async fn delete_workspace(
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

async fn get_retrieval(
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

async fn patch_retrieval(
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
struct KindQ {
    kind: Option<String>,
}

#[derive(Deserialize)]
struct NewProduct {
    name: String,
    slug: String,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Serialize)]
struct ProductView {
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

async fn list_products(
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

async fn create_product(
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

async fn get_product(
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
struct PatchProduct {
    name: Option<String>,
}

async fn patch_product(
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

async fn delete_product(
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
struct NewVersion {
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
struct VersionView {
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

fn version_view_for(current_version_id: Option<Uuid>, v: &ProductVersion) -> VersionView {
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

async fn list_versions(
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

async fn create_version(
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

async fn get_version(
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
struct PatchVersion {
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

fn apply_patch_version(v: &mut ProductVersion, body: &PatchVersion) {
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

fn version_config_of(v: &ProductVersion) -> knowledge::VersionConfig {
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

async fn patch_version(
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

async fn delete_version(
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
struct SetCurrent {
    version_id: Uuid,
}

async fn set_current(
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

#[derive(Serialize)]
struct DocView {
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

fn write_active_status(status: VersionStatus) -> Result<(), ApiErr> {
    if status != VersionStatus::Active {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "VERSION_NOT_ACTIVE",
            "version is not active",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct DocListQ {
    parse_status: Option<ParseStatus>,
    tag: Option<Uuid>,
    keyword: Option<String>,
}

async fn list_documents(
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

struct PreparedIngest<'a> {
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
async fn wait_for_ingest_insert_barrier() {
    let barrier = INGEST_INSERT_BARRIER
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .expect("ingest insert barrier lock")
        .clone();
    if let Some(barrier) = barrier {
        barrier.wait().await;
    }
}

struct IngestReplayIdentity {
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

async fn load_exact_pending_duplicate(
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

async fn enqueue_ingest_document(doc: &Document) -> Result<(), ApiErr> {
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

async fn ingest_prepared(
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

async fn persist_ingest_row(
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

async fn ingest_file(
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
struct UrlIn {
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

async fn ingest_url(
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
struct PassageIn {
    title: String,
    passages: Vec<String>,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

async fn ingest_passage(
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
struct ManualIn {
    title: String,
    content: String,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

async fn ingest_manual(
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

async fn get_document(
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

async fn document_content(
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

async fn delete_document(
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
struct ReparseIn {
    #[serde(default)]
    process_config: Option<knowledge::ProcessOverrides>,
}

async fn reparse_document(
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

async fn cancel_document(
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
struct TimelineQuery {
    attempt: Option<i32>,
}

async fn timeline(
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

#[derive(Deserialize)]
struct NewTag {
    name: String,
    slug: String,
}

async fn list_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<Tag>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    knowledge::load_workspace(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("workspace"))?;
    let tags = knowledge::list_tags_for_workspace(&pool, id)
        .await
        .map_err(pg_err)?;
    Ok(Json(tags))
}

async fn create_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NewTag>,
) -> Result<(StatusCode, Json<Tag>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    knowledge::load_workspace(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("workspace"))?;
    let tag = Tag {
        id: Uuid::new_v4(),
        workspace_id: id,
        name: body.name,
        slug: body.slug,
    };
    knowledge::insert_tag(&pool, tag.id, tag.workspace_id, &tag.name, &tag.slug)
        .await
        .map_err(pg_err)?;
    Ok((StatusCode::CREATED, Json(tag)))
}

async fn delete_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, tag_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_ws(id, &actor).await?;
    let pool = pg().await?;
    let tag = knowledge::load_tag(&pool, tag_id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("tag"))?;
    if tag.workspace_id != id {
        return Err(not_found("tag"));
    }
    knowledge::delete_tag(&pool, tag_id).await.map_err(pg_err)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PutTags {
    tag_ids: Vec<Uuid>,
}

async fn put_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PutTags>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    knowledge::load_document(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    let ws = knowledge::document_workspace_id(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("document"))?;
    require_ws(ws, &actor).await?;
    let kept = knowledge::tags_in_workspace(&pool, ws, &body.tag_ids)
        .await
        .map_err(pg_err)?;
    knowledge::replace_document_tags(&pool, id, &kept)
        .await
        .map_err(pg_err)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn wiki_pages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, vid)): Path<(Uuid, String)>,
) -> Result<Json<Vec<knowledge::WikiPage>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let version = resolve_vid(&pool, id, &vid).await?;
    let pages = knowledge::list_wiki_pages(&pool, version)
        .await
        .map_err(pg_err)?;
    Ok(Json(pages))
}

async fn wiki_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, vid, slug)): Path<(Uuid, String, String)>,
) -> Result<Json<knowledge::WikiPage>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let version = resolve_vid(&pool, id, &vid).await?;
    knowledge::load_wiki_page(&pool, version, &slug)
        .await
        .map_err(pg_err)?
        .map(Json)
        .ok_or_else(|| not_found("page"))
}

async fn wiki_folders(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, vid)): Path<(Uuid, String)>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let version = resolve_vid(&pool, id, &vid).await?;
    let folders = knowledge::list_wiki_folders(&pool, version)
        .await
        .map_err(pg_err)?
        .into_iter()
        .map(|(fid, name, path, depth)| {
            json!({"id": fid, "name": name, "path": path, "depth": depth})
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "folders": folders })))
}

#[derive(Deserialize)]
struct FileQuery {
    key: String,
}

async fn version_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, vid)): Path<(Uuid, String)>,
    Query(q): Query<FileQuery>,
) -> Result<Vec<u8>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let hash = q.key.trim_start_matches("objects/");
    if hash.is_empty() {
        return Err(not_found("file"));
    }
    let key = if q.key.starts_with("objects/") {
        q.key.clone()
    } else {
        format!("objects/{hash}")
    };
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    let version = resolve_vid(&pool, id, &vid).await?;
    let allowed = knowledge::version_references_object(&pool, version, &key, hash)
        .await
        .map_err(pg_err)?;
    if !allowed {
        return Err(not_found("file"));
    }
    platform::read_blob(hash).map_err(|_| not_found("file"))
}

#[derive(Deserialize, Serialize)]
struct NewModel {
    id: String,
    kind: String,
    #[serde(default)]
    dimension: i32,
}

async fn list_parser_engines(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<docparser::EngineCatalog>, ApiErr> {
    let _actor = actor_from(&headers, &state).await?;
    Ok(Json(
        docparser::list_all_engines(&std::collections::HashMap::new()).await,
    ))
}

async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<serde_json::Value>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_admin(&state, &actor).await?;
    let mut out = vec![
        json!({"id": "stub-emb", "kind": "embedding", "dimension": knowledge::models::EMBEDDING_DIM}),
        json!({"id": "stub-chat", "kind": "chat", "dimension": 0}),
    ];
    if let Ok(pool) = platform::connect().await
        && let Ok(rows) = knowledge::list_models(&pool).await
    {
        for (id, kind, dim) in rows {
            if !out.iter().any(|m| m["id"] == id) {
                out.push(json!({"id": id, "kind": kind, "dimension": dim}));
            }
        }
    }
    Ok(Json(out))
}

async fn create_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewModel>,
) -> Result<(StatusCode, Json<NewModel>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    {
        require_admin(&state, &actor).await?;
    }
    let pool = platform::connect().await.ok();
    if let Some(pool) = pool {
        let _ = knowledge::upsert_model(&pool, &body.id, &body.kind, body.dimension).await;
    }
    Ok((StatusCode::CREATED, Json(body)))
}

async fn patch_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<NewModel>,
) -> Result<Json<NewModel>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    {
        require_admin(&state, &actor).await?;
    }
    let mut body = body;
    body.id = id;
    let pool = platform::connect().await.ok();
    if let Some(pool) = pool {
        let _ = knowledge::upsert_model(&pool, &body.id, &body.kind, body.dimension).await;
    }
    Ok(Json(body))
}

pub(crate) async fn require_admin(_state: &AppState, actor: &Actor) -> Result<(), ApiErr> {
    let username = std::env::var("KB_ADMIN_USERNAME").unwrap_or_default();
    let pool = pg().await?;
    let admin: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM platform_users WHERE id=$1 AND email=$2)")
            .bind(actor.user_id())
            .bind(username.trim())
            .fetch_one(&pool)
            .await
            .map_err(pg_err)?;
    if username.trim().is_empty() || !admin {
        return Err(forbidden());
    }
    Ok(())
}

async fn ops_oxana(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_admin(&state, &actor).await?;
    let queues = platform::queue_depths().await;
    let jobs = platform::queue_job_previews().await;
    Ok(Json(json!({
        "queues": queues,
        "jobs": jobs,
        "dashboard": "/api/v1/ops/oxana/web"
    })))
}

async fn metrics() -> ([(axum::http::header::HeaderName, &'static str); 1], String) {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        "# HELP knowledgebrain_up 1 if the api is up\n# TYPE knowledgebrain_up gauge\nknowledgebrain_up 1\n"
            .into(),
    )
}

async fn do_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut req): Json<knowledge::search::SearchRequest>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    if req.scope.is_some() {
        req.expand_wiki = false;
        req.expand_graph = false;
        req.include_library = false;
    }
    if !matches!(req.mode.as_str(), "assembly" | "matching") {
        return Err(validation("mode must be assembly or matching"));
    }
    let pool = pg().await?;
    if req.mode == "matching" {
        let out = knowledge::search::matching_pg(&pool, &req, actor.user_id())
            .await
            .map_err(map_search)?;
        let v = serde_json::to_value(&out).unwrap();
        assert!(v.get("best_product_id").is_none());
        return Ok(Json(v));
    }
    let out = knowledge::search::assembly_pg(&pool, &req, actor.user_id())
        .await
        .map_err(map_search)?;
    Ok(Json(serde_json::to_value(&out).unwrap()))
}

async fn do_match(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut req): Json<knowledge::search::SearchRequest>,
) -> Result<Json<knowledge::search::MatchingResponse>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    req.mode = "matching".into();
    if req.scope.is_some() {
        req.expand_wiki = false;
        req.expand_graph = false;
        req.include_library = false;
    }
    let pool = pg().await?;
    let out = knowledge::search::matching_pg(&pool, &req, actor.user_id())
        .await
        .map_err(map_search)?;
    debug_assert!(
        serde_json::to_value(&out)
            .unwrap()
            .get("best_product_id")
            .is_none()
    );
    Ok(Json(out))
}

fn map_search(e: knowledge::search::SearchError) -> ApiErr {
    let status = match e.code {
        "NOT_FOUND" => StatusCode::NOT_FOUND,
        "EMBEDDING_MISMATCH" => StatusCode::BAD_REQUEST,
        "TOO_MANY_TARGETS" => StatusCode::BAD_REQUEST,
        "UPSTREAM" => StatusCode::BAD_GATEWAY,
        "INTERNAL" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    fail(status, e.code, e.message)
}

#[derive(Deserialize)]
struct AnswerIn {
    query: String,
    product_id: Uuid,
    version_id: Option<String>,
    #[serde(default)]
    include_library: bool,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    context: Vec<String>,
}

#[derive(Serialize)]
struct AnswerOut {
    answer: String,
    hits: Vec<knowledge::search::Hit>,
    citations: Vec<HashMap<String, serde_json::Value>>,
}

async fn do_answer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AnswerIn>,
) -> Result<Json<AnswerOut>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let p = knowledge::load_product(&pool, body.product_id)
        .await
        .map_err(pg_err)?
        .ok_or_else(|| not_found("product"))?;
    require_ws(p.workspace_id, &actor).await?;
    if p.current_version_id.is_none() {
        return Err(validation("product has no current version"));
    }
    if body.query.trim().is_empty() {
        return Err(validation("query required"));
    }
    let sreq = knowledge::search::SearchRequest {
        mode: "assembly".into(),
        query: Some(body.query.clone()),
        product_id: Some(body.product_id),
        version_id: body.version_id.clone(),
        include_library: body.include_library,
        tag_ids: body.tag_ids.clone(),
        match_count: 8,
        expand_wiki: true,
        expand_graph: true,
        requirements: vec![],
        version_scope: "current".into(),
        product_ids: vec![],
        workspace_id: None,
        scope: None,
        group_by: "none".into(),
        tender_text: None,
    };
    let assembled = knowledge::search::assembly_pg(&pool, &sreq, actor.user_id())
        .await
        .map_err(map_search)?;
    let model = knowledge::current_summary_model(&pool, body.product_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "stub-chat".into());
    let res =
        knowledge::search::answer_from_hits(&body.query, &body.context, assembled.hits, &model);
    let citations = res
        .citations
        .into_iter()
        .map(|c| {
            let mut m = HashMap::new();
            m.insert("document_id".into(), json!(c.document_id));
            m.insert("version_id".into(), json!(c.version_id));
            m.insert("start_at".into(), json!(c.start_at));
            m.insert("end_at".into(), json!(c.end_at));
            m
        })
        .collect();
    Ok(Json(AnswerOut {
        answer: res.answer,
        hits: res.hits,
        citations,
    }))
}

#[derive(Serialize)]
struct QueueView {
    native: HashMap<String, i64>,
}

async fn list_queues(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<QueueView>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    require_admin(&state, &actor).await?;
    Ok(Json(QueueView {
        native: platform::queue_depths().await,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewApiKey {
    name: String,
}

#[derive(Serialize)]
struct ApiKeyView {
    id: Uuid,
    name: String,
    prefix: String,
    owner_user_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

async fn create_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewApiKey>,
) -> Result<(StatusCode, Json<ApiKeyView>), ApiErr> {
    let uid = user_from(&headers, &state).await?;
    if body.name.trim().is_empty() {
        return Err(validation("name required"));
    }
    let pool = pg().await?;
    let raw = format!("kb_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let key = ApiKey {
        id: Uuid::new_v4(),
        name: body.name,
        key_hash: platform::hash_password(&raw),
        prefix: raw.chars().take(10).collect(),
        owner_user_id: uid,
    };
    knowledge::insert_api_key(
        &pool,
        knowledge::NewApiKey {
            id: key.id,
            name: &key.name,
            key_hash: &key.key_hash,
            prefix: &key.prefix,
            owner_user_id: uid,
        },
    )
    .await
    .map_err(pg_err)?;
    Ok((
        StatusCode::CREATED,
        Json(ApiKeyView {
            id: key.id,
            name: key.name,
            prefix: key.prefix,
            owner_user_id: uid,
            token: Some(raw),
        }),
    ))
}

async fn list_api_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeyView>>, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    let keys = knowledge::list_api_keys_for_user(&pool, uid)
        .await
        .map_err(pg_err)?;
    Ok(Json(
        keys.into_iter()
            .map(|key| ApiKeyView {
                id: key.id,
                name: key.name,
                prefix: key.prefix,
                owner_user_id: uid,
                token: None,
            })
            .collect(),
    ))
}

async fn delete_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key_id): Path<Uuid>,
) -> Result<StatusCode, ApiErr> {
    let uid = user_from(&headers, &state).await?;
    let pool = pg().await?;
    let result = sqlx::query("DELETE FROM platform_api_keys WHERE id=$1 AND owner_user_id=$2")
        .bind(key_id)
        .bind(uid)
        .execute(&pool)
        .await
        .map_err(pg_err)?;
    if result.rows_affected() == 0 {
        return Err(not_found("api_key"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn global_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FileQuery>,
) -> Result<Vec<u8>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let hash = q.key.strip_prefix("objects/").unwrap_or(&q.key);
    if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(not_found("file"));
    }
    let object = format!("objects/{hash}");
    let pool = pg().await?;
    // Every download must resolve through a resource owned by the authenticated user.
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM knowledge_documents d JOIN knowledge_product_versions v ON v.id=d.product_version_id
           JOIN knowledge_products p ON p.id=v.product_id JOIN knowledge_workspaces w ON w.id=p.workspace_id
           WHERE d.object_ref=$1 AND w.owner_user_id=$2 AND w.deleted_at IS NULL AND d.deleted_at IS NULL
           UNION ALL
           SELECT 1 FROM knowledge_image_artifact_revisions i JOIN knowledge_documents d ON d.id=i.document_id
           JOIN knowledge_product_versions v ON v.id=d.product_version_id JOIN knowledge_products p ON p.id=v.product_id
           JOIN knowledge_workspaces w ON w.id=p.workspace_id
           WHERE i.object_ref=$1 AND w.owner_user_id=$2 AND w.deleted_at IS NULL AND d.deleted_at IS NULL
           UNION ALL
           SELECT 1 FROM tender_documents d JOIN tender_projects p ON p.id=d.project_id
           WHERE d.object_ref=$1 AND p.owner_user_id=$2
           UNION ALL
           SELECT 1 FROM tender_draft_versions v JOIN tender_projects p ON p.id=v.project_id
           WHERE v.object_ref=$1 AND p.owner_user_id=$2
         )",
    ).bind(&object).bind(actor.user_id()).fetch_one(&pool).await.map_err(pg_err)?;
    if !allowed {
        return Err(not_found("file"));
    }
    platform::read_blob(hash).map_err(|_| not_found("file"))
}

// ============================================================================
// P2 Maintenance: chunk revision, FAQ entries, external incremental sync
// ============================================================================

fn map_maint_err(err: knowledge::maintenance::MaintenanceError) -> ApiErr {
    match err.code {
        "VALIDATION" => validation(&err.message),
        "NOT_FOUND" => not_found(&err.message),
        "CONFLICT" => fail(StatusCode::CONFLICT, "CONFLICT", err.message),
        _ => fail(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", err.message),
    }
}

#[derive(Deserialize)]
struct ReviseChunkBody {
    content: String,
    #[serde(default)]
    reason: String,
}

async fn revise_chunk(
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

async fn list_chunk_revs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((document_id, chunk_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<knowledge::maintenance::ChunkRevisionHistory>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let history = knowledge::maintenance::list_chunk_revisions(
        &pool,
        actor.user_id(),
        document_id,
        chunk_id,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(Json(history))
}

#[derive(Deserialize)]
struct CreateFaqBody {
    question: String,
    answer: String,
    #[serde(default)]
    standard_citations: Vec<String>,
}

#[derive(Deserialize)]
struct PatchFaqBody {
    question: Option<String>,
    answer: Option<String>,
    standard_citations: Option<Vec<String>>,
    enabled: Option<bool>,
}

async fn list_faqs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<knowledge::maintenance::FaqEntry>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let items =
        knowledge::maintenance::list_faq_entries(&pool, actor.user_id(), product_id, version_id)
            .await
            .map_err(map_maint_err)?;
    Ok(Json(items))
}

async fn create_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CreateFaqBody>,
) -> Result<(StatusCode, Json<knowledge::maintenance::FaqEntry>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let entry = knowledge::maintenance::create_faq_entry(
        &pool,
        actor.user_id(),
        product_id,
        version_id,
        &body.question,
        &body.answer,
        &body.standard_citations,
    )
    .await
    .map_err(map_maint_err)?;
    Ok((StatusCode::CREATED, Json(entry)))
}

async fn patch_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, faq_id)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<PatchFaqBody>,
) -> Result<Json<knowledge::maintenance::FaqEntry>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let entry = knowledge::maintenance::update_faq_entry(
        &pool,
        knowledge::maintenance::VersionScope {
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

async fn remove_faq(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, faq_id)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<StatusCode, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    knowledge::maintenance::delete_faq_entry(
        &pool,
        actor.user_id(),
        product_id,
        version_id,
        faq_id,
    )
    .await
    .map_err(map_maint_err)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct CreateSyncSourceBody {
    source_key: String,
    display_name: String,
    #[serde(default)]
    delete_policy: String,
}

#[derive(Deserialize)]
struct ApplySyncBody {
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    upserts: Vec<knowledge::maintenance::SyncUpsertItem>,
    #[serde(default)]
    deletes: Vec<String>,
}

async fn list_sync_srcs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<knowledge::maintenance::SyncSource>>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let items =
        knowledge::maintenance::list_sync_sources(&pool, actor.user_id(), product_id, version_id)
            .await
            .map_err(map_maint_err)?;
    Ok(Json(items))
}

async fn create_sync_src(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<CreateSyncSourceBody>,
) -> Result<(StatusCode, Json<knowledge::maintenance::SyncSource>), ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let source = knowledge::maintenance::register_sync_source(
        &pool,
        actor.user_id(),
        product_id,
        version_id,
        &body.source_key,
        &body.display_name,
        &body.delete_policy,
    )
    .await
    .map_err(map_maint_err)?;
    Ok((StatusCode::CREATED, Json(source)))
}

async fn apply_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((product_id, version_id, source_id)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<ApplySyncBody>,
) -> Result<Json<knowledge::maintenance::SyncBatchReceipt>, ApiErr> {
    let actor = actor_from(&headers, &state).await?;
    let pool = pg().await?;
    let receipt = knowledge::maintenance::apply_sync_batch(
        &pool,
        knowledge::maintenance::VersionScope {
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

#[cfg(test)]
mod local_auth_contract_tests {
    use super::*;

    fn state() -> State<AppState> {
        State(AppState {
            jwt_secret: "synthetic-auth-test-secret".into(),
            bootstrap_key: String::new(),
        })
    }

    #[test]
    fn profile_updates_cannot_rename_login_identity() {
        for email in ["another-admin", "", " fixture-admin "] {
            let update = PatchMe {
                email: Some(email.into()),
            };
            let error = update.validate().expect_err("login is immutable");
            assert_eq!(error.0, StatusCode::CONFLICT);
            assert_eq!(error.1.0.error.code, "LOGIN_IDENTITY_IMMUTABLE");
        }
        assert!(PatchMe { email: None }.validate().is_ok());
    }

    #[tokio::test]
    async fn empty_credentials_are_rejected_before_database_or_ldap_access() {
        for (email, password) in [("", ""), ("fixture-user", ""), ("  ", "fixture-password")] {
            let result = login(
                state(),
                Json(AuthBody {
                    email: email.into(),
                    password: password.into(),
                }),
            )
            .await;
            assert!(matches!(result, Err((StatusCode::UNAUTHORIZED, _))));
        }
    }

    #[tokio::test]
    async fn public_registration_remains_disabled() {
        let result = register(
            state(),
            Json(AuthBody {
                email: "fixture-user".into(),
                password: "fixture-password".into(),
            }),
        )
        .await;
        assert!(matches!(result, Err((StatusCode::GONE, _))));
    }

    #[test]
    fn username_login_field_is_supported_without_an_email_requirement() {
        let body: AuthBody = serde_json::from_value(
            json!({"username":"fixture-admin","password":"fixture-password"}),
        )
        .unwrap();
        assert_eq!(body.email, "fixture-admin");
    }
}
