use super::{
    ApiErr, bridge, document_values, encode_segment, material_original_url, pg_error,
    project_value, require_project,
};
use crate::AppState;
use crate::err::fail;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Default, Deserialize)]
pub(super) struct WorkbenchQuery {
    stamp: Option<String>,
}

async fn workbench_stamp(pool: &PgPool, project: Uuid) -> Result<(String, Option<i64>), ApiErr> {
    let (state, latest_revision): (String, Option<i64>) = sqlx::query_as(
        "WITH latest_analysis AS (
             SELECT r.run_id,r.source_version,r.domain_revision,r.status,r.epoch,r.checklist_digest
             FROM tender_project_analyses p JOIN tender_analysis_runs r USING (run_id)
             WHERE p.project_id=$1 AND NOT p.source_only ORDER BY p.created_at DESC,p.run_id DESC LIMIT 1
         ), document_jobs AS (
             SELECT j.execution_id,j.status,j.updated_at,j.created_at,e.status AS execution_status,e.epoch
             FROM tender_authoring_jobs j LEFT JOIN tender_authoring_executions e USING (execution_id)
             WHERE j.project_id=$1 AND COALESCE(j.payload->>'operation','document')='document'
         ), word_revision AS (
             SELECT max(revision) AS revision FROM tender_draft_versions WHERE project_id=$1
         )
         SELECT jsonb_build_array(
             (SELECT jsonb_build_array(title,status,ended_at) FROM tender_projects WHERE id=$1),
             (SELECT jsonb_build_array(count(*),max(created_at),max(source_handoff_failed_at))
                FROM tender_documents WHERE project_id=$1),
             (SELECT max(created_at) FROM tender_document_sources WHERE project_id=$1),
             (SELECT to_jsonb(a) FROM latest_analysis a),
             (SELECT max(r.committed_at) FROM tender_analysis_artifacts r JOIN latest_analysis a USING(run_id,source_version)
                WHERE r.domain_revision IN (0,a.domain_revision)),
             (SELECT greatest(max(m.created_at),max(m.sent_at),max(m.finished_at))
                FROM tender_analysis_model_requests m JOIN latest_analysis a USING(run_id,source_version,domain_revision)),
             (SELECT jsonb_agg(to_jsonb(j) ORDER BY j.execution_id) FROM document_jobs j),
             (SELECT jsonb_array_length(receipts) FROM tender_authoring_executions
                WHERE execution_id=(SELECT execution_id FROM document_jobs ORDER BY created_at DESC,execution_id DESC LIMIT 1)),
             (SELECT greatest(max(m.created_at),max(m.sent_at),max(m.finished_at))
                FROM tender_authoring_model_requests m
                WHERE execution_id=(SELECT execution_id FROM document_jobs ORDER BY created_at DESC,execution_id DESC LIMIT 1)),
             (SELECT to_jsonb(s) FROM tender_draft_state s WHERE project_id=$1),
             word_revision.revision,
             (SELECT max(updated_at) FROM tender_authoring_gap_dispositions WHERE project_id=$1)
         )::text,word_revision.revision FROM word_revision",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .map_err(pg_error)?;
    Ok((platform::sha256_hex(state.as_bytes()), latest_revision))
}

pub(super) async fn workbench(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<WorkbenchQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (pool, owner) = require_project(&headers, &state, id).await?;
    let (stamp, latest_revision) = workbench_stamp(&pool, id).await?;
    if query.stamp.as_deref() == Some(&stamp) {
        return Ok(Json(json!({"unchanged":true,"stamp":stamp})));
    }
    let current = crate::tender_editor::read_current(&pool, id).await?;
    let extra = json!({"defer_material_text":true, "execution_id":current.as_ref().and_then(|v| v.get("execution_id"))});
    let (mut value, _) = bridge(id, owner, "workbench", extra, vec![]).await?;
    let object = value.as_object_mut().ok_or_else(|| {
        fail(
            StatusCode::BAD_GATEWAY,
            "TENDER_BRIDGE_PROTOCOL",
            "无效工作台结果",
        )
    })?;
    object.insert("project".into(), project_value(&pool, id).await?);
    let catalog = document_values(&pool, id, None).await?;
    if let Some(existing) = object.get("documents").and_then(Value::as_array) {
        let documents: Vec<Value> = catalog
            .into_iter()
            .map(|mut row| {
                if let Some(meta) = existing
                    .iter()
                    .find(|meta| meta["document_id"] == row["id"] || meta["id"] == row["id"])
                {
                    for field in ["status", "issues"] {
                        if let Some(v) = meta.get(field) {
                            row[field] = v.clone();
                        }
                    }
                }
                row
            })
            .collect();
        object.insert("documents".into(), json!(documents));
    } else {
        object.insert("documents".into(), json!(catalog));
    }
    let context = object.get("context_execution_id").and_then(Value::as_str);
    let package = object
        .get("artifacts")
        .and_then(|value| value["execution_id"].as_str());
    let context_word = crate::tender_editor::generated_version(&pool, id, context).await?;
    let package_word = if package == context {
        context_word.clone()
    } else {
        crate::tender_editor::generated_version(&pool, id, package).await?
    };
    if let Some(word) = &package_word
        && object
            .get("generated_docx")
            .and_then(|candidate| candidate["execution_id"].as_str())
            == word["execution_id"].as_str()
    {
        object.remove("generated_docx");
    }
    if let Some(artifacts) = object.get_mut("artifacts").and_then(Value::as_object_mut)
        && let Some(word) = package_word
    {
        artifacts.insert("package_word_revision".into(), word["revision"].clone());
    }
    let candidates = crate::tender_editor::word_candidates(&pool, id).await?;
    object.insert("current_docx".into(), json!(current));
    object.insert("latest_word_revision".into(), json!(latest_revision));
    object.insert("word_candidates".into(), json!(candidates));
    object.insert("context_word".into(), json!(context_word));
    object.insert("stamp".into(), json!(stamp));
    bind_coverage_version(object);
    if let Some(current) = object
        .get_mut("current_docx")
        .and_then(Value::as_object_mut)
        && let Some(version) = current
            .get("id")
            .or_else(|| current.get("version_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    {
        current.insert(
            "download_url".into(),
            json!(format!(
                "/api/v3/tender-projects/{id}/docx/versions/{version}/download"
            )),
        );
    }
    if let Some(execution) = object
        .get("context_execution_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        && let Some(materials) = object.get_mut("materials").and_then(Value::as_array_mut)
    {
        for material in materials {
            if material["text_available"] == true
                && let Some(material_id) = material["material_id"].as_str()
            {
                material["text_url"] = json!(format!(
                    "/api/v3/tender-projects/{id}/executions/{}/materials/{}/text",
                    encode_segment(&execution),
                    encode_segment(material_id),
                ));
            }
            let locator = &material["locator"];
            let selected = locator["kind"] == "search_excerpt"
                && locator["source_sha256"].is_string()
                && locator["source_document_id"].is_string()
                && locator["source_document_id"] == locator["document_id"];
            if (material.get("original_ref").is_some_and(Value::is_object) || selected)
                && let Some(material_id) = material.get("material_id").and_then(Value::as_str)
            {
                material["original_url"] =
                    json!(material_original_url(id, &execution, material_id));
            }
        }
    }
    if let Some(execution) = object
        .get("artifacts")
        .and_then(|a| a.get("execution_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        && object
            .get("artifacts")
            .and_then(|a| a.get("package_available"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        object["artifacts"]["package_url"] = json!(format!(
            "/api/v3/tender-projects/{id}/executions/{execution}/package"
        ));
    }
    Ok(Json(value))
}

pub(super) async fn material_text(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((project, execution, material)): Path<(Uuid, String, String)>,
) -> Result<Json<Value>, ApiErr> {
    let (_, owner) = require_project(&headers, &state, project).await?;
    let (value, _) = bridge(
        project,
        owner,
        "material.text",
        json!({"execution_id":execution,"material_id":material}),
        vec![],
    )
    .await?;
    Ok(Json(value))
}

pub(super) fn bind_coverage_version(object: &mut serde_json::Map<String, Value>) {
    // Generated versions are immutable and unique per execution; manual and
    // recovered descendants retain its execution_id but have different content.
    let applies_to = object
        .get("context_execution_id")
        .and_then(Value::as_str)
        .and_then(|execution| {
            let version = object.get("context_word")?;
            if version["source"] != "generated" || version["execution_id"] != execution {
                return None;
            }
            Some(json!({
                "execution_id":execution,
                "version_id":version.get("id")?.as_str()?,
                "docx_sha256":version.get("sha256")?.as_str()?
            }))
        });
    let Some(coverage) = object.get_mut("coverage").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(identity) = applies_to {
        coverage.insert("applies_to".into(), identity);
    } else {
        *coverage =
            json!({"state":"unknown","pending":null,"unreviewed":null,"headline":"覆盖未知"})
                .as_object()
                .unwrap()
                .clone();
    }
}
