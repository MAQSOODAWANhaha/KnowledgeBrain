//! Project-owned HTTP adapter for the independent Python tender workflow.
use crate::AppState;
use crate::err::{ErrorBody, fail, not_found, validation};
use crate::routes::actor_from;
use crate::tender_state::ProjectStatus;
use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

mod bridge;
mod projects;
mod sources;
mod workbench;
pub(crate) use bridge::bridge;
use projects::*;
use sources::*;
#[cfg(test)]
use workbench::bind_coverage_version;

pub(crate) type ApiErr = (StatusCode, Json<ErrorBody>);

#[cfg(test)]
#[path = "tender_replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
#[path = "tender_recovery_tests.rs"]
mod recovery_tests;

// The production pool is process-wide. Database tests must keep the runtime
// that drives those connections alive across individual test functions too.
#[cfg(test)]
pub(crate) fn test_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    })
}

pub(crate) fn pg_error(error: sqlx::Error) -> ApiErr {
    tracing::error!(kind = %error.as_database_error().map(|e| e.code().unwrap_or_default()).unwrap_or_default(), "Tender database operation failed");
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "TENDER_STORAGE_UNAVAILABLE",
        "招标数据暂不可用，请重试；部署时须完成对应迁移",
    )
}

async fn user(headers: &HeaderMap, state: &AppState) -> Result<Uuid, ApiErr> {
    Ok(actor_from(headers, state).await?.user_id())
}

pub(crate) async fn require_project(
    headers: &HeaderMap,
    state: &AppState,
    project: Uuid,
) -> Result<(PgPool, Uuid), ApiErr> {
    let owner = user(headers, state).await?;
    let pool = platform::connect().await.map_err(pg_error)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tender_projects WHERE id=$1 AND owner_user_id=$2)",
    )
    .bind(project)
    .bind(owner)
    .fetch_one(&pool)
    .await
    .map_err(pg_error)?;
    if !exists {
        return Err(not_found("tender project"));
    }
    Ok((pool, owner))
}

pub(crate) async fn lock_open_project(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    project: Uuid,
    owner: Uuid,
) -> Result<(), ApiErr> {
    let status: Option<ProjectStatus> = sqlx::query_scalar(
        "SELECT status FROM tender_projects WHERE id=$1 AND owner_user_id=$2 FOR UPDATE",
    )
    .bind(project)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await
    .map_err(pg_error)?;
    match status {
        Some(ProjectStatus::Open) => Ok(()),
        Some(ProjectStatus::Ended) => Err(fail(
            StatusCode::CONFLICT,
            "PROJECT_ENDED",
            "已结束的项目不可修改",
        )),
        None => Err(not_found("tender project")),
    }
}

fn request_key(headers: &HeaderMap) -> Result<String, ApiErr> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| (33..=126).contains(&b)) {
        return Err(validation(
            "Idempotency-Key must contain 1-128 printable non-space characters",
        ));
    }
    Ok(key.to_owned())
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v3/tender-projects",
            get(list_projects).post(create_project),
        )
        .route(
            "/api/v3/tender-projects/{project}",
            get(project).patch(patch_project),
        )
        .route(
            "/api/v3/tender-projects/{project}/workbench",
            get(workbench::workbench),
        )
        .route(
            "/api/v3/tender-projects/{project}/documents",
            get(documents).post(upload),
        )
        .route(
            "/api/v3/tender-projects/{project}/documents/{document}/download",
            get(download_document),
        )
        .route(
            "/api/v3/tender-projects/{project}/documents/{document}/source/retry",
            post(retry_document_source),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis",
            get(analysis_status).post(analysis_start),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis/review",
            get(analysis_review),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis/confirm",
            post(analysis_confirm),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis/correct",
            post(analysis_correct),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis/recovery",
            get(analysis_recovery),
        )
        .route(
            "/api/v3/tender-projects/{project}/analysis/retry",
            post(analysis_retry),
        )
        .route(
            "/api/v3/tender-projects/{project}/authoring",
            get(authoring_status).post(authoring_start),
        )
        .route(
            "/api/v3/tender-projects/{project}/outline",
            get(outline_status).put(outline_save),
        )
        .route(
            "/api/v3/tender-projects/{project}/outline/generate",
            post(outline_start),
        )
        .route(
            "/api/v3/tender-projects/{project}/outline/revisions",
            get(outline_history),
        )
        .route(
            "/api/v3/tender-projects/{project}/outline/revisions/{revision}",
            get(outline_revision),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/resume",
            post(resume),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/cancel",
            post(cancel),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/package",
            get(package),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/report",
            get(execution_report),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/pending/{gap_id}",
            put(update_pending_item),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/materials/{material}/original",
            get(material_original),
        )
        .route(
            "/api/v3/tender-projects/{project}/executions/{execution}/materials/{material}/text",
            get(workbench::material_text),
        )
}

fn encode_segment(value: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to String");
        }
    }
    encoded
}

fn material_original_url(project: Uuid, execution: &str, material: &str) -> String {
    format!(
        "/api/v3/tender-projects/{project}/executions/{}/materials/{}/original",
        encode_segment(execution),
        encode_segment(material),
    )
}

async fn status(
    state: AppState,
    headers: HeaderMap,
    id: Uuid,
    action: &str,
) -> Result<Json<Value>, ApiErr> {
    let (_, owner) = require_project(&headers, &state, id).await?;
    Ok(Json(bridge(id, owner, action, json!({}), vec![]).await?.0))
}
async fn start(
    state: AppState,
    headers: HeaderMap,
    id: Uuid,
    action: &str,
    mut body: Value,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    let (_, owner) = require_project(&headers, &state, id).await?;
    let object = body
        .as_object_mut()
        .ok_or_else(|| validation("body must be an object"))?;
    object.insert("request_key".into(), json!(request_key(&headers)?));
    Ok((
        StatusCode::ACCEPTED,
        Json(bridge(id, owner, action, body, vec![]).await?.0),
    ))
}

async fn analysis_status(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "analysis.status").await
}
async fn analysis_review(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "analysis.review").await
}
async fn analysis_confirm(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(s, h, id, "analysis.confirm", b).await
}
async fn analysis_correct(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(s, h, id, "analysis.correct", b).await
}
async fn analysis_recovery(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "analysis.recovery").await
}
async fn analysis_retry(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(s, h, id, "analysis.retry", b).await
}
async fn outline_history(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "outline.history").await
}
async fn outline_revision(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, revision)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiErr> {
    let (_, owner) = require_project(&h, &s, id).await?;
    Ok(Json(
        bridge(
            id,
            owner,
            "outline.detail",
            json!({"revision_id": revision}),
            vec![],
        )
        .await?
        .0,
    ))
}
async fn authoring_status(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "authoring.status").await
}
async fn outline_status(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    status(s, h, id, "outline.status").await
}
async fn outline_start(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(s, h, id, "outline.start", b).await
}
async fn outline_save(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    Ok(start(s, h, id, "outline.save", b).await?.1)
}
async fn analysis_start(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(s, h, id, "analysis.start", b).await
}
async fn authoring_start(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    let (pool, owner) = require_project(&h, &s, id).await?;
    admit_authoring_start(&pool, owner, id, &request_key(&h)?, &b).await?;
    start(s, h, id, "authoring.start", b).await
}

fn document_execution_id(project: Uuid, key: &str) -> String {
    // Same canonical UTF-8 JSON as Python web._request_key, then its job prefix.
    let request = json!({"key": key, "project_id": project});
    let bytes = serde_json::to_vec(&request).expect("string-only request identity is JSON");
    format!("web-document-{}", platform::sha256_hex(&bytes))
}

async fn admit_authoring_start(
    pool: &PgPool,
    owner: Uuid,
    project: Uuid,
    key: &str,
    body: &Value,
) -> Result<(), ApiErr> {
    let existing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tender_authoring_jobs WHERE project_id=$1 AND execution_id=$2)",
    )
    .bind(project)
    .bind(document_execution_id(project, key))
    .fetch_one(pool)
    .await
    .map_err(pg_error)?;
    if !existing {
        crate::tender_knowledge::validate_request(pool, owner, body).await?;
    }
    // Existing jobs still pass through Python's immutable request comparison.
    // The worker independently checks current knowledge access when it reads.
    Ok(())
}
async fn resume(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, execution)): Path<(Uuid, String)>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(
        s,
        h,
        id,
        "authoring.resume",
        json!({"execution_id":execution}),
    )
    .await
}
async fn cancel(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, execution)): Path<(Uuid, String)>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    start(
        s,
        h,
        id,
        "authoring.cancel",
        json!({"execution_id":execution}),
    )
    .await
}
async fn execution_report(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, execution)): Path<(Uuid, String)>,
) -> Result<Json<Value>, ApiErr> {
    let (_, owner) = require_project(&h, &s, id).await?;
    Ok(Json(
        bridge(
            id,
            owner,
            "authoring.report",
            json!({"execution_id": execution}),
            vec![],
        )
        .await?
        .0,
    ))
}

async fn update_pending_item(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, execution, gap_id)): Path<(Uuid, String, String)>,
    Json(mut body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let (_, owner) = require_project(&h, &s, id).await?;
    let object = body
        .as_object_mut()
        .ok_or_else(|| validation("body must be an object"))?;
    object.insert("execution_id".into(), json!(execution));
    object.insert("gap_id".into(), json!(gap_id));
    Ok(Json(
        bridge(id, owner, "authoring.pending.update", body, vec![])
            .await?
            .0,
    ))
}
async fn package(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((id, execution)): Path<(Uuid, String)>,
) -> Result<Response, ApiErr> {
    let (_, owner) = require_project(&h, &s, id).await?;
    let (_, bytes) = bridge(
        id,
        owner,
        "artifact.get",
        json!({"execution_id":execution,"kind":"package"}),
        vec![],
    )
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"tender-package.zip\"",
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn material_original(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project, execution, material)): Path<(Uuid, String, String)>,
) -> Result<Response, ApiErr> {
    let (pool, owner) = require_project(&headers, &state, project).await?;
    let (metadata, bytes) = bridge(
        project,
        owner,
        "material.original",
        json!({"execution_id":execution,"material_id":material}),
        vec![],
    )
    .await?;
    let bytes = if let Some(identity) = metadata.get("selected_original") {
        let original = serde_json::from_value(identity.clone())
            .map_err(|_| not_found("selected knowledge document"))?;
        crate::tender_knowledge::read_selected_original(&pool, &execution, owner, original).await?
    } else {
        bytes
    };
    let media = metadata["media_type"]
        .as_str()
        .unwrap_or("application/octet-stream");
    let name = metadata["file_name"]
        .as_str()
        .unwrap_or("material-original");
    Ok((
        [
            (header::CONTENT_TYPE, media.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename*=UTF-8''{}", encode_segment(name)),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn execution_report_requires_project_authentication() {
        use tower::ServiceExt;
        let state = AppState {
            jwt_secret: "synthetic-report-secret".into(),
            bootstrap_key: String::new(),
        };
        let uri = format!(
            "/api/v3/tender-projects/{}/executions/web-document-a/report",
            Uuid::new_v4()
        );
        let response = router()
            .with_state(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn pending_item_update_requires_project_authentication() {
        use tower::ServiceExt;
        let state = AppState {
            jwt_secret: "synthetic-pending-secret".into(),
            bootstrap_key: String::new(),
        };
        let uri = format!(
            "/api/v3/tender-projects/{}/executions/web-document-a/pending/gap-1",
            Uuid::new_v4()
        );
        let response = router()
            .with_state(state)
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::PUT)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(r#"{"status":"resolved"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn coverage_is_bound_to_the_generated_word_identity_not_its_manual_descendant() {
        let mut value = json!({
            "context_execution_id":"document-1",
            "coverage":{"state":"draft","pending":0,"unreviewed":0,"headline":"草稿已生成"},
            "current_docx":{"id":"manual-2","source":"manual","execution_id":"document-1","sha256":"b".repeat(64)},
            "context_word":{"id":"generated-1","source":"generated","execution_id":"document-1","sha256":"a".repeat(64)}
        });
        bind_coverage_version(value.as_object_mut().unwrap());
        assert_eq!(
            value["coverage"]["applies_to"],
            json!({
                "execution_id":"document-1","version_id":"generated-1","docx_sha256":"a".repeat(64)
            })
        );
        assert_eq!(value["current_docx"]["id"], "manual-2");
        assert_eq!(value["coverage"]["pending"], 0);
    }

    #[test]
    fn coverage_without_a_matching_generated_word_is_unknown() {
        for versions in [
            json!([]),
            json!([
                {"id":"manual-1","source":"manual","execution_id":"document-1","sha256":"a".repeat(64)},
                {"id":"other-1","source":"generated","execution_id":"document-2","sha256":"a".repeat(64)}
            ]),
        ] {
            let mut value = json!({"context_execution_id":"document-1", "versions":versions,
                "coverage":{"state":"draft","pending":0,"unreviewed":0,"headline":"旧结论",
                    "applies_to":{"version_id":"stale"}}});
            bind_coverage_version(value.as_object_mut().unwrap());
            assert_eq!(
                value["coverage"],
                json!({
                    "state":"unknown","pending":null,"unreviewed":null,"headline":"覆盖未知"
                })
            );
        }
    }

    #[test]
    fn project_patch_rejects_unknown_status() {
        assert!(serde_json::from_value::<PatchProject>(json!({"status":"pending"})).is_err());
        assert_eq!(
            serde_json::from_value::<PatchProject>(json!({"status":"ended"}))
                .unwrap()
                .status,
            Some(ProjectStatus::Ended)
        );
    }
    use axum::body::Body;
    use tower::ServiceExt;

    #[tokio::test]
    async fn tender_routes_authenticate_before_database_or_bridge_access() {
        let state = AppState {
            jwt_secret: "tender-test-secret".into(),
            bootstrap_key: String::new(),
        };
        for path in [
            "/api/v3/tender-projects".to_owned(),
            format!("/api/v3/tender-projects/{}/workbench", Uuid::new_v4()),
            format!("/api/v3/tender-projects/{}/outline", Uuid::new_v4()),
            format!("/api/v3/tender-projects/{}/documents", Uuid::new_v4()),
            material_original_url(Uuid::new_v4(), "execution", "material"),
        ] {
            let response = router()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn outline_mutations_authenticate_before_bridge_access() {
        let state = AppState {
            jwt_secret: "tender-test-secret".into(),
            bootstrap_key: String::new(),
        };
        for (method, suffix) in [
            ("POST", "outline/generate"),
            ("PUT", "outline"),
            ("GET", "outline/revisions"),
            ("GET", "analysis/review"),
            ("POST", "analysis/confirm"),
            ("POST", "analysis/correct"),
        ] {
            let response = router()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!(
                            "/api/v3/tender-projects/{}/{suffix}",
                            Uuid::new_v4()
                        ))
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[test]
    fn idempotency_keys_and_upload_names_are_explicit() {
        let mut headers = HeaderMap::new();
        assert!(request_key(&headers).is_err());
        headers.insert("idempotency-key", "repeat-1".parse().unwrap());
        assert_eq!(request_key(&headers).unwrap(), "repeat-1");
        assert_eq!(file_media_type("招标.PDF"), Some("application/pdf"));
        assert!(file_media_type("run.sh").is_none());
    }

    #[test]
    fn material_identifiers_remain_single_url_segments() {
        let project = Uuid::new_v4();
        assert_eq!(
            material_original_url(project, "execution/one", "材料:#?%/1"),
            format!(
                "/api/v3/tender-projects/{project}/executions/execution%2Fone/materials/%E6%9D%90%E6%96%99%3A%23%3F%25%2F1/original"
            )
        );
    }

    #[test]
    #[ignore = "requires the explicitly isolated KB_TENDER_WEB_TEST_DATABASE_URL database"]
    fn project_http_permissions_and_retries_use_the_real_catalog() {
        test_runtime().block_on(async {
            let isolated = std::env::var("KB_TENDER_WEB_TEST_DATABASE_URL")
                .expect("dedicated test database required");
            assert_eq!(std::env::var("DATABASE_URL").unwrap(), isolated);
            assert!(isolated.contains("/knowledgebrain_test_tender_web"));
            let pool = platform::connect().await.unwrap();
            let owner = Uuid::new_v4();
            let outsider = Uuid::new_v4();
            for id in [owner, outsider] {
                sqlx::query("INSERT INTO platform_users(id,email) VALUES($1,$2)")
                    .bind(id)
                    .bind(format!("web-test-{id}@example.invalid"))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let state = AppState {
                jwt_secret: "isolated-http-test-secret".into(),
                bootstrap_key: String::new(),
            };
            let owner_token = platform::issue_jwt(owner, &state.jwt_secret).unwrap();
            let outsider_token = platform::issue_jwt(outsider, &state.jwt_secret).unwrap();
            let app = crate::router_with(state);
            let key = Uuid::new_v4().to_string();
            async fn send(
                app: Router,
                method: &str,
                path: &str,
                token: &str,
                key: &str,
                body: Value,
            ) -> (StatusCode, Value) {
                let response = app
                    .oneshot(
                        axum::http::Request::builder()
                            .method(method)
                            .uri(path)
                            .header("authorization", format!("Bearer {token}"))
                            .header("idempotency-key", key)
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                (status, serde_json::from_slice(&bytes).unwrap())
            }
            let (code, created) = send(
                app.clone(),
                "POST",
                "/api/v3/tender-projects",
                &owner_token,
                &key,
                json!({"title":"HTTP真实项目"}),
            )
            .await;
            assert_eq!(code, StatusCode::CREATED, "{created}");
            let (_, replayed) = send(
                app.clone(),
                "POST",
                "/api/v3/tender-projects",
                &owner_token,
                &key,
                json!({"title":"HTTP真实项目"}),
            )
            .await;
            assert_eq!(created["id"], replayed["id"]);
            let (code, _) = send(
                app.clone(),
                "POST",
                "/api/v3/tender-projects",
                &owner_token,
                &key,
                json!({"title":"其他名称"}),
            )
            .await;
            assert_eq!(code, StatusCode::CONFLICT);
            let path = format!(
                "/api/v3/tender-projects/{}",
                created["id"].as_str().unwrap()
            );
            let (code, _) = send(app.clone(), "GET", &path, &outsider_token, &key, json!({})).await;
            assert_eq!(code, StatusCode::NOT_FOUND);
            let (code, list) = send(
                app.clone(),
                "GET",
                "/api/v3/tender-projects",
                &outsider_token,
                &key,
                json!({}),
            )
            .await;
            assert_eq!(code, StatusCode::OK);
            assert!(
                !list
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["id"] == created["id"])
            );
            let (code, ended) = send(
                app.clone(),
                "PATCH",
                &path,
                &owner_token,
                &key,
                json!({"status":"ended"}),
            )
            .await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(ended["status"], "ended");
            assert!(!ended["ended_at"].is_null());
            let before: i64 = sqlx::query_scalar("SELECT count(*) FROM platform_object_uploads")
                .fetch_one(&pool).await.unwrap();
            let body = "--fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"source.txt\"\r\nContent-Type: text/plain\r\n\r\nsource text\r\n--fixture--\r\n";
            let rejected = app.clone().oneshot(axum::http::Request::builder()
                .method("POST").uri(format!("{path}/documents"))
                .header("authorization", format!("Bearer {owner_token}"))
                .header("idempotency-key", "ended-upload")
                .header("content-type", "multipart/form-data; boundary=fixture")
                .body(Body::from(body)).unwrap()).await.unwrap();
            assert_eq!(rejected.status(), StatusCode::CONFLICT);
            let after: i64 = sqlx::query_scalar("SELECT count(*) FROM platform_object_uploads")
                .fetch_one(&pool).await.unwrap();
            assert_eq!(before, after, "ended projects must reject before object staging");
            let documents: i64 = sqlx::query_scalar("SELECT count(*) FROM tender_documents WHERE project_id=$1")
                .bind(Uuid::parse_str(created["id"].as_str().unwrap()).unwrap())
                .fetch_one(&pool).await.unwrap();
            assert_eq!(documents, 0);
            let (code, opened) = send(
                app,
                "PATCH",
                &path,
                &owner_token,
                &key,
                json!({"status":"open"}),
            )
            .await;
            assert_eq!(code, StatusCode::OK);
            assert!(opened["ended_at"].is_null());
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM tender_projects WHERE owner_user_id=$1")
                    .bind(owner)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(count, 1);
        });
    }

    #[test]
    #[ignore = "requires isolated PostgreSQL, authenticated bridge fixture and task-owned OBJECT_DIR"]
    fn upload_and_workbench_cross_the_authenticated_python_bridge() {
        test_runtime().block_on(async {
        let isolated = std::env::var("KB_TENDER_WEB_TEST_DATABASE_URL").unwrap();
        assert_eq!(std::env::var("DATABASE_URL").unwrap(), isolated);
        let database: sqlx::postgres::PgConnectOptions = isolated.parse().unwrap();
        assert_eq!(database.get_host(), "127.0.0.1");
        assert_eq!(database.get_database(), Some("knowledgebrain_test_tender_web"));
        assert!(
            std::env::var("DOCREADER_ADDR")
                .unwrap()
                .starts_with("127.0.0.1:")
        );
        let object_root = std::env::var("OBJECT_DIR").unwrap();
        assert!(object_root.contains("kb-tender-evidence/2026-10-27-web-integration")
            || object_root.contains("kb-tender-evidence/2026-10-28-outline-workbench/backend-bridge")
            || object_root.contains("kb-tender-evidence/2026-10-28-remaining-fixes/backend-bridge")
            || object_root.contains("kb-tender-evidence/2026-10-28-ui-edge-fixes/rust-local-objects")
            || object_root.contains("kb-tender-evidence/source-handoff-")
            || object_root.contains("kb-tender-evidence/architecture-closure-")
            || object_root.contains("kb-tender-evidence/word-history-directory-"));
        assert!(
            !platform::s3_configured(),
            "fixture uses a task-owned local object directory"
        );
        let pool = platform::connect().await.unwrap();
        let owner = Uuid::new_v4();
        let project = Uuid::new_v4();
        sqlx::query("INSERT INTO platform_users(id,email) VALUES($1,$2)")
            .bind(owner)
            .bind(format!("bridge-test-{owner}@example.invalid"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tender_projects(id,owner_user_id,title,status) VALUES($1,$2,'桥接验证','open')").bind(project).bind(owner).execute(&pool).await.unwrap();
        let state = AppState {
            jwt_secret: "isolated-bridge-http-test".into(),
            bootstrap_key: String::new(),
        };
        let token = platform::issue_jwt(owner, &state.jwt_secret).unwrap();
        let other_token = platform::issue_jwt(Uuid::new_v4(), &state.jwt_secret).unwrap();
        let app = crate::router_with(state);
        let key = Uuid::new_v4().to_string();
        let content = "企业资料仅为来源，不代表满足招标要求。";
        let path = format!("/api/v3/tender-projects/{project}");
        async fn upload_request(
            app: Router,
            path: &str,
            token: &str,
            key: &str,
            content: &str,
        ) -> (StatusCode, Value) {
            let body = format!(
                "--tender-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"source.txt\"\r\nContent-Type: text/plain\r\n\r\n{content}\r\n--tender-fixture--\r\n"
            );
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("{path}/documents"))
                        .header("authorization", format!("Bearer {token}"))
                        .header("idempotency-key", key)
                        .header(
                            "content-type",
                            "multipart/form-data; boundary=tender-fixture",
                        )
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        async fn request_json(app: Router, method: &str, uri: &str, token: &str, body: Option<Value>) -> (StatusCode, Value) {
            let response = app.oneshot(axum::http::Request::builder().method(method).uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .header("idempotency-key", format!("bridge-http-{method}"))
                .header("content-type", "application/json")
                .body(Body::from(body.map(|value| value.to_string()).unwrap_or_default())).unwrap()).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        sqlx::query("ALTER TABLE tender_document_sources ADD CONSTRAINT test_source_handoff_fault CHECK (false) NOT VALID")
            .execute(&pool).await.unwrap();
        let (code, failure) = upload_request(app.clone(), &path, &token, &key, content).await;
        sqlx::query("ALTER TABLE tender_document_sources DROP CONSTRAINT test_source_handoff_fault")
            .execute(&pool).await.unwrap();
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{failure}");
        let (code, catalog) = request_json(app.clone(), "GET", &format!("{path}/documents"), &token, None).await;
        assert_eq!(code, StatusCode::OK, "{catalog}");
        let pending = &catalog.as_array().filter(|docs| docs.len() == 1).expect("one registered document")[0];
        assert_eq!(pending["source_status"], "failed");
        let (code, blocked) = request_json(app.clone(), "POST", &format!("{path}/outline/generate"), &token, Some(json!({}))).await;
        assert_eq!(code, StatusCode::CONFLICT, "{blocked}");
        assert_eq!(blocked["error"]["code"], "TENDER_SOURCE_HANDOFF_REQUIRED");
        let document_id = pending["id"].as_str().unwrap();
        let retry = format!("{path}/documents/{document_id}/source/retry");
        assert_eq!(request_json(app.clone(), "POST", &retry, &other_token, None).await.0, StatusCode::NOT_FOUND);
        let (code, doc) = request_json(app.clone(), "POST", &retry, &token, None).await;
        assert_eq!(code, StatusCode::OK, "{doc}");
        assert_eq!(doc["id"], document_id);
        assert_eq!(doc["source_status"], "ready");
        assert!(doc.get("kind").is_none());
        assert!(doc.get("role").is_none());
        let (code, replay) = upload_request(app.clone(), &path, &token, &key, content).await;
        assert_eq!(code, StatusCode::CREATED, "{replay}");
        assert_eq!(replay["id"], doc["id"]);
        assert_eq!(
            upload_request(app.clone(), &path, &token, &key, "different source")
                .await
                .0,
            StatusCode::CONFLICT
        );
        sqlx::query("UPDATE tender_projects SET status='ended',ended_at=now() WHERE id=$1")
            .bind(project).execute(&pool).await.unwrap();
        let (code, ended_replay) = upload_request(app.clone(), &path, &token, &key, content).await;
        assert_eq!(code, StatusCode::CREATED, "{ended_replay}");
        assert_eq!(ended_replay["id"], doc["id"]);
        assert_eq!(request_json(app.clone(), "POST", &retry, &token, None).await, (StatusCode::OK, doc.clone()));
        assert_eq!(upload_request(app.clone(), &path, &token, &key, "changed after ending").await.0,
                   StatusCode::CONFLICT);
        let (code, denied) = upload_request(app.clone(), &path, &token, "new-after-ending", content).await;
        assert_eq!(code, StatusCode::CONFLICT, "{denied}");
        assert_eq!(denied["error"]["code"], "PROJECT_ENDED");
        sqlx::query("UPDATE tender_projects SET status='open',ended_at=NULL WHERE id=$1")
            .bind(project).execute(&pool).await.unwrap();
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("{path}/workbench"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["project"]["id"], json!(project));
        assert_eq!(value["documents"][0]["source_status"], "ready");
        assert!(value["documents"][0].get("kind").is_none());
        assert!(value["documents"][0].get("role").is_none());
        assert!(value["analysis"].is_null());
        assert!(value["current_docx"].is_null());
        assert!(value.get("versions").is_none());
        assert!(value["latest_word_revision"].is_null());
        let history = format!("{path}/docx/versions");
        assert_eq!(request_json(app.clone(), "GET", &history, &token, None).await, (StatusCode::OK, json!([])));
        assert_eq!(request_json(app.clone(), "GET", &history, &other_token, None).await.0, StatusCode::NOT_FOUND);
        for (method, suffix, body, expected, expected_code) in [
            ("GET", "outline", None, StatusCode::OK, None),
            ("GET", "outline/revisions", None, StatusCode::OK, None),
            ("GET", "outline/revisions/00000000-0000-4000-8000-000000000000", None, StatusCode::NOT_FOUND, Some("OUTLINE_REVISION_NOT_FOUND")),
            ("GET", "analysis/review", None, StatusCode::OK, None),
            ("POST", "analysis/confirm", Some(json!({"run_id":"missing-analysis"})), StatusCode::NOT_FOUND, Some("ANALYSIS_NOT_FOUND")),
            ("POST", "analysis/correct", Some(json!({"run_id":"missing-analysis"})), StatusCode::NOT_FOUND, Some("ANALYSIS_NOT_FOUND")),
            ("PUT", "outline", Some(json!({"expected_revision_id":null,"source_execution_id":"missing-outline","chapters":[]})), StatusCode::NOT_FOUND, Some("EXECUTION_NOT_FOUND")),
        ] {
            let (status, value) = request_json(app.clone(), method, &format!("{path}/{suffix}"), &token, body).await;
            assert_eq!(status,expected,"{method} {suffix}: {value}");
            if let Some(code) = expected_code {
                assert_eq!(value["error"]["code"],code,"{value}");
            } else {
                let expected = match suffix {
                    "outline/revisions" => json!({"revisions":[]}),
                    "analysis/review" => json!({"review":null}),
                    _ => json!({"draft":null,"candidate":null,"generation":null,"project_context_sources":null}),
                };
                assert_eq!(value, expected);
            }
        }
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(doc["download_url"].as_str().unwrap())
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()[..],
            content.as_bytes()
        );
        let documents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM tender_documents WHERE project_id=$1")
                .bind(project)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(documents, 1);
        let models:i64=sqlx::query_scalar("SELECT count(*) FROM tender_analysis_model_requests WHERE run_id IN (SELECT run_id FROM tender_project_analyses WHERE project_id=$1)").bind(project).fetch_one(&pool).await.unwrap();
        assert_eq!(models, 0);

        // Seed only immutable synthetic receipts; this exercises real material
        // authorization/bytes across HTTP and gRPC without invoking a model.
        let root = std::env::var("KB_TENDER_WEB_BRIDGE_ARTIFACT_ROOT").unwrap();
        assert!(root.contains("kb-tender-evidence/2026-10-27-web-integration/")
            || root.contains("kb-tender-evidence/2026-10-28-outline-workbench/backend-bridge/")
            || root.contains("kb-tender-evidence/2026-10-28-remaining-fixes/backend-bridge/")
            || root.contains("kb-tender-evidence/2026-10-28-ui-edge-fixes/bridge-http/")
            || root.contains("kb-tender-evidence/source-handoff-")
            || root.contains("kb-tender-evidence/architecture-closure-")
            || root.contains("kb-tender-evidence/word-history-directory-"));
        let original: Value = sqlx::query_scalar("SELECT original_ref FROM tender_document_sources WHERE document_id=$1")
            .bind(Uuid::parse_str(doc["id"].as_str().unwrap()).unwrap()).fetch_one(&pool).await.unwrap();
        let material_id = "资料/材料:#?%";
        let put_json = |value: Value| {
            let bytes = serde_json::to_vec(&value).unwrap();
            let digest = platform::sha256_hex(&bytes);
            let relative = format!("{}/{digest}", &digest[..2]);
            let file = std::path::Path::new(&root).join(&relative);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            if !file.exists() { std::fs::write(&file, &bytes).unwrap(); }
            assert_eq!(std::fs::read(file).unwrap(), bytes);
            json!({"sha256":digest,"relative_path":relative,"size":bytes.len(),"media_type":"application/json"})
        };
        let basis = put_json(json!({"materials":[
            {"material_id":material_id,"original_ref":original,"locator":{"file_name":"企业资料.txt"}},
            {"material_id":"text-only","text":"只有文字"}
        ]}));
        let docx_path = std::env::var("KB_TENDER_WEB_BRIDGE_DOCX_FIXTURE").expect("synthetic DOCX fixture");
        let docx = std::fs::read(docx_path).unwrap();
        let docx_sha = platform::sha256_hex(&docx);
        let docx_relative = format!("{}/{docx_sha}", &docx_sha[..2]);
        let docx_path = std::path::Path::new(&root).join(&docx_relative);
        std::fs::create_dir_all(docx_path.parent().unwrap()).unwrap();
        std::fs::write(&docx_path, &docx).unwrap();
        let docx_ref = json!({"sha256":docx_sha,"relative_path":docx_relative,"size":docx.len(),
            "media_type":"application/vnd.openxmlformats-officedocument.wordprocessingml.document"});
        let result = put_json(json!({"basis_ref":basis,"docx_ref":docx_ref,
            "outline_ref":put_json(json!({"chapters":[]})),"unit_refs":[],"gaps":[]}));
        let run = format!("http-material-{}", Uuid::new_v4());
        let execution = format!("material-execution-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO tender_analysis_runs(run_id,request_key) VALUES($1,$1)").bind(&run).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tender_project_analyses(run_id,project_id,request_key,source_only) VALUES($1,$2,$1,true)")
            .bind(&run).bind(project).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tender_authoring_executions(execution_id,authoring_input,execution_spec,status,result_ref) VALUES($1,'{}','{}','succeeded',$2)")
            .bind(&execution).bind(result).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tender_authoring_jobs(execution_id,project_id,run_id,payload,status) VALUES($1,$2,$3,'{}','succeeded')")
            .bind(&execution).bind(project).bind(&run).execute(&pool).await.unwrap();
        let workbench = format!("{path}/workbench");
        let (code, candidate) = request_json(app.clone(), "GET", &workbench, &token, None).await;
        assert_eq!(code, StatusCode::OK, "{candidate}");
        assert_eq!(candidate["generated_docx"], json!({"execution_id":execution,"sha256":docx_sha}));
        assert!(candidate["current_docx"].is_null());
        assert!(candidate.get("versions").is_none());
        let material_preview = candidate["materials"].as_array().unwrap().iter()
            .find(|entry| entry["material_id"] == "text-only").unwrap();
        assert!(material_preview.get("text").is_none());
        let text_url = material_preview["text_url"].as_str().unwrap();
        assert_eq!(request_json(app.clone(), "GET", text_url, &token, None).await,
                   (StatusCode::OK, json!({"text":"只有文字"})));
        let stamp = candidate["stamp"].as_str().unwrap();
        sqlx::query("UPDATE tender_authoring_executions SET updated_at=clock_timestamp() WHERE execution_id=$1")
            .bind(&execution).execute(&pool).await.unwrap();
        assert_eq!(request_json(app.clone(), "GET", &format!("{workbench}?stamp={stamp}"), &token, None).await,
                   (StatusCode::OK, json!({"unchanged":true,"stamp":stamp})));
        let import = format!("{path}/executions/{execution}/word/import");
        let (code, imported) = request_json(app.clone(), "POST", &import, &token, Some(json!({"sha256":docx_sha}))).await;
        assert_eq!(code, StatusCode::OK, "{imported}");
        assert_eq!(request_json(app.clone(), "POST", &import, &token, Some(json!({"sha256":docx_sha}))).await,
                   (StatusCode::OK, imported.clone()));
        let (code, saved) = request_json(app.clone(), "GET", &format!("{workbench}?stamp={stamp}"), &token, None).await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        assert_eq!(saved["current_docx"]["id"], imported["id"]);
        assert!(saved.get("generated_docx").is_none());
        assert!(saved.get("versions").is_none());
        assert_eq!(saved["latest_word_revision"], 1);
        assert_eq!(saved["context_word"]["id"], imported["id"]);
        assert_eq!(request_json(app.clone(), "POST", &import, &token, Some(json!({"sha256":"a".repeat(64)}))).await.0,
                   StatusCode::CONFLICT);
        let imported_id: Uuid = imported["id"].as_str().unwrap().parse().unwrap();
        let manual = Uuid::new_v4();
        sqlx::query("INSERT INTO tender_draft_versions(id,project_id,execution_id,round_id,revision,source,parent_version_id,
                   object_ref,content_sha256,byte_length,outline,created_by_user_id)
                   SELECT $2,project_id,execution_id,round_id,revision+1,'manual',id,
                          object_ref,content_sha256,byte_length,outline,created_by_user_id FROM tender_draft_versions WHERE id=$1")
            .bind(imported_id).bind(manual).execute(&pool).await.unwrap();
        sqlx::query("UPDATE tender_draft_state SET version_id=$2 WHERE project_id=$1")
            .bind(project).bind(manual).execute(&pool).await.unwrap();
        let next = format!("new-generation-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO tender_authoring_executions(execution_id,authoring_input,execution_spec,status,result_ref)
                     SELECT $2,authoring_input,execution_spec,status,result_ref FROM tender_authoring_executions WHERE execution_id=$1")
            .bind(&execution).bind(&next).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tender_authoring_jobs(execution_id,project_id,run_id,payload,status)
                     VALUES($1,$2,$3,'{}','succeeded')")
            .bind(&next).bind(project).bind(&run).execute(&pool).await.unwrap();
        let (code, new_word) = request_json(app.clone(), "POST", &format!("{path}/executions/{next}/word/import"),
            &token, Some(json!({"sha256":docx_sha}))).await;
        assert_eq!(code, StatusCode::OK, "{new_word}");
        let (_, saved) = request_json(app.clone(), "GET", &workbench, &token, None).await;
        assert_eq!(saved["current_docx"]["id"], json!(manual));
        assert!(saved.get("versions").is_none());
        assert_eq!(saved["latest_word_revision"], 3);
        assert_eq!(saved["word_candidates"][0]["id"], new_word["id"]);
        assert_eq!(saved["context_word"]["id"], imported["id"]);
        assert_eq!(saved["artifacts"]["package_word_revision"], 3);
        let (code, versions) = request_json(app.clone(), "GET", &history, &token, None).await;
        assert_eq!(code, StatusCode::OK);
        let ids: Vec<_> = versions.as_array().unwrap().iter().map(|version| version["id"].clone()).collect();
        assert_eq!(ids, vec![new_word["id"].clone(), json!(manual), imported["id"].clone()]);
        assert_eq!(versions[0]["download_url"], format!("{path}/docx/versions/{}/download", new_word["id"].as_str().unwrap()));
        for (material, status) in [(material_id,StatusCode::OK),("unknown",StatusCode::NOT_FOUND),("text-only",StatusCode::CONFLICT)] {
            let response=app.clone().oneshot(axum::http::Request::builder()
                .uri(material_original_url(project,&execution,material))
                .header("authorization",format!("Bearer {token}"))
                .body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(),status);
            if status==StatusCode::OK {
                assert_eq!(response.headers()[header::CONTENT_TYPE],"text/plain");
                assert!(response.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().contains("filename*=UTF-8''"));
                assert_eq!(&axum::body::to_bytes(response.into_body(),1024*1024).await.unwrap()[..],content.as_bytes());
            }
        }
        let outline_execution = format!("outline-execution-{}",Uuid::new_v4());
        let outline_input = json!({"schema_version":2,"run_id":run,"source_version":1,"domain_revision":1});
        let outline_ref = put_json(json!({"schema_version":2,"authoring_input":outline_input,"issues":[],
            "chapters":[{"chapter_id":"chapter-1","title":"原始方案","targets":[],"children":[]}]}));
        sqlx::query("INSERT INTO tender_authoring_executions(execution_id,authoring_input,execution_spec,status,result_ref) VALUES($1,$2,'{}','succeeded',$3)")
            .bind(&outline_execution).bind(&outline_input).bind(outline_ref).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tender_authoring_jobs(execution_id,project_id,run_id,payload,status) VALUES($1,$2,$3,$4,'succeeded')")
            .bind(&outline_execution).bind(project).bind(&run).bind(json!({"operation":"outline"})).execute(&pool).await.unwrap();
        let edit = json!({"expected_revision_id":null,"source_execution_id":outline_execution,
            "chapters":[{"chapter_id":"chapter-1","title":"人工编排方案","children":[]}]});
        let mut different_edit=edit.clone();
        different_edit["chapters"]=json!([]);
        let mut revision = None;
        for (key,body,expected,expected_code) in [
            ("save-outline",edit.clone(),StatusCode::OK,None),
            ("save-outline",edit.clone(),StatusCode::OK,None),
            ("save-outline",different_edit,StatusCode::CONFLICT,Some("REQUEST_CONFLICT")),
            ("save-stale-outline",edit,StatusCode::CONFLICT,Some("OUTLINE_REVISION_CONFLICT")),
        ] {
            let response=app.clone().oneshot(axum::http::Request::builder().method("PUT")
                .uri(format!("{path}/outline")).header("authorization",format!("Bearer {token}"))
                .header("idempotency-key",key).header("content-type","application/json")
                .body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let status=response.status();
            let value:Value=serde_json::from_slice(&axum::body::to_bytes(response.into_body(),1024*1024).await.unwrap()).unwrap();
            assert_eq!(status,expected,"{value}");
            if let Some(code)=expected_code {
                assert_eq!(value["error"]["code"],code,"{value}");
            } else {
                assert_eq!(value["draft"]["outline"]["chapters"][0]["title"],"人工编排方案");
                if let Some(previous)=&revision {assert_eq!(&value["draft"]["revision_id"],previous);}
                revision=Some(value["draft"]["revision_id"].clone());
            }
        }
        });
    }
}
