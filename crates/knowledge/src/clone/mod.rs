//! Atomic version cloning with durable follow-up obligations.

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneDiff {
    pub op: String,
    pub source_document_id: Option<Uuid>,
}

/// Immediate delivery hints; the SQL outbox durably retains every follow-up.
#[derive(Debug, Clone)]
pub struct FollowUp {
    pub task_type: &'static str,
    pub queue: &'static str,
    pub document_id: Uuid,
    pub product_version_id: Uuid,
    pub clone_keep: bool,
}

pub async fn run_clone(
    pool: &PgPool,
    source_version_id: Uuid,
    target_version_id: Uuid,
    diffs: &[CloneDiff],
    make_current: bool,
) -> Result<Vec<FollowUp>, String> {
    let schema_ready = crate::embeddings_schema_ready(pool)
        .await
        .map_err(|e| e.to_string())?;
    // No target document or enqueue obligation is visible until its source
    // metadata, object ownership and complete index are initialized.
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let started = begin_clone(&mut tx, source_version_id, target_version_id, schema_ready).await?;
    let sources = lock_clone_source_documents(&mut tx, source_version_id).await?;
    let staged = stage_clone_operations(
        &mut tx,
        CloneStage {
            sources: &sources,
            diffs,
            target_version_id,
            keep_copy: started.keep_copy,
        },
    )
    .await?;
    let mut follow = staged.follow;
    follow.extend(
        enqueue_cloned_wiki(
            &mut tx,
            source_version_id,
            target_version_id,
            &staged.kept_document_ids,
        )
        .await?,
    );
    activate_cloned_version(&mut tx, target_version_id, started.product_id, make_current).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(follow)
}

/// Target version marked `cloning`, plus whether published indexes may be copied.
struct StartedClone {
    product_id: Uuid,
    keep_copy: bool,
}

async fn begin_clone(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_version_id: Uuid,
    target_version_id: Uuid,
    schema_ready: bool,
) -> Result<StartedClone, String> {
    let product_id: Uuid = sqlx::query_scalar(
        "UPDATE knowledge_product_versions SET status = 'cloning', updated_at = now()
         WHERE id = $1 RETURNING product_id",
    )
    .bind(target_version_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let source_model = clone_embedding_model_id(&mut *tx, source_version_id).await?;
    let target_model = clone_embedding_model_id(&mut *tx, target_version_id).await?;
    Ok(StartedClone {
        product_id,
        keep_copy: source_model == target_model && schema_ready,
    })
}

/// Null is empty, so two unset embedding models still match.
async fn clone_embedding_model_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    version_id: Uuid,
) -> Result<String, String> {
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT embedding_model_id FROM knowledge_product_versions WHERE id = $1",
    )
    .bind(version_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(stored.unwrap_or_default())
}

/// Share-locks live source documents. Cancelled and deleting rows are omitted.
async fn lock_clone_source_documents(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_version_id: Uuid,
) -> Result<Vec<sqlx::postgres::PgRow>, String> {
    sqlx::query(
        "SELECT id, title, file_name, byte_length AS file_size, content_sha256 AS file_hash, object_ref,
                COALESCE(document_kind, 'file') AS doc_type, source_passages,
                COALESCE(description, '') AS description,
                COALESCE(summary_status, 'none') AS summary_status, process_overrides,
                CASE WHEN index_ready OR active_generation>1 OR EXISTS
                    (SELECT 1 FROM knowledge_job_receipts r WHERE r.document_id=knowledge_documents.id
                     AND r.attempt=active_generation AND r.job_key='published') THEN active_generation END AS published_generation
         FROM knowledge_documents WHERE product_version_id = $1 AND deleted_at IS NULL
           AND parse_status NOT IN ('cancelled','deleting','deleted')
         ORDER BY id FOR SHARE",
    )
    .bind(source_version_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())
}

/// Diffs applied to the locked source rows. An empty list keeps every source.
struct CloneStage<'a> {
    sources: &'a [sqlx::postgres::PgRow],
    diffs: &'a [CloneDiff],
    target_version_id: Uuid,
    keep_copy: bool,
}

struct StagedCloneBatch {
    follow: Vec<FollowUp>,
    kept_document_ids: Vec<Uuid>,
}

async fn stage_clone_operations(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    stage: CloneStage<'_>,
) -> Result<StagedCloneBatch, String> {
    let ops: Vec<CloneDiff> = if stage.diffs.is_empty() {
        stage
            .sources
            .iter()
            .map(|row| CloneDiff {
                op: "keep".into(),
                source_document_id: row.try_get("id").ok(),
            })
            .collect()
    } else {
        stage.diffs.to_vec()
    };
    let mut follow = Vec::new();
    let mut kept_document_ids = Vec::new();
    for diff in ops {
        if !matches!(diff.op.as_str(), "add" | "replace" | "keep") {
            continue;
        }
        let Some(source_document_id) = diff.source_document_id else {
            continue;
        };
        let Some(source) = stage
            .sources
            .iter()
            .find(|row| row.get::<Uuid, _>("id") == source_document_id)
        else {
            continue;
        };
        let staged = stage_cloned_document(
            tx,
            ClonedDocument {
                source,
                source_document_id,
                op: &diff.op,
                target_version_id: stage.target_version_id,
                keep_copy: stage.keep_copy,
            },
        )
        .await?;
        if let Some(document_id) = staged.kept_document_id {
            kept_document_ids.push(document_id);
        }
        follow.push(staged.follow_up);
    }
    Ok(StagedCloneBatch {
        follow,
        kept_document_ids,
    })
}

/// Wiki is source-set-derived data: never copy its storage-host chunks.
/// Rebuild it against the new target documents, with durable delivery in
/// this same initialization transaction.
async fn enqueue_cloned_wiki(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_version_id: Uuid,
    target_version_id: Uuid,
    kept_document_ids: &[Uuid],
) -> Result<Vec<FollowUp>, String> {
    if kept_document_ids.is_empty() {
        return Ok(Vec::new());
    }
    let source_had_wiki: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_wiki_pages WHERE product_version_id = $1)",
    )
    .bind(source_version_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if !source_had_wiki {
        return Ok(Vec::new());
    }
    let mut follow = Vec::new();
    for &document_id in kept_document_ids {
        crate::workflow::put_tx(
            tx,
            document_id,
            target_version_id,
            1,
            &crate::workflow::Work::Wiki,
        )
        .await
        .map_err(|e| e.to_string())?;
        follow.push(FollowUp {
            task_type: platform::TYPE_WIKI_INGEST,
            queue: platform::QUEUE_WIKI,
            document_id,
            product_version_id: target_version_id,
            clone_keep: false,
        });
    }
    Ok(follow)
}

async fn activate_cloned_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    target_version_id: Uuid,
    product_id: Uuid,
    make_current: bool,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE knowledge_product_versions SET status = 'active', updated_at = now() WHERE id = $1",
    )
    .bind(target_version_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if make_current {
        sqlx::query("UPDATE knowledge_products SET current_version_id = $1 WHERE id = $2")
            .bind(target_version_id)
            .bind(product_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

struct ClonedDocument<'a> {
    source: &'a sqlx::postgres::PgRow,
    source_document_id: Uuid,
    op: &'a str,
    target_version_id: Uuid,
    /// Source and target share an embedding model and the copy schema is ready.
    keep_copy: bool,
}

struct StagedCloneDocument {
    follow_up: FollowUp,
    /// Set when the published index was copied and wiki may be rebuilt.
    kept_document_id: Option<Uuid>,
}

/// Source row fields copied onto the new document.
struct ClonedDocumentInsert<'a> {
    document_id: Uuid,
    source: &'a sqlx::postgres::PgRow,
    op: &'a str,
    target_version_id: Uuid,
    /// True when a published generation is copied with its index.
    copy_keep: bool,
}

/// Published index copy and the postprocess job that renders it.
struct KeptClonePublish {
    document_id: Uuid,
    source_document_id: Uuid,
    target_version_id: Uuid,
    render_source: RenderSource,
}

async fn stage_cloned_document(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    document: ClonedDocument<'_>,
) -> Result<StagedCloneDocument, String> {
    let document_id = Uuid::new_v4();
    let render_source = kept_render_source(&document)?;
    let copy_keep = render_source.is_some();
    insert_cloned_document(
        tx,
        ClonedDocumentInsert {
            document_id,
            source: document.source,
            op: document.op,
            target_version_id: document.target_version_id,
            copy_keep,
        },
    )
    .await?;
    crate::workflow::record_document_change(&mut *tx, document_id, None)
        .await
        .map_err(|e| e.to_string())?;
    platform::register_knowledge_document_object_in_tx(
        &mut *tx,
        document_id,
        "application/octet-stream",
        &format!("knowledge-document:{document_id}"),
    )
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO knowledge_document_tags (document_id, tag_id)
         SELECT $1, tag_id FROM knowledge_document_tags WHERE document_id = $2",
    )
    .bind(document_id)
    .bind(document.source_document_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if let Some(render_source) = render_source {
        publish_kept_clone(
            tx,
            KeptClonePublish {
                document_id,
                source_document_id: document.source_document_id,
                target_version_id: document.target_version_id,
                render_source,
            },
        )
        .await?;
    }
    Ok(staged_clone_follow_up(
        document_id,
        document.target_version_id,
        copy_keep,
    ))
}

/// A keep reuses the published generation only when the embedding model matches.
fn kept_render_source(document: &ClonedDocument<'_>) -> Result<Option<RenderSource>, String> {
    let source_generation = document
        .source
        .try_get::<Option<i32>, _>("published_generation")
        .map_err(|e| e.to_string())?;
    Ok(source_generation
        .filter(|_| document.op == "keep" && document.keep_copy)
        .map(|generation| RenderSource {
            document_id: document.source_document_id,
            generation,
        }))
}

/// Keep copies start processing, bypassing the automatic Convert obligation.
/// Reparses start pending with their final source metadata so the trigger
/// captures the correct manual passages at insertion.
async fn insert_cloned_document(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    insert: ClonedDocumentInsert<'_>,
) -> Result<(), String> {
    let ClonedDocumentInsert {
        document_id,
        source,
        op,
        target_version_id,
        copy_keep,
    } = insert;
    let state = cloned_document_state(source, op, copy_keep)?;
    sqlx::query(
        "INSERT INTO knowledge_documents (
            id, product_version_id, title, parse_status, enable_status,
            file_name, byte_length, content_sha256, object_ref, document_kind, source_passages,
            description, summary_status, process_overrides
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
    )
    .bind(document_id)
    .bind(target_version_id)
    .bind(source.get::<String, _>("title"))
    .bind(state.parse_status)
    .bind(state.enable_status)
    .bind(source.get::<String, _>("file_name"))
    .bind(source.get::<i64, _>("file_size"))
    .bind(source.get::<String, _>("file_hash"))
    .bind(source.get::<String, _>("object_ref"))
    .bind(source.get::<String, _>("doc_type"))
    .bind(source.get::<Option<serde_json::Value>, _>("source_passages"))
    .bind(state.description)
    .bind(state.summary_status)
    .bind(state.process_overrides)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Index copies start processing and enabled, with the source description and
/// summary. A keep still copies process overrides when the index is not copied.
/// Other operations start pending and disabled, with an empty description,
/// no summary, and no overrides.
struct ClonedDocumentState {
    parse_status: &'static str,
    enable_status: &'static str,
    description: String,
    summary_status: crate::SummaryStatus,
    process_overrides: Option<serde_json::Value>,
}

fn cloned_document_state(
    source: &sqlx::postgres::PgRow,
    op: &str,
    copy_keep: bool,
) -> Result<ClonedDocumentState, String> {
    if !copy_keep {
        return Ok(ClonedDocumentState {
            parse_status: "pending",
            enable_status: "disabled",
            description: String::new(),
            summary_status: crate::SummaryStatus::None,
            process_overrides: kept_process_overrides(source, op),
        });
    }
    let description = source.get("description");
    let summary_status = source
        .try_get("summary_status")
        .map_err(|error| error.to_string())?;
    Ok(ClonedDocumentState {
        parse_status: "processing",
        enable_status: "enabled",
        description,
        summary_status,
        process_overrides: kept_process_overrides(source, op),
    })
}

/// Only a keep carries the source overrides. Add and replace start from none.
fn kept_process_overrides(source: &sqlx::postgres::PgRow, op: &str) -> Option<serde_json::Value> {
    if op == "keep" {
        source.get("process_overrides")
    } else {
        None
    }
}

async fn publish_kept_clone(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    publish: KeptClonePublish,
) -> Result<(), String> {
    let KeptClonePublish {
        document_id,
        source_document_id,
        target_version_id,
        render_source,
    } = publish;
    crate::catalog::copy_document_index_tx(
        &mut *tx,
        source_document_id,
        document_id,
        target_version_id,
    )
    .await
    .map_err(|e| e.to_string())?;
    crate::workflow::put_tx(
        &mut *tx,
        document_id,
        target_version_id,
        1,
        &crate::workflow::Work::Postprocess {
            clone_keep: true,
            render_source: Some(render_source),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Keep copies continue at postprocess. Reparses start document processing.
fn staged_clone_follow_up(
    document_id: Uuid,
    target_version_id: Uuid,
    copy_keep: bool,
) -> StagedCloneDocument {
    StagedCloneDocument {
        follow_up: FollowUp {
            task_type: if copy_keep {
                platform::TYPE_POST_PROCESS
            } else {
                platform::TYPE_DOCUMENT_PROCESS
            },
            queue: if copy_keep {
                platform::QUEUE_POSTPROCESS
            } else {
                platform::QUEUE_DEFAULT
            },
            document_id,
            product_version_id: target_version_id,
            clone_keep: copy_keep,
        },
        kept_document_id: copy_keep.then_some(document_id),
    }
}

/// Durable input to the clone's postprocess job, fixed in the index-copy transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderSource {
    pub document_id: Uuid,
    pub generation: i32,
}

/// Source rendering pinned by an index-copy clone, plus the target document
/// hash and kind that copy is checked against.
struct PinnedRenderSource {
    source: sqlx::types::Json<RenderSource>,
    content_sha256: String,
    document_kind: String,
}

/// Copy a pinned source rendering into this generation.
/// No pin is success: ordinary documents have nothing to copy.
/// `false` means the pin exists but the rendering cannot be copied.
pub(crate) async fn materialize_rendering(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<bool, String> {
    let Some(pinned) = pinned_render_source(tx, document_id, attempt).await? else {
        return Ok(true);
    };
    let PinnedRenderSource {
        source,
        content_sha256,
        document_kind,
    } = pinned;
    tokio::task::spawn_blocking(move || {
        copy_rendering(
            &content_sha256,
            source.0,
            document_id,
            attempt,
            &document_kind,
        )
    })
    .await
    .map_err(|error| error.to_string())?
}

/// The postprocess outbox pins `render_source` only for an index-copy clone.
async fn pinned_render_source(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<Option<PinnedRenderSource>, String> {
    let row: Option<(sqlx::types::Json<RenderSource>, String, String)> = sqlx::query_as(
        "SELECT o.payload->'render_source', d.content_sha256, d.document_kind
         FROM knowledge_job_outbox o
         JOIN knowledge_documents d ON d.id = o.document_id
         WHERE o.document_id = $1
           AND o.attempt = $2
           AND o.job_key = 'postprocess'
           AND o.payload ? 'render_source'",
    )
    .bind(document_id)
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    Ok(row.map(
        |(source, content_sha256, document_kind)| PinnedRenderSource {
            source,
            content_sha256,
            document_kind,
        },
    ))
}

/// Read both inputs before writing either target. A legacy missing rendering
/// schedules conversion from the registered original instead of a partial copy.
fn copy_rendering(
    digest: &str,
    source: RenderSource,
    target: Uuid,
    attempt: i32,
    kind: &str,
) -> Result<bool, String> {
    let source_prefix = format!("{digest}.{}.{}", source.document_id, source.generation);
    let target_prefix = format!("{digest}.{target}.{attempt}");
    let Some(markdown) = read_rendering_blob(&format!("{source_prefix}.md"))? else {
        return Ok(false);
    };
    let manifest = read_rendering_blob(&format!("{source_prefix}.manifest.json"))?;
    if manifest.is_none() && !rendering_without_manifest(kind) {
        return Ok(false);
    }
    if let Some(bytes) = &manifest {
        if !manifest_matches_markdown(bytes, &markdown, digest, kind) {
            return Ok(false);
        }
        platform::write_blob(&format!("{target_prefix}.manifest.json"), bytes)
            .map_err(|error| error.to_string())?;
    }
    platform::write_blob(&format!("{target_prefix}.md"), &markdown)
        .map_err(|error| error.to_string())?;
    Ok(true)
}

/// `Ok(None)` is an absent blob. Every other read failure stays an error.
fn read_rendering_blob(key: &str) -> Result<Option<Vec<u8>>, String> {
    match platform::read_blob(key) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Manual and passage documents may be copied with markdown alone.
fn rendering_without_manifest(kind: &str) -> bool {
    matches!(kind, "manual" | "passage")
}

/// An unreadable or mismatched manifest is not an error. The caller schedules
/// conversion instead of writing one side of the pair.
fn manifest_matches_markdown(bytes: &[u8], markdown: &[u8], digest: &str, kind: &str) -> bool {
    let Ok(manifest) = serde_json::from_slice::<crate::ingest::ParseManifest>(bytes) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(markdown) else {
        return false;
    };
    manifest.verify(text, digest, kind != "url").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TEST_PG_SERIAL, create_workspace_with_library, insert_document, insert_user};
    use tokio::sync::SemaphorePermit;

    async fn db_lock() -> SemaphorePermit<'static> {
        TEST_PG_SERIAL
            .acquire()
            .await
            .expect("test semaphore closed")
    }

    async fn connect_test_pool() -> Result<sqlx::PgPool, sqlx::Error> {
        let database_url = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL").map_err(|_| {
            sqlx::Error::Configuration(
                "KNOWLEDGEBRAIN_TEST_DATABASE_URL is required for isolated PostgreSQL tests".into(),
            )
        })?;
        if database_url.contains(":15432/") {
            return Err(sqlx::Error::Configuration(
                "isolated PostgreSQL tests refuse the live :15432 database".into(),
            ));
        }
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(32)
            .connect(&database_url)
            .await
    }

    #[tokio::test]
    async fn keep_new_document_id_adds_registry_owner_and_leaves_source() {
        let _g = db_lock().await;
        let Ok(pool) = connect_test_pool().await else {
            eprintln!("skip: postgres down");
            return;
        };
        let owner = Uuid::new_v4();
        insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let seeded = create_workspace_with_library(&pool, owner, "Acme", "acme")
            .await
            .unwrap();
        let src_ver = seeded.library_version_id;
        let src_doc = Uuid::new_v4();
        let digest = platform::sha256_hex(src_doc.as_bytes());
        insert_document(
            &pool,
            crate::NewDocument {
                id: src_doc,
                product_version_id: src_ver,
                title: "iso",
                file_name: "iso.txt",
                file_size: 3,
                file_hash: &digest,
                object_ref: &format!("objects/{digest}"),
            },
        )
        .await
        .unwrap();
        let dst = Uuid::new_v4();
        crate::insert_version_cloning(&pool, dst, seeded.library_id, "2026", src_ver)
            .await
            .unwrap();
        let follow = run_clone(&pool, src_ver, dst, &[], false).await.unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].task_type, platform::TYPE_DOCUMENT_PROCESS);
        assert!(!follow[0].clone_keep);
        assert_eq!(follow[0].product_version_id, dst);
        let src_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_documents WHERE product_version_id = $1",
        )
        .bind(src_ver)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(src_count, 1);
        let dst_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_documents WHERE product_version_id = $1",
        )
        .bind(dst)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(dst_count, 1);
        let dst_id: Uuid =
            sqlx::query_scalar("SELECT id FROM knowledge_documents WHERE product_version_id = $1")
                .bind(dst)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(dst_id, src_doc);
        let owner_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM platform_object_references
             WHERE object_ref=$1",
        )
        .bind(format!("objects/{digest}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(owner_count, 2);
        let status: String =
            sqlx::query_scalar("SELECT status FROM knowledge_product_versions WHERE id = $1")
                .bind(dst)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "active");
        let current: Option<Uuid> =
            sqlx::query_scalar("SELECT current_version_id FROM knowledge_products WHERE id = $1")
                .bind(seeded.library_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(current, Some(src_ver));
    }

    #[tokio::test]
    async fn keep_copies_chunks_when_embedding_matches() {
        let _g = db_lock().await;
        let Ok(pool) = connect_test_pool().await else {
            eprintln!("skip: postgres down");
            return;
        };
        let owner = Uuid::new_v4();
        insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let seeded = create_workspace_with_library(&pool, owner, "Copy", "copy")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE knowledge_product_versions SET embedding_model_id = 'stub-emb' WHERE id = $1",
        )
        .bind(seeded.library_version_id)
        .execute(&pool)
        .await
        .unwrap();
        let src_doc = Uuid::new_v4();
        let digest = platform::sha256_hex(src_doc.as_bytes());
        insert_document(
            &pool,
            crate::NewDocument {
                id: src_doc,
                product_version_id: seeded.library_version_id,
                title: "spec",
                file_name: "spec.txt",
                file_size: 8,
                file_hash: &digest,
                object_ref: &format!("objects/{digest}"),
            },
        )
        .await
        .unwrap();
        let cid = Uuid::new_v4();
        let ch = crate::Chunk {
            id: cid,
            document_id: src_doc,
            product_version_id: seeded.library_version_id,
            chunk_type: "text".into(),
            content: "throughput 99".into(),
            context_header: "H".into(),
            start_at: 0,
            end_at: 13,
            parent_chunk_id: None,
            generated_questions: vec!["q?".into()],
            source_locator: None,
        };
        let emb = crate::ChunkEmbedding {
            chunk_id: cid,
            product_version_id: seeded.library_version_id,
            document_id: src_doc,
            content: "throughput 99".into(),
            vector: vec![0.1; crate::models::EMBEDDING_DIM],
            tsv: String::new(),
        };
        crate::replace_document_chunks(&pool, src_doc, &[ch], &[emb])
            .await
            .unwrap();
        platform::write_blob_async(&format!("{digest}.{src_doc}.1.md"), b"throughput 99")
            .await
            .unwrap();
        platform::write_blob_async(
            &format!("{digest}.{src_doc}.1.manifest.json"),
            br#"{"source_units":[],"source_contract":null}"#,
        )
        .await
        .unwrap();
        crate::set_parse_status(&pool, src_doc, crate::ParseStatus::Processing, "")
            .await
            .unwrap();
        crate::workflow::publish_empty(&pool, src_doc, 1)
            .await
            .unwrap();
        let dst = Uuid::new_v4();
        crate::insert_version_cloning(
            &pool,
            dst,
            seeded.library_id,
            "v2",
            seeded.library_version_id,
        )
        .await
        .unwrap();
        let follow = run_clone(&pool, seeded.library_version_id, dst, &[], false)
            .await
            .unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].task_type, platform::TYPE_POST_PROCESS);
        assert!(follow[0].clone_keep);
        let dst_id = follow[0].document_id;
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
                .bind(dst_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(n, 1);
        let copied: String =
            sqlx::query_scalar("SELECT content FROM knowledge_chunks WHERE document_id = $1")
                .bind(dst_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(copied, "throughput 99");
        let q: serde_json::Value = sqlx::query_scalar(
            "SELECT generated_questions FROM knowledge_chunks WHERE document_id = $1",
        )
        .bind(dst_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(q, serde_json::json!(["q?"]));
        let emb_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_chunk_embeddings WHERE document_id = $1",
        )
        .bind(dst_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(emb_n, 1);
        let src_n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
                .bind(src_doc)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(src_n, 1);
        let st: String =
            sqlx::query_scalar("SELECT parse_status FROM knowledge_documents WHERE id = $1")
                .bind(dst_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(st, "processing");
    }

    #[tokio::test]
    async fn keep_reparses_when_embedding_models_differ() {
        let _g = db_lock().await;
        let Ok(pool) = connect_test_pool().await else {
            eprintln!("skip: postgres down");
            return;
        };
        let owner = Uuid::new_v4();
        insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let seeded = create_workspace_with_library(&pool, owner, "Mismatch", "mismatch")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE knowledge_product_versions SET embedding_model_id = 'emb-a' WHERE id = $1",
        )
        .bind(seeded.library_version_id)
        .execute(&pool)
        .await
        .unwrap();
        let src_doc = Uuid::new_v4();
        let digest = platform::sha256_hex(src_doc.as_bytes());
        insert_document(
            &pool,
            crate::NewDocument {
                id: src_doc,
                product_version_id: seeded.library_version_id,
                title: "iso",
                file_name: "iso.txt",
                file_size: 3,
                file_hash: &digest,
                object_ref: &format!("objects/{digest}"),
            },
        )
        .await
        .unwrap();
        let cid = Uuid::new_v4();
        crate::replace_document_chunks(
            &pool,
            src_doc,
            &[crate::Chunk {
                id: cid,
                document_id: src_doc,
                product_version_id: seeded.library_version_id,
                chunk_type: "text".into(),
                content: "hello".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 5,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            }],
            &[crate::ChunkEmbedding {
                chunk_id: cid,
                product_version_id: seeded.library_version_id,
                document_id: src_doc,
                content: "hello".into(),
                vector: vec![0.2; crate::models::EMBEDDING_DIM],
                tsv: String::new(),
            }],
        )
        .await
        .unwrap();
        let dst = Uuid::new_v4();
        crate::insert_version_cloning(
            &pool,
            dst,
            seeded.library_id,
            "v2",
            seeded.library_version_id,
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE knowledge_product_versions SET embedding_model_id = 'emb-b' WHERE id = $1",
        )
        .bind(dst)
        .execute(&pool)
        .await
        .unwrap();
        let follow = run_clone(&pool, seeded.library_version_id, dst, &[], false)
            .await
            .unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].task_type, platform::TYPE_DOCUMENT_PROCESS);
        assert!(!follow[0].clone_keep);
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
                .bind(follow[0].document_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(n, 0);
    }
}
