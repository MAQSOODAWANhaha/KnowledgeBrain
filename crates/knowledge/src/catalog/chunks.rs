//! SQL persistence split from persist.rs (behavior unchanged).
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub async fn delete_image_chunks(
    pool: &PgPool,
    document_id: Uuid,
    image_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM knowledge_chunks
         WHERE document_id = $1
           AND context_header = $2
           AND chunk_type IN ('image_ocr', 'image_caption')",
    )
    .bind(document_id)
    .bind(image_key)
    .execute(pool)
    .await?;
    Ok(())
}

/// Strictness of image OCR artifact registration.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtifactMode {
    /// Fail the whole write when an image_ocr chunk lacks a valid
    /// `objects/{sha256}` source identity (previous behavior).
    Strict,
    /// Write the chunk anyway and skip artifact registration for chunks
    /// without a valid source identity (logs a warning instead of failing).
    Lenient,
}

pub(crate) struct PreparedImage {
    chunk_id: Uuid,
    product_version_id: Uuid,
    document_id: Uuid,
    id: Uuid,
    object_ref: String,
    sha256: String,
    media_type: String,
    byte_length: i64,
    width: i32,
    height: i32,
    page_ordinal: Option<i32>,
    bounding_region: Option<serde_json::Value>,
    source_key: String,
    payload: Vec<u8>,
}

/// Validate image_ocr chunks and read/verify their media blobs.
/// Performs no DB writes; runs before the transaction is opened so blob
/// I/O failures never hold a transaction open.
pub(crate) async fn prepare_image_artifacts(
    chunks: &[crate::Chunk],
    mode: ArtifactMode,
) -> Result<Vec<PreparedImage>, sqlx::Error> {
    let mut prepared = Vec::new();
    for chunk in chunks
        .iter()
        .filter(|chunk| chunk.chunk_type == "image_ocr")
    {
        let sha256 = match image_source_digest(&chunk.context_header) {
            Ok(sha256) => sha256.to_owned(),
            Err(reason) => match mode {
                ArtifactMode::Strict => return Err(sqlx::Error::Protocol(reason.into())),
                ArtifactMode::Lenient => {
                    tracing::warn!(
                        chunk_id = %chunk.id,
                        context_header = %chunk.context_header,
                        "skipping image artifact registration for chunk without valid objects source identity"
                    );
                    continue;
                }
            },
        };
        let bytes = read_verified_image_bytes(&sha256).await?;
        let media = decode_image_media(&bytes)?;
        let id = artifact_revision_id(chunk.id, &sha256);
        let placement = single_image_placement(chunk);
        let payload = image_artifact_payload(chunk, id, &sha256, &media, &placement)?;
        prepared.push(PreparedImage {
            chunk_id: chunk.id,
            product_version_id: chunk.product_version_id,
            document_id: chunk.document_id,
            id,
            object_ref: chunk.context_header.clone(),
            sha256,
            media_type: media.media_type,
            byte_length: media.byte_length,
            width: media.width,
            height: media.height,
            page_ordinal: placement.page_ordinal,
            bounding_region: placement.bounding_region,
            source_key: chunk.context_header.clone(),
            payload,
        });
    }
    Ok(prepared)
}

/// `objects/` plus 64 lowercase hex digits, or the rejection reason.
fn image_source_digest(context_header: &str) -> Result<&str, &'static str> {
    let Some(sha256) = context_header.strip_prefix("objects/") else {
        return Err("image OCR chunk requires an objects/{sha256} source identity");
    };
    let identity_valid = !sha256.is_empty()
        && sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if identity_valid {
        Ok(sha256)
    } else {
        Err("image OCR source object identity is invalid")
    }
}

async fn read_verified_image_bytes(sha256: &str) -> Result<Vec<u8>, sqlx::Error> {
    let digest_for_read = sha256.to_owned();
    let bytes = tokio::task::spawn_blocking(move || platform::read_blob(&digest_for_read))
        .await
        .map_err(|error| sqlx::Error::Protocol(format!("join image media read: {error}")))?
        .map_err(|error| sqlx::Error::Protocol(format!("read image media: {error}")))?;
    if hex::encode(Sha256::digest(&bytes)) != sha256 {
        return Err(sqlx::Error::Protocol(
            "image media object digest mismatch".into(),
        ));
    }
    Ok(bytes)
}

struct DecodedImage {
    media_type: String,
    byte_length: i64,
    width: i32,
    height: i32,
}

fn decode_image_media(bytes: &[u8]) -> Result<DecodedImage, sqlx::Error> {
    let byte_length = i64::try_from(bytes.len())
        .map_err(|_| sqlx::Error::Protocol("image media byte length overflow".into()))?;
    let format = image::guess_format(bytes)
        .map_err(|error| sqlx::Error::Protocol(format!("image media format: {error}")))?;
    let media_type = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::WebP => "image/webp",
        _ => {
            return Err(sqlx::Error::Protocol(
                "image OCR media type is unsupported".into(),
            ));
        }
    }
    .to_owned();
    let image = image::load_from_memory_with_format(bytes, format)
        .map_err(|error| sqlx::Error::Protocol(format!("decode image media: {error}")))?;
    let width = i32::try_from(image.width())
        .map_err(|_| sqlx::Error::Protocol("image width overflow".into()))?;
    let height = i32::try_from(image.height())
        .map_err(|_| sqlx::Error::Protocol("image height overflow".into()))?;
    Ok(DecodedImage {
        media_type,
        byte_length,
        width,
        height,
    })
}

/// Stable revision id. Version nibble 5 and the RFC 4122 variant mark the
/// digest as a UUID without changing which 122 digest bits are kept.
fn artifact_revision_id(chunk_id: Uuid, sha256: &str) -> Uuid {
    let mut identity = Sha256::new();
    identity.update(chunk_id.as_bytes());
    identity.update(sha256.as_bytes());
    let mut id_bytes: [u8; 16] = identity.finalize()[..16].try_into().expect("sha256 prefix");
    id_bytes[6] = (id_bytes[6] & 0x0f) | 0x50;
    id_bytes[8] = (id_bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(id_bytes)
}

struct ImagePlacement {
    page_ordinal: Option<i32>,
    bounding_region: Option<serde_json::Value>,
}

/// Page and box only when this image has exactly one matching evidence point.
fn single_image_placement(chunk: &crate::Chunk) -> ImagePlacement {
    let mut locations =
        crate::chunker::evidence_locations(chunk.source_locator.as_ref()).filter(|location| {
            location["image_object_ref"].as_str() == Some(chunk.context_header.as_str())
        });
    let physical = locations
        .next()
        .filter(|_| locations.next().is_none())
        .map(|point| point["physical"].clone());
    let page_ordinal = physical
        .as_ref()
        .and_then(|point| point["page_ordinal"].as_i64())
        .and_then(|page| i32::try_from(page).ok());
    let bounding_region = physical
        .filter(|point| {
            ["left", "top", "right", "bottom"]
                .iter()
                .all(|key| point[*key].is_number())
        })
        .map(|point| {
            serde_json::json!({
                "left": point["left"],
                "top": point["top"],
                "right": point["right"],
                "bottom": point["bottom"],
            })
        });
    ImagePlacement {
        page_ordinal,
        bounding_region,
    }
}

fn image_artifact_payload(
    chunk: &crate::Chunk,
    id: Uuid,
    sha256: &str,
    media: &DecodedImage,
    placement: &ImagePlacement,
) -> Result<Vec<u8>, sqlx::Error> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "image_artifact_revision_id": id,
        "product_version_id": chunk.product_version_id,
        "document_id": chunk.document_id,
        "revision": 1,
        "object_ref": chunk.context_header,
        "sha256": sha256,
        "media_type": media.media_type,
        "width": media.width,
        "height": media.height,
        "page_ordinal": placement.page_ordinal,
        "bounding_region": placement.bounding_region,
        "source_image_key": chunk.context_header,
    }))
    .map_err(|error| sqlx::Error::Protocol(error.to_string()))
}

/// Register image artifacts for already-prepared media inside `tx`.
/// Each image is the source chunk, the object row, the immutable revision, then the chunk link.
async fn register_image_artifacts_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    prepared: &[PreparedImage],
) -> Result<(), sqlx::Error> {
    for media in prepared {
        require_image_ocr_chunk(tx, media).await?;
        platform::register_knowledge_image_object_in_tx(
            tx,
            media.id,
            &media.object_ref,
            &media.sha256,
            &media.media_type,
            media.byte_length,
        )
        .await?;
        let artifact_sha = hex::encode(Sha256::digest(&media.payload));
        insert_image_artifact_revision(tx, media, &artifact_sha).await?;
        require_matching_image_artifact(tx, media, &artifact_sha).await?;
        insert_image_chunk_link(tx, media).await?;
        require_matching_image_chunk_link(tx, media).await?;
    }
    Ok(())
}

async fn require_image_ocr_chunk(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &PreparedImage,
) -> Result<(), sqlx::Error> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM knowledge_chunks
            WHERE id=$1 AND product_version_id=$2 AND document_id=$3 AND chunk_type='image_ocr'
         )",
    )
    .bind(media.chunk_id)
    .bind(media.product_version_id)
    .bind(media.document_id)
    .fetch_one(&mut **tx)
    .await?;
    if valid {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "KNOWLEDGE_IMAGE_OCR_MAPPING_SOURCE_INVALID".into(),
        ))
    }
}

async fn insert_image_artifact_revision(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &PreparedImage,
    artifact_sha: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_image_artifact_revisions(
            id, product_version_id, document_id, revision,
            object_ref, content_sha256, media_type, width, height,
            page_ordinal, bounding_region, source_image_key, canonical_payload, artifact_sha256
         ) VALUES ($1,$2,$3,1,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(media.id)
    .bind(media.product_version_id)
    .bind(media.document_id)
    .bind(&media.object_ref)
    .bind(&media.sha256)
    .bind(&media.media_type)
    .bind(media.width)
    .bind(media.height)
    .bind(media.page_ordinal)
    .bind(&media.bounding_region)
    .bind(&media.source_key)
    .bind(&media.payload)
    .bind(artifact_sha)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn require_matching_image_artifact(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &PreparedImage,
    artifact_sha: &str,
) -> Result<(), sqlx::Error> {
    let matches: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM knowledge_image_artifact_revisions
            WHERE id=$1 AND product_version_id=$2 AND document_id=$3 AND revision=1
              AND object_ref=$4 AND content_sha256=$5 AND media_type=$6
              AND width=$7 AND height=$8 AND source_image_key=$9
              AND canonical_payload=$10 AND artifact_sha256=$11
              AND page_ordinal IS NOT DISTINCT FROM $12
              AND bounding_region IS NOT DISTINCT FROM $13
         )",
    )
    .bind(media.id)
    .bind(media.product_version_id)
    .bind(media.document_id)
    .bind(&media.object_ref)
    .bind(&media.sha256)
    .bind(&media.media_type)
    .bind(media.width)
    .bind(media.height)
    .bind(&media.source_key)
    .bind(&media.payload)
    .bind(artifact_sha)
    .bind(media.page_ordinal)
    .bind(&media.bounding_region)
    .fetch_one(&mut **tx)
    .await?;
    if matches {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "image artifact idempotency conflict".into(),
        ))
    }
}

async fn insert_image_chunk_link(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &PreparedImage,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_image_chunk_links(
            chunk_id, product_version_id, document_id, image_artifact_revision_id,
            object_ref, content_sha256, media_type
         ) VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT(chunk_id) DO NOTHING",
    )
    .bind(media.chunk_id)
    .bind(media.product_version_id)
    .bind(media.document_id)
    .bind(media.id)
    .bind(&media.object_ref)
    .bind(&media.sha256)
    .bind(&media.media_type)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn require_matching_image_chunk_link(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    media: &PreparedImage,
) -> Result<(), sqlx::Error> {
    let matches: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM knowledge_image_chunk_links
            WHERE chunk_id=$1 AND product_version_id=$2 AND document_id=$3
              AND image_artifact_revision_id=$4 AND object_ref=$5
              AND content_sha256=$6 AND media_type=$7
         )",
    )
    .bind(media.chunk_id)
    .bind(media.product_version_id)
    .bind(media.document_id)
    .bind(media.id)
    .bind(&media.object_ref)
    .bind(&media.sha256)
    .bind(&media.media_type)
    .fetch_one(&mut **tx)
    .await?;
    if matches {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "image OCR mapping idempotency conflict".into(),
        ))
    }
}

/// Plain insert rejects a duplicate id. Upsert refreshes the mutable columns of
/// an existing id. Both statements bind the same columns in the same order.
#[derive(Clone, Copy)]
enum ChunkWrite {
    Insert,
    Upsert,
}

macro_rules! chunk_rows_sql {
    ($conflict:literal) => {
        concat!(
            "INSERT INTO knowledge_chunks (
                id, product_version_id, document_id, chunk_type, content,
                context_header, start_offset, end_offset, parent_chunk_id, generated_questions,
                source_locator, generation
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,(SELECT attempt FROM knowledge_documents WHERE id=$3 FOR SHARE))",
            $conflict
        )
    };
}

macro_rules! embedding_rows_sql {
    ($conflict:literal) => {
        concat!(
            "INSERT INTO knowledge_chunk_embeddings
                (chunk_id, product_version_id, document_id, embedding, tsv, content)
             VALUES ($1,$2,$3, CAST($4 AS vector), to_tsvector('simple', $5), $5)",
            $conflict
        )
    };
}

async fn write_chunk_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chunks: &[crate::Chunk],
    write: ChunkWrite,
) -> Result<(), sqlx::Error> {
    let sql = match write {
        ChunkWrite::Insert => chunk_rows_sql!(""),
        ChunkWrite::Upsert => chunk_rows_sql!(
            "
             ON CONFLICT (id) DO UPDATE SET
                content = EXCLUDED.content,
                generated_questions = EXCLUDED.generated_questions,
                source_locator = EXCLUDED.source_locator"
        ),
    };
    for chunk in chunks {
        sqlx::query(sql)
            .bind(chunk.id)
            .bind(chunk.product_version_id)
            .bind(chunk.document_id)
            .bind(&chunk.chunk_type)
            .bind(&chunk.content)
            .bind(&chunk.context_header)
            .bind(chunk.start_at)
            .bind(chunk.end_at)
            .bind(chunk.parent_chunk_id)
            .bind(serde_json::json!(chunk.generated_questions))
            .bind(chunk.source_locator.clone())
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn write_embedding_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    embeddings: &[crate::ChunkEmbedding],
    write: ChunkWrite,
) -> Result<(), sqlx::Error> {
    let sql = match write {
        ChunkWrite::Insert => embedding_rows_sql!(""),
        ChunkWrite::Upsert => embedding_rows_sql!(
            "
             ON CONFLICT (chunk_id) DO UPDATE SET
                embedding = EXCLUDED.embedding,
                tsv = EXCLUDED.tsv,
                content = EXCLUDED.content"
        ),
    };
    for embedding in embeddings {
        let vector = vector_literal(&embedding.vector);
        sqlx::query(sql)
            .bind(embedding.chunk_id)
            .bind(embedding.product_version_id)
            .bind(embedding.document_id)
            .bind(&vector)
            .bind(&embedding.content)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Embeddings stored for these chunks, in map order.
/// An embedding for any other chunk stays out of the append.
pub(crate) fn embeddings_for_chunks(
    embeddings: &std::collections::HashMap<Uuid, crate::ChunkEmbedding>,
    chunks: &[crate::Chunk],
) -> Vec<crate::ChunkEmbedding> {
    let ids: std::collections::HashSet<_> = chunks.iter().map(|chunk| chunk.id).collect();
    embeddings
        .values()
        .filter(|embedding| ids.contains(&embedding.chunk_id))
        .cloned()
        .collect()
}

/// Chunk upsert + artifact registration + embeddings inside `tx`.
pub(crate) async fn append_document_chunks_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
    prepared: &[PreparedImage],
) -> Result<(), sqlx::Error> {
    write_chunk_rows(tx, chunks, ChunkWrite::Upsert).await?;
    register_image_artifacts_tx(tx, prepared).await?;
    write_embedding_rows(tx, embeddings, ChunkWrite::Upsert).await?;
    Ok(())
}

pub async fn append_document_chunks(
    pool: &PgPool,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    let prepared = prepare_image_artifacts(chunks, ArtifactMode::Strict).await?;
    let mut tx = pool.begin().await?;
    append_document_chunks_tx(&mut tx, chunks, embeddings, &prepared).await?;
    tx.commit().await
}

/// Replace all image chunks of one image key in a single transaction,
/// including image OCR artifact registration (D1 fix).
///
/// Requires the D2 schema change: mappings follow chunk deletes through
/// `ON DELETE CASCADE`; revision rows are intentionally left behind as an
/// immutable audit trail.
pub async fn replace_image_chunks(
    pool: &PgPool,
    document_id: Uuid,
    image_key: &str,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    let prepared = prepare_image_artifacts(chunks, ArtifactMode::Lenient).await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM knowledge_chunks
         WHERE document_id = $1
           AND context_header = $2
           AND chunk_type IN ('image_ocr', 'image_caption')",
    )
    .bind(document_id)
    .bind(image_key)
    .execute(&mut *tx)
    .await?;
    append_document_chunks_tx(&mut tx, chunks, embeddings, &prepared).await?;
    tx.commit().await
}

pub async fn embeddings_schema_ready(pool: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = 'public' AND table_name = 'knowledge_chunk_embeddings'
        )",
    )
    .fetch_one(pool)
    .await
}

/// Copy chunks + embeddings (vector, tsv, questions) onto a new document id.
pub async fn delete_chunks_by_types(
    pool: &PgPool,
    document_id: Uuid,
    types: &[&str],
) -> Result<(), sqlx::Error> {
    let types: Vec<String> = types.iter().map(|s| (*s).to_string()).collect();
    sqlx::query("DELETE FROM knowledge_chunks WHERE document_id = $1 AND chunk_type = ANY($2)")
        .bind(document_id)
        .bind(&types)
        .execute(pool)
        .await?;
    Ok(())
}

pub fn vector_literal(v: &[f32]) -> String {
    let padded = if v.is_empty() {
        vec![0.0; crate::models::EMBEDDING_DIM]
    } else {
        v.to_vec()
    };
    let body: Vec<String> = padded.iter().map(|x| format!("{x}")).collect();
    format!("[{}]", body.join(","))
}

async fn insert_document_chunks_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    write_chunk_rows(tx, chunks, ChunkWrite::Insert).await?;
    write_embedding_rows(tx, embeddings, ChunkWrite::Insert).await?;
    Ok(())
}

pub async fn insert_document_chunks(
    pool: &PgPool,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    // E2: previously each INSERT ran in its own implicit transaction.
    let mut tx = pool.begin().await?;
    insert_document_chunks_tx(&mut tx, chunks, embeddings).await?;
    tx.commit().await
}

pub async fn replace_document_chunks(
    pool: &PgPool,
    document_id: Uuid,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    // E2: DELETE + INSERT are now atomic; a crash between them no longer
    // leaves the document with zero chunks.
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM knowledge_chunks WHERE document_id = $1")
        .bind(document_id)
        .execute(&mut *tx)
        .await?;
    insert_document_chunks_tx(&mut tx, chunks, embeddings).await?;
    tx.commit().await
}

pub async fn replace_document_embeddings(
    pool: &PgPool,
    document_id: Uuid,
    embeddings: &[crate::ChunkEmbedding],
) -> Result<(), sqlx::Error> {
    // E2: same atomicity fix as replace_document_chunks.
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM knowledge_chunk_embeddings WHERE document_id = $1")
        .bind(document_id)
        .execute(&mut *tx)
        .await?;
    insert_document_chunks_tx(&mut tx, &[], embeddings).await?;
    tx.commit().await
}

pub async fn load_document_chunks(
    pool: &PgPool,
    document_id: Uuid,
) -> Result<Vec<crate::Chunk>, sqlx::Error> {
    document_chunks_at(pool, document_id, None).await
}

/// A missing questions value, or one that is not a string array, is empty.
/// A missing header is empty. A missing locator stays absent.
fn chunk_from_row(row: &sqlx::postgres::PgRow) -> Result<crate::Chunk, sqlx::Error> {
    let questions: serde_json::Value = row
        .try_get("generated_questions")
        .unwrap_or_else(|_| serde_json::json!([]));
    Ok(crate::Chunk {
        id: row.try_get("id")?,
        document_id: row.try_get("document_id")?,
        product_version_id: row.try_get("product_version_id")?,
        chunk_type: row.try_get("chunk_type")?,
        content: row.try_get("content")?,
        context_header: row.try_get("context_header").unwrap_or_default(),
        start_at: row.try_get("start_at")?,
        end_at: row.try_get("end_at")?,
        parent_chunk_id: row.try_get("parent_chunk_id")?,
        generated_questions: serde_json::from_value(questions).unwrap_or_default(),
        source_locator: row.try_get("source_locator").unwrap_or(None),
    })
}

/// A pinned published generation for readers; workers can request their active attempt.
pub async fn document_chunks_at(
    pool: &PgPool,
    document_id: Uuid,
    generation: Option<i32>,
) -> Result<Vec<crate::Chunk>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, document_id, product_version_id, chunk_type, content,
                context_header, start_offset AS start_at, end_offset AS end_at, parent_chunk_id, generated_questions,
                source_locator
         FROM knowledge_chunks WHERE document_id=$1 AND generation=COALESCE($2,(SELECT attempt FROM knowledge_documents WHERE id=$1))
         ORDER BY start_offset, id",
    )
    .bind(document_id)
    .bind(generation)
    .fetch_all(pool)
    .await?;
    rows.iter().map(chunk_from_row).collect()
}
