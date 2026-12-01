use super::*;

pub(super) async fn document_values(
    pool: &PgPool,
    project: Uuid,
    document: Option<Uuid>,
) -> Result<Vec<Value>, ApiErr> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('id',d.id,'document_id',d.id,'file_name',d.file_name,'media_type',d.media_type,
            'byte_length',d.byte_length,'sha256',d.content_sha256,'created_at',d.created_at,
            'source_status',CASE WHEN s.document_id IS NOT NULL THEN 'ready'
                                 WHEN d.source_handoff_failed_at IS NOT NULL THEN 'failed' ELSE 'pending' END,
            'download_url','/api/v3/tender-projects/'||d.project_id::text||'/documents/'||d.id::text||'/download')
         FROM tender_documents d LEFT JOIN tender_document_sources s ON s.document_id=d.id AND s.project_id=d.project_id
         WHERE d.project_id=$1 AND ($2::uuid IS NULL OR d.id=$2) ORDER BY d.created_at,d.id",
    )
    .bind(project)
    .bind(document)
    .fetch_all(pool)
    .await
    .map_err(pg_error)
}

pub(super) async fn document_value(
    pool: &PgPool,
    project: Uuid,
    document: Uuid,
) -> Result<Value, ApiErr> {
    document_values(pool, project, Some(document))
        .await?
        .pop()
        .ok_or_else(|| not_found("document"))
}

pub(super) async fn documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiErr> {
    let (pool, _) = require_project(&headers, &state, id).await?;
    Ok(Json(json!(document_values(&pool, id, None).await?)))
}

pub(super) fn file_media_type(name: &str) -> Option<&'static str> {
    Some(
        match name.rsplit('.').next()?.to_ascii_lowercase().as_str() {
            "pdf" => "application/pdf",
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "doc" => "application/msword",
            "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "xls" => "application/vnd.ms-excel",
            "txt" => "text/plain",
            "md" => "text/markdown",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            _ => return None,
        },
    )
}

pub(super) async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    let (pool, owner) = require_project(&headers, &state, id).await?;
    let key = request_key(&headers)?;
    let mut file = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| validation("invalid multipart upload"))?
    {
        match field.name().unwrap_or("") {
            "file" if file.is_none() => {
                let name = field.file_name().unwrap_or("").to_owned();
                if name.is_empty() || name.len() > 1024 || name.contains(['/', '\\', '\r', '\n']) {
                    return Err(validation("invalid file name"));
                }
                let media = file_media_type(&name)
                    .ok_or_else(|| validation("unsupported tender file type"))?;
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|_| validation("could not read upload"))?
                    .to_vec();
                if bytes.is_empty()
                    || bytes.len() > platform::max_file_bytes().saturating_sub(65536)
                {
                    return Err(validation(
                        "file is empty or exceeds the transport size limit",
                    ));
                }
                file = Some((name, media, bytes));
            }
            _ => return Err(validation("unknown or duplicate upload field")),
        }
    }
    let (name, media, bytes) = file.ok_or_else(|| validation("one file is required"))?;
    let mut tx = pool.begin().await.map_err(pg_error)?;
    let project_status: ProjectStatus = sqlx::query_scalar(
        "SELECT status FROM tender_projects WHERE id=$1 AND owner_user_id=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_error)?
    .ok_or_else(|| not_found("tender project"))?;
    let document = Uuid::new_v5(&id, format!("document:{key}").as_bytes());
    let digest = platform::sha256_hex(&bytes);
    let object = platform::object_ref(&digest);
    let previous: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT d.content_sha256::text,d.file_name,s.document_id IS NOT NULL
         FROM tender_documents d LEFT JOIN tender_document_sources s ON s.document_id=d.id AND s.project_id=d.project_id
         WHERE d.id=$1 AND d.project_id=$2",
    )
    .bind(document)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_error)?;
    if let Some((sha, filename, ready)) = previous {
        if sha != digest || filename != name {
            return Err(fail(
                StatusCode::CONFLICT,
                "IDEMPOTENCY_CONFLICT",
                "同一请求标识已用于其他文件",
            ));
        }
        if ready {
            tx.commit().await.map_err(pg_error)?;
            return Ok((
                StatusCode::CREATED,
                Json(document_value(&pool, id, document).await?),
            ));
        }
    } else {
        if project_status != ProjectStatus::Open {
            return Err(fail(
                StatusCode::CONFLICT,
                "PROJECT_ENDED",
                "已结束的项目不可修改",
            ));
        }
        let staging = Uuid::new_v4();
        platform::stage_object_upload(
            &pool,
            staging,
            &object,
            &digest,
            media,
            bytes.len() as i64,
            Some(owner),
        )
        .await
        .map_err(pg_error)?;
        platform::write_blob_async(&digest, &bytes)
            .await
            .map_err(|_| {
                fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "OBJECT_WRITE_FAILED",
                    "原件保存失败；请使用相同请求标识重试",
                )
            })?;
        platform::publish_object_reference(
            &mut tx,
            Some(staging),
            &object,
            &digest,
            media,
            bytes.len() as i64,
            "bid_document",
            document,
            "source",
            Some(owner),
        )
        .await
        .map_err(pg_error)?;
        sqlx::query("INSERT INTO tender_documents(id,project_id,file_name,media_type,object_ref,content_sha256,byte_length) VALUES($1,$2,$3,$4,$5,$6,$7)")
            .bind(document).bind(id).bind(&name).bind(media).bind(&object).bind(&digest).bind(bytes.len() as i64)
            .execute(&mut *tx).await.map_err(pg_error)?;
    }
    tx.commit().await.map_err(pg_error)?;
    handoff_document_source(&pool, id, owner, document, bytes).await?;
    Ok((
        StatusCode::CREATED,
        Json(document_value(&pool, id, document).await?),
    ))
}

pub(super) async fn handoff_document_source(
    pool: &PgPool,
    project: Uuid,
    owner: Uuid,
    document: Uuid,
    bytes: Vec<u8>,
) -> Result<(), ApiErr> {
    let result = bridge(
        project,
        owner,
        "document.put",
        json!({"document_id":document}),
        bytes,
    )
    .await;
    if result.is_err() {
        sqlx::query(
            "UPDATE tender_documents d SET source_handoff_failed_at=now()
             WHERE d.id=$1 AND d.project_id=$2 AND NOT EXISTS (
                 SELECT 1 FROM tender_document_sources s WHERE s.document_id=d.id AND s.project_id=d.project_id
             )",
        )
        .bind(document)
        .bind(project)
        .execute(pool)
        .await
        .map_err(pg_error)?;
    }
    result.map(|_| ())
}

pub(super) async fn retry_document_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project, document)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiErr> {
    let (pool, owner) = require_project(&headers, &state, project).await?;
    let (digest, length, ready, status): (String, i64, bool, ProjectStatus) = sqlx::query_as(
        "SELECT d.content_sha256::text,d.byte_length,s.document_id IS NOT NULL,p.status
         FROM tender_documents d JOIN tender_projects p ON p.id=d.project_id
         LEFT JOIN tender_document_sources s ON s.document_id=d.id AND s.project_id=d.project_id
         WHERE d.id=$1 AND d.project_id=$2",
    )
    .bind(document)
    .bind(project)
    .fetch_optional(&pool)
    .await
    .map_err(pg_error)?
    .ok_or_else(|| not_found("document"))?;
    if !ready {
        if status != ProjectStatus::Open {
            return Err(fail(
                StatusCode::CONFLICT,
                "PROJECT_ENDED",
                "已结束的项目不可修改",
            ));
        }
        let object_error = || {
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "OBJECT_READ_FAILED",
                "无法读取已保存的原件，请重试交接",
            )
        };
        let length = usize::try_from(length)
            .ok()
            .filter(|length| {
                *length > 0 && *length <= platform::max_file_bytes().saturating_sub(65536)
            })
            .ok_or_else(object_error)?;
        let bytes = tokio::task::spawn_blocking(move || {
            let bytes = platform::read_blob_bounded(&digest, length).ok()?;
            (bytes.len() == length && platform::sha256_hex(&bytes) == digest).then_some(bytes)
        })
        .await
        .map_err(|_| object_error())?
        .ok_or_else(object_error)?;
        handoff_document_source(&pool, project, owner, document, bytes).await?;
    }
    Ok(Json(document_value(&pool, project, document).await?))
}

pub(super) async fn download_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, document)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiErr> {
    let (pool, _) = require_project(&headers, &state, id).await?;
    let row = sqlx::query(
        "SELECT content_sha256::text,media_type FROM tender_documents WHERE id=$1 AND project_id=$2",
    )
    .bind(document)
    .bind(id)
    .fetch_optional(&pool)
    .await
    .map_err(pg_error)?
    .ok_or_else(|| not_found("document"))?;
    let digest: String = row.get(0);
    let media: String = row.get(1);
    let bytes = tokio::task::spawn_blocking(move || platform::read_blob(&digest))
        .await
        .map_err(|_| not_found("document bytes"))?
        .map_err(|_| not_found("document bytes"))?;
    Ok((
        [
            (header::CONTENT_TYPE, media),
            (header::CONTENT_DISPOSITION, "attachment".into()),
        ],
        bytes,
    )
        .into_response())
}
