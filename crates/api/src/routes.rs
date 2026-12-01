use crate::err::{ErrorBody, fail, forbidden, not_found, validation};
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
use knowledge::maintenance::VersionScope;
use knowledge::{
    Document, ParseStatus, Product, ProductKind, ProductVersion, Tag, VersionStatus, Workspace,
};
use platform::{is_audio_type, is_image_type, is_valid_file_type, is_video};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use uuid::Uuid;

#[path = "http/identity.rs"]
mod identity;
pub(crate) use identity::{Actor, actor_from};
use identity::{
    create_api_key, delete_api_key, list_api_keys, login, me, patch_me, register, user_from,
};

#[path = "http/knowledge/catalog.rs"]
mod catalog;
use catalog::*;
#[path = "http/knowledge/documents.rs"]
mod documents;
#[path = "http/knowledge/maintenance.rs"]
mod maintenance;
use documents::*;
use maintenance::*;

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
