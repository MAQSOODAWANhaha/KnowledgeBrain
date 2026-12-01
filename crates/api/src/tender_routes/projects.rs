use super::*;

pub(super) async fn project_value(pool: &PgPool, id: Uuid) -> Result<Value, ApiErr> {
    let (mut value, status): (Value, ProjectStatus) = sqlx::query_as("SELECT jsonb_build_object('id',id,'title',title,'created_at',created_at,'ended_at',ended_at),status FROM tender_projects WHERE id=$1")
        .bind(id).fetch_optional(pool).await.map_err(pg_error)?.ok_or_else(|| not_found("tender project"))?;
    value["status"] = json!(status);
    Ok(value)
}

pub(super) async fn list_projects(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let owner = user(&headers, &state).await?;
    let pool = platform::connect().await.map_err(pg_error)?;
    let rows: Vec<(Value, ProjectStatus)> = sqlx::query_as("SELECT jsonb_build_object('id',id,'title',title,'created_at',created_at,'ended_at',ended_at),status FROM tender_projects WHERE owner_user_id=$1 ORDER BY created_at DESC,id")
        .bind(owner).fetch_all(&pool).await.map_err(pg_error)?;
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|(mut value, status)| {
            value["status"] = json!(status);
            value
        })
        .collect();
    Ok(Json(json!(rows)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateProject {
    title: String,
}

pub(super) async fn create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateProject>,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    let owner = user(&headers, &state).await?;
    let key = request_key(&headers)?;
    let title = body.title.trim();
    if title.is_empty() || title.len() > 1024 {
        return Err(validation("title must contain 1-1024 UTF-8 bytes"));
    }
    let id = Uuid::new_v5(&owner, format!("tender-project:{key}").as_bytes());
    let pool = platform::connect().await.map_err(pg_error)?;
    sqlx::query("INSERT INTO tender_projects(id,owner_user_id,title,status) VALUES($1,$2,$3,$4) ON CONFLICT(id) DO NOTHING")
        .bind(id).bind(owner).bind(title).bind(ProjectStatus::Open).execute(&pool).await.map_err(pg_error)?;
    let value = project_value(&pool, id).await?;
    if value["title"] != title {
        return Err(fail(
            StatusCode::CONFLICT,
            "IDEMPOTENCY_CONFLICT",
            "同一请求标识已用于另一项目名称",
        ));
    }
    Ok((StatusCode::CREATED, Json(value)))
}

pub(super) async fn project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    let (pool, _) = require_project(&headers, &state, id).await?;
    Ok(Json(project_value(&pool, id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PatchProject {
    title: Option<String>,
    pub(super) status: Option<ProjectStatus>,
}

pub(super) async fn patch_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchProject>,
) -> Result<Json<Value>, ApiErr> {
    let (pool, owner) = require_project(&headers, &state, id).await?;
    if body
        .title
        .as_ref()
        .is_some_and(|s| s.trim().is_empty() || s.len() > 1024)
    {
        return Err(validation("invalid project title or status"));
    }
    let mut tx = pool.begin().await.map_err(pg_error)?;
    if matches!(body.status, Some(ProjectStatus::Ended)) {
        let current: ProjectStatus = sqlx::query_scalar(
            "SELECT status FROM tender_projects WHERE id=$1 AND owner_user_id=$2 FOR UPDATE",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg_error)?
        .ok_or_else(|| not_found("tender project"))?;
        if current == ProjectStatus::Open {
            let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tender_draft_state WHERE project_id=$1 AND (session_id IS NOT NULL OR pending_save_id IS NOT NULL))")
                .bind(id).fetch_one(&mut *tx).await.map_err(pg_error)?;
            if active {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "PROJECT_HAS_ACTIVE_EDITOR",
                    "请先保存并关闭Word编辑会话，再结束项目。",
                ));
            }
        }
    }
    sqlx::query("UPDATE tender_projects SET title=COALESCE($2,title),status=COALESCE($3,status),ended_at=CASE WHEN $3='ended' THEN COALESCE(ended_at,now()) WHEN $3='open' THEN NULL ELSE ended_at END WHERE id=$1")
        .bind(id).bind(body.title.map(|s|s.trim().to_owned())).bind(body.status).execute(&mut *tx).await.map_err(pg_error)?;
    tx.commit().await.map_err(pg_error)?;
    Ok(Json(project_value(&pool, id).await?))
}
