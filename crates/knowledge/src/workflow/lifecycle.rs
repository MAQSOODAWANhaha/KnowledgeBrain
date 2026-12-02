use sqlx::{PgConnection, Row};
use uuid::Uuid;

pub(crate) struct DocumentState {
    attempt: i32,
    parse_status: crate::ParseStatus,
    ready: bool,
    source_state: serde_json::Value,
}

/// Hold the document lock until its state change and durable obligations commit.
pub(crate) async fn capture_document_state(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<Option<DocumentState>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT attempt,parse_status,index_ready,jsonb_build_array(deleted_at,enable_status,index_ready,
            parse_status,summary_status,active_generation) AS source_state
         FROM knowledge_documents WHERE id=$1 FOR UPDATE",
    )
    .bind(document_id)
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        Ok(DocumentState {
            attempt: row.get("attempt"),
            parse_status: row.try_get("parse_status")?,
            ready: row.try_get("index_ready")?,
            source_state: row.get("source_state"),
        })
    })
    .transpose()
}

/// Business state changes own their queue obligations and derived-data cleanup.
/// `None` is the initial insert; callers must call this before committing.
pub(crate) async fn record_document_change(
    conn: &mut PgConnection,
    document_id: Uuid,
    before: Option<DocumentState>,
) -> Result<(), sqlx::Error> {
    let Some(after) = capture_document_state(conn, document_id).await? else {
        return Ok(());
    };
    let attempt_changed = before
        .as_ref()
        .is_some_and(|old| old.attempt != after.attempt);
    let terminal = matches!(
        after.parse_status,
        crate::ParseStatus::Cancelled | crate::ParseStatus::Deleting | crate::ParseStatus::Deleted
    );
    remember_published_generation(conn, document_id, before.as_ref(), &after).await?;
    if source_state_changed(before.as_ref(), &after) {
        enqueue_reconcile_outbox(conn, document_id).await?;
    }
    if attempt_changed || terminal {
        complete_nonreconcile_outbox(conn, document_id, after.attempt, terminal).await?;
    }
    if after.parse_status == crate::ParseStatus::Pending && (before.is_none() || attempt_changed) {
        enqueue_convert_outbox(conn, document_id).await?;
    }
    if wiki_pages_need_retraction(before.as_ref(), &after, attempt_changed, terminal) {
        retract_document_wiki_pages(conn, document_id).await?;
    }
    Ok(())
}

/// `active_generation` starts at 1 before any publication. Keep that successful
/// identity across a later failed or queued reparse.
async fn remember_published_generation(
    conn: &mut PgConnection,
    document_id: Uuid,
    before: Option<&DocumentState>,
    after: &DocumentState,
) -> Result<(), sqlx::Error> {
    let published = if after.ready && after.parse_status == crate::ParseStatus::Completed {
        Some(after.attempt)
    } else {
        before
            .filter(|old| old.ready && old.parse_status == crate::ParseStatus::Completed)
            .map(|old| old.attempt)
    };
    let Some(generation) = published else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO knowledge_job_receipts(document_id,attempt,job_key) VALUES($1,$2,'published') ON CONFLICT DO NOTHING",
    )
    .bind(document_id)
    .bind(generation)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn source_state_changed(before: Option<&DocumentState>, after: &DocumentState) -> bool {
    before.is_some_and(|old| old.source_state != after.source_state)
}

async fn enqueue_reconcile_outbox(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_job_outbox(document_id,product_version_id,attempt,job_key,payload)
             SELECT id,product_version_id,attempt,'reconcile','{\"kind\":\"reconcile\"}'::jsonb FROM knowledge_documents WHERE id=$1
             ON CONFLICT(document_id,attempt,job_key) DO UPDATE SET state='pending',deliveries=0,
                revision=knowledge_job_outbox.revision+1,next_delivery_at=now(),last_error=NULL",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A terminal document closes every non-reconcile job. An attempt change
/// closes only jobs that still name the previous attempt.
async fn complete_nonreconcile_outbox(
    conn: &mut PgConnection,
    document_id: Uuid,
    attempt: i32,
    terminal: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_job_outbox SET state='complete' WHERE document_id=$1
             AND job_key<>'reconcile' AND (attempt<>$2 OR $3)",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(terminal)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn enqueue_convert_outbox(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_job_outbox(document_id,product_version_id,attempt,job_key,payload)
             SELECT id,product_version_id,attempt,'convert',jsonb_build_object('kind','convert',
                'manual',document_kind='manual','passages',CASE WHEN jsonb_typeof(source_passages)='array'
                THEN source_passages ELSE '[]'::jsonb END) FROM knowledge_documents WHERE id=$1
             ON CONFLICT DO NOTHING",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `&&` binds tighter than `||`: a new attempt always retracts, while a
/// terminal status retracts only when that status itself changed.
fn wiki_pages_need_retraction(
    before: Option<&DocumentState>,
    after: &DocumentState,
    attempt_changed: bool,
    terminal: bool,
) -> bool {
    attempt_changed
        || (terminal && before.is_some_and(|old| old.parse_status != after.parse_status))
}

async fn retract_document_wiki_pages(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM knowledge_chunks chunk USING knowledge_wiki_pages page,knowledge_documents doc
             WHERE doc.id=$1 AND chunk.product_version_id=doc.product_version_id AND chunk.chunk_type='wiki_page'
             AND page.product_version_id=chunk.product_version_id AND page.slug=chunk.context_header
             AND (page.source_refs @> jsonb_build_array(doc.id::text) OR page.source_refs='[]'::jsonb)",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE knowledge_wiki_pages page SET status='draft',updated_at=now() FROM knowledge_documents doc
             WHERE doc.id=$1 AND page.product_version_id=doc.product_version_id
             AND (page.source_refs @> jsonb_build_array(doc.id::text) OR page.source_refs='[]'::jsonb)",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
