use crate::knowledge::*;
use crate::runtime::*;
use async_trait::async_trait;
use knowledge::{create_workspace_with_library, insert_document, insert_user};
use platform::{KnowledgeSemanticIndexV2Job, VersionCloneJob, WikiIngestJob};
use sqlx::{PgPool, Row};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use platform::write_blob;

#[derive(Clone, Copy)]
enum LifecycleProviderResult {
    Success,
    Unavailable,
}

struct LifecycleProvider {
    calls: AtomicUsize,
    results: std::sync::Mutex<VecDeque<LifecycleProviderResult>>,
}

#[async_trait]
impl knowledge::knowledge_index_v2::VectorEmbeddingProviderV2 for LifecycleProvider {
    async fn embed_batch(
        &self,
        _revision: &knowledge::knowledge_retrieval::EmbeddingRevisionV2,
        _credential_ref: &str,
        inputs: &[knowledge::knowledge_index_v2::VectorEmbeddingInputV2],
    ) -> Result<Vec<Vec<f32>>, knowledge::knowledge_index_v2::VectorIndexErrorV2> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self
            .results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(LifecycleProviderResult::Success)
        {
            LifecycleProviderResult::Success => Ok(inputs
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    let mut vector = vec![0.0; 1024];
                    vector[index % 1024] = 1.0;
                    vector
                })
                .collect()),
            LifecycleProviderResult::Unavailable => Err(
                knowledge::knowledge_index_v2::VectorIndexErrorV2::Unavailable(
                    "injected provider timeout".into(),
                ),
            ),
        }
    }
}

struct PendingAfterLifecycleProvider {
    pool: PgPool,
    document_id: Uuid,
    calls: AtomicUsize,
}

#[async_trait]
impl knowledge::knowledge_index_v2::VectorEmbeddingProviderV2 for PendingAfterLifecycleProvider {
    async fn embed_batch(
        &self,
        _revision: &knowledge::knowledge_retrieval::EmbeddingRevisionV2,
        _credential_ref: &str,
        inputs: &[knowledge::knowledge_index_v2::VectorEmbeddingInputV2],
    ) -> Result<Vec<Vec<f32>>, knowledge::knowledge_index_v2::VectorIndexErrorV2> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        sqlx::query("UPDATE knowledge_documents SET pending_subtasks_count=1 WHERE id=$1")
            .bind(self.document_id)
            .execute(&self.pool)
            .await
            .map_err(knowledge::knowledge_index_v2::VectorIndexErrorV2::Database)?;
        Ok(inputs
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let mut vector = vec![0.0; 1024];
                vector[index % 1024] = 1.0;
                vector
            })
            .collect())
    }
}

struct MissingLifecycleCredential {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl knowledge::knowledge_index_v2::EmbeddingCredentialResolverV2 for MissingLifecycleCredential {
    async fn resolve(
        &self,
        _credential_ref: &str,
    ) -> Result<String, knowledge::knowledge_index_v2::VectorIndexErrorV2> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(
            knowledge::knowledge_index_v2::VectorIndexErrorV2::InvalidConfiguration(
                "injected missing credential reference".into(),
            ),
        )
    }
}

#[test]
fn semantic_index_v2_uses_the_native_three_by_ten_oxana_policy() {
    let job = KnowledgeSemanticIndexV2Job {
        target_id: Uuid::parse_str("018f3000-7d47-7a1b-9bb8-b3880f15478a").unwrap(),
        target_revision: 7,
    };
    let worker = KnowledgeSemanticIndexV2Worker {
        pool: None,
        shutdown: CancellationToken::new(),
        provider: None,
        provider_configuration_error: None,
    };
    assert_eq!(
        <KnowledgeSemanticIndexV2Worker as oxana::Worker<KnowledgeSemanticIndexV2Job>>::max_retries(
            &worker, &job
        ),
        3
    );
    for retries in 0..=3 {
        assert_eq!(
                <KnowledgeSemanticIndexV2Worker as oxana::Worker<
                    KnowledgeSemanticIndexV2Job,
                >>::retry_delay(&worker, &job, retries),
                10
            );
    }
}

#[test]
fn reuse_reads_scanned_pdf_from_docreader_span() {
    let tagged = serde_json::json!({"image_source_type": "scanned_pdf"});
    assert_eq!(
        knowledge::ingest::image_source_from_docreader_output(Some(&tagged)),
        "scanned_pdf"
    );
    let fallback = serde_json::json!({"anydoc_fallback": "scanned_pdf"});
    assert_eq!(
        knowledge::ingest::image_source_from_docreader_output(Some(&fallback)),
        "scanned_pdf"
    );
    assert_eq!(
        knowledge::ingest::image_source_from_docreader_output(None),
        ""
    );
}
use tokio::sync::Mutex;

async fn db_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    LOCK.lock().await
}

// Explicit disposable database only; these fixtures never reset a schema.
fn isolated_test_database_url() -> Result<String, sqlx::Error> {
    let url = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL").map_err(|_| {
        sqlx::Error::Configuration("explicit isolated PostgreSQL test URL required".into())
    })?;
    let options: sqlx::postgres::PgConnectOptions = url.parse()?;
    if options.get_host() != "127.0.0.1"
        || options.get_port() == 15432
        || !options
            .get_database()
            .is_some_and(|name| name.starts_with("knowledgebrain_test_"))
    {
        return Err(sqlx::Error::Configuration("worker fixtures require a loopback knowledgebrain_test_* database outside the application port".into()));
    }
    Ok(url)
}

// Tokio creates a separate runtime for each async unit test. A process-global
// PgPool can retain runtime-bound connections between tests and time out.
async fn connect() -> Result<sqlx::PgPool, sqlx::Error> {
    let required = std::env::var("KNOWLEDGEBRAIN_REQUIRE_POSTGRES_TESTS").as_deref() == Ok("1");
    let database_url = match isolated_test_database_url() {
        Ok(url) => url,
        Err(error) if required => panic!("required worker test database: {error}"),
        Err(error) => return Err(error),
    };
    let result = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .connect(&database_url)
        .await;
    if required && let Err(error) = &result {
        panic!("required worker test PostgreSQL is unavailable: {error}");
    }
    result
}

async fn require_test_schema(pool: &sqlx::PgPool) {
    let ready:bool=sqlx::query_scalar("SELECT to_regclass('public.knowledge_job_outbox') IS NOT NULL AND to_regclass('public.platform_objects') IS NOT NULL")
        .fetch_one(pool).await.expect("inspect isolated worker schema");
    assert!(
        ready,
        "worker fixtures require an initialized disposable database"
    );
}

#[test]
fn wiki_ingest_retry_delay_is_lock_retry() {
    let w = WikiIngestWorker {
        pool: None,
        shutdown: CancellationToken::new(),
    };
    let job = WikiIngestJob {
        attempt: 1,
        product_version_id: Uuid::new_v4(),
        document_id: Uuid::new_v4(),
        operation: knowledge::wiki::OP_INGEST.into(),
        task_type: platform::TYPE_WIKI_INGEST.to_string(),
    };
    assert_eq!(
        oxana::Worker::<WikiIngestJob>::retry_delay(&w, &job, 0),
        platform::WIKI_LOCK_RETRY_SECS
    );
    assert_eq!(
        oxana::Worker::<WikiIngestJob>::retry_delay(&w, &job, 4),
        platform::WIKI_LOCK_RETRY_SECS
    );
    assert_eq!(
        knowledge::wiki::INGEST_DEBOUNCE_SECS,
        platform::WIKI_INGEST_DEBOUNCE_SECS
    );
    assert_eq!(
        knowledge::wiki::FINALIZE_DEBOUNCE_SECS,
        platform::WIKI_FINALIZE_DEBOUNCE_SECS
    );
    assert_eq!(
        knowledge::wiki::FOLLOW_UP_DEBOUNCE_SECS,
        platform::WIKI_FOLLOW_UP_DEBOUNCE_SECS
    );
    assert_eq!(
        knowledge::wiki::LOCK_RETRY_SECS,
        platform::WIKI_LOCK_RETRY_SECS
    );
}

#[tokio::test]
async fn list_delete_skips_non_deleting_rows() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Ld", "ld")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let bytes = format!("keep:{did}");
    let hash = platform::sha256_hex(bytes.as_bytes());
    write_blob(&hash, bytes.as_bytes()).unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "k",
            file_name: "k.txt",
            file_size: bytes.len() as i64,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    process_list_delete_pg(&pool, did).await.unwrap();
    let gone: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!gone, "pending row must survive list_delete");
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Deleting, "")
        .await
        .unwrap();
    process_list_delete_pg(&pool, did).await.unwrap();
    let gone: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(gone);
}

#[tokio::test]
async fn persist_blank_chunks_completes_without_postprocess() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Blank", "blank")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "empty",
            file_name: "e.txt",
            file_size: 1,
            file_hash: &platform::sha256_hex(did.as_bytes()),
            object_ref: &platform::object_ref(&platform::sha256_hex(did.as_bytes())),
        },
    )
    .await
    .unwrap();
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    let blank = knowledge::Chunk {
        id: Uuid::new_v4(),
        document_id: did,
        product_version_id: seeded.library_version_id,
        chunk_type: "text".into(),
        content: "  \n".into(),
        context_header: String::new(),
        start_at: 0,
        end_at: 0,
        parent_chunk_id: None,
        generated_questions: Vec::new(),
        source_locator: None,
    };
    let out = knowledge::ingest::persist_indexed_chunks(
        &pool,
        did,
        seeded.library_version_id,
        1,
        &[blank],
        true,
        true,
    )
    .await
    .unwrap();
    let knowledge::ingest::PersistIndexResult::Written { text_count } = out else {
        panic!("expected written");
    };
    assert_eq!(text_count, 0);
    knowledge::ingest::after_index_fanout(
        &pool,
        did,
        seeded.library_version_id,
        1,
        text_count,
        &[],
        "e.txt",
    )
    .await
    .unwrap();
    let (parse, enable, summary): (String, String, String) = sqlx::query_as(
        "SELECT parse_status, enable_status, summary_status FROM knowledge_documents WHERE id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(parse, "completed");
    assert_eq!(enable, "enabled");
    assert_eq!(summary, "none");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_indexed_chunks_keeps_rows_when_embed_fails() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Ef", "ef")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"body");
    write_blob(&hash, b"body").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "t",
            file_name: "t.txt",
            file_size: 4,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    let ch = knowledge::Chunk {
        id: Uuid::new_v4(),
        document_id: did,
        product_version_id: seeded.library_version_id,
        chunk_type: "text".into(),
        content: "keep this chunk".into(),
        context_header: String::new(),
        start_at: 0,
        end_at: 15,
        parent_chunk_id: None,
        generated_questions: Vec::new(),
        source_locator: None,
    };
    let prev_base = std::env::var("KNOWLEDGEBRAIN_EMBEDDING_BASE_URL").ok();
    let prev_alias = std::env::var("EMBEDDING_BASE_URL").ok();
    unsafe {
        std::env::set_var("KNOWLEDGEBRAIN_EMBEDDING_BASE_URL", "http://127.0.0.1:1");
        std::env::set_var("EMBEDDING_BASE_URL", "http://127.0.0.1:1");
    }
    let err = match knowledge::ingest::persist_indexed_chunks(
        &pool,
        did,
        seeded.library_version_id,
        1,
        &[ch],
        true,
        true,
    )
    .await
    {
        Ok(_) => panic!("embed must fail"),
        Err(e) => e,
    };
    unsafe {
        match prev_base {
            Some(v) => std::env::set_var("KNOWLEDGEBRAIN_EMBEDDING_BASE_URL", v),
            None => std::env::remove_var("KNOWLEDGEBRAIN_EMBEDDING_BASE_URL"),
        }
        match prev_alias {
            Some(v) => std::env::set_var("EMBEDDING_BASE_URL", v),
            None => std::env::remove_var("EMBEDDING_BASE_URL"),
        }
    }
    assert!(
        err.contains("embed") || err.contains("error") || err.contains("connect"),
        "{err}"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "chunk row must survive embed failure");
    let e: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_chunk_embeddings WHERE document_id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(e, 0);
}

#[tokio::test]
async fn convert_reuses_markdown_and_chunks_after_embed_fail() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Ru", "ru")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"hello reuse");
    write_blob(&hash, b"hello reuse").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "r",
            file_name: "r.txt",
            file_size: 11,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let started: String = sqlx::query_scalar(
        "SELECT started_at::text FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND name = 'docreader'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    let chunk_ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM knowledge_chunks WHERE document_id = $1 ORDER BY id")
            .bind(did)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(!chunk_ids.is_empty());
    sqlx::query("DELETE FROM knowledge_chunk_embeddings WHERE document_id = $1")
        .bind(did)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE knowledge_document_processing_spans SET status = 'failed', finished_at = now()
             WHERE document_id = $1 AND name = 'embedding'",
    )
    .bind(did)
    .execute(&pool)
    .await
    .unwrap();
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let started2: String = sqlx::query_scalar(
        "SELECT started_at::text FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND name = 'docreader'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(started, started2, "docreader must not rerun");
    let chunk_ids2: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM knowledge_chunks WHERE document_id = $1 ORDER BY id")
            .bind(did)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(chunk_ids, chunk_ids2);
    let emb: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_chunk_embeddings WHERE document_id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(emb, chunk_ids.len() as i64);
}

#[tokio::test]
async fn convert_simple_txt_sets_processing_and_span() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "W", "w")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"hello worker");
    write_blob(&hash, b"hello worker").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "a",
            file_name: "a.txt",
            file_size: 12,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let status: String =
        sqlx::query_scalar("SELECT parse_status FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "processing");
    let span: String = sqlx::query_scalar(
        "SELECT status FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND name = 'docreader'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(span, "done");
    let stages: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, status FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND kind = 'stage' ORDER BY name",
    )
    .bind(did)
    .fetch_all(&pool)
    .await
    .unwrap();
    let map: std::collections::HashMap<_, _> = stages.into_iter().collect();
    assert_eq!(map.get("docreader").map(String::as_str), Some("done"));
    assert_eq!(map.get("chunking").map(String::as_str), Some("done"));
    assert_eq!(map.get("embedding").map(String::as_str), Some("done"));
    assert_eq!(map.get("multimodal").map(String::as_str), Some("skipped"));
    assert_eq!(map.get("postprocess").map(String::as_str), Some("running"));
    assert!(platform::blob_exists(&format!("{hash}.md")));
    let enabled: String =
        sqlx::query_scalar("SELECT enable_status FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(enabled, "enabled");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(n >= 1, "convert must persist chunks");
    let en: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_chunk_embeddings WHERE document_id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(en, n);
}

#[tokio::test]
async fn convert_pdf_without_reader_fails_immediately() {
    let _g = db_lock().await;
    unsafe { std::env::remove_var("DOCREADER_ADDR") };
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "W2", "w2")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"%PDF-1.4");
    write_blob(&hash, b"%PDF-1.4").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "p",
            file_name: "p.pdf",
            file_size: 8,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let (status, err): (String, String) = sqlx::query_as(
        "SELECT parse_status, COALESCE(error_message,'') FROM knowledge_documents WHERE id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(err.contains("DOCREADER_ADDR"), "{err}");
    let cancelled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND status = 'cancelled'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        cancelled >= 1,
        "failed docreader must cancel dependent stages, got {cancelled}"
    );
    let post: Option<String> = sqlx::query_scalar(
        "SELECT status FROM knowledge_document_processing_spans
             WHERE document_id = $1 AND name = 'postprocess'",
    )
    .bind(did)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_ne!(post.as_deref(), Some("running"));
}

#[tokio::test]
async fn convert_markdown_with_image_enqueues_multimodal() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Mm", "mm")
        .await
        .unwrap();
    sqlx::query(
            "UPDATE knowledge_product_versions SET image_processing_config = '{\"enable_multimodel\":true}'::jsonb
             WHERE id = $1",
        )
        .bind(seeded.library_version_id)
        .execute(&pool)
        .await
        .unwrap();
    let body = b"See ![p](images/p1.jpg) in the guide.";
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(body);
    write_blob(&hash, body).unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "g",
            file_name: "g.md",
            file_size: body.len() as i64,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    if platform::vlm_configured() {
        let Ok(storage) = platform::oxana_connect() else {
            eprintln!("skip: redis down");
            return;
        };
        let n = storage
            .enqueued_count(platform::MultimodalQueue)
            .await
            .unwrap();
        assert!(n >= 1, "image:multimodal must be enqueued, got {n}");
        assert_eq!(knowledge::enrichment::pending_count(did), Some(1));
        let _ = storage.wipe_queue(platform::MultimodalQueue).await;
    } else {
        let (status, err): (String, String) = sqlx::query_as(
            "SELECT parse_status, COALESCE(error_message,'') FROM knowledge_documents WHERE id = $1",
        )
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "finalizing");
        assert!(err.contains("ocr_error"), "{err}");
        let ready: bool =
            sqlx::query_scalar("SELECT index_ready FROM knowledge_documents WHERE id = $1")
                .bind(did)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!ready, "images without VLM must not be searchable");
    }
}

#[tokio::test]
async fn convert_audio_without_asr_fails_immediately() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "W3", "w3")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"RIFF");
    write_blob(&hash, b"RIFF").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "a",
            file_name: "a.wav",
            file_size: 4,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let (status, err): (String, String) = sqlx::query_as(
        "SELECT parse_status, COALESCE(error_message,'') FROM knowledge_documents WHERE id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(err.contains("ASR"), "{err}");
}

#[tokio::test]
async fn convert_audio_stub_writes_markdown() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "W4", "w4")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE knowledge_product_versions SET asr_model_id = 'stub-asr',
                asr_config = '{\"enabled\":true}'::jsonb WHERE id = $1",
    )
    .bind(seeded.library_version_id)
    .execute(&pool)
    .await
    .unwrap();
    let did = Uuid::new_v4();
    let bytes = b"RIFFWAVE";
    let hash = platform::sha256_hex(bytes);
    write_blob(&hash, bytes).unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "a",
            file_name: "talk.wav",
            file_size: bytes.len() as i64,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let status: String =
        sqlx::query_scalar("SELECT parse_status FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "processing");
    let md = String::from_utf8(platform::read_blob(&format!("{hash}.md")).unwrap()).unwrap();
    assert_eq!(md, "[stub-asr:talk.wav:8]");
}

#[test]
fn stored_url_blob_is_detected() {
    let (ok, url) = knowledge::ingest::parse_stored_url(b"url:https://docs.example/a.md");
    assert!(ok);
    assert_eq!(url, "https://docs.example/a.md");
    assert!(!knowledge::ingest::parse_stored_url(b"hello").0);
    assert!(!knowledge::ingest::parse_stored_url(b"url:ftp://x").0);
}

#[tokio::test]
async fn convert_passages_skips_reader_and_indexes_each() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Wp", "wp")
        .await
        .unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"unused");
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "p",
            file_name: "p.txt",
            file_size: 6,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(
        &pool,
        did,
        1,
        &["first passage".into(), "second passage".into()],
        false,
    )
    .await
    .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM knowledge_chunks WHERE document_id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2);
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM knowledge_chunks WHERE document_id = $1 ORDER BY content",
    )
    .bind(did)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(texts, vec!["first passage", "second passage"]);
    knowledge::set_document_source(
        &pool,
        did,
        "passage",
        &["first passage".into(), "second passage".into()],
    )
    .await
    .unwrap();
    let attempt = knowledge::mark_reparse_queued(&pool, did).await.unwrap();
    process_reparse_pg(&pool, did, attempt).await.unwrap();
    process_reparse_pg(&pool, did, attempt).await.unwrap();
    let replay_attempt = knowledge::mark_reparse_queued(&pool, did).await.unwrap();
    assert_eq!(replay_attempt, attempt);
    let kind: String = sqlx::query_scalar("SELECT type FROM knowledge_documents WHERE id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kind, "passage");
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM knowledge_documents WHERE id = $1")
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempt, replay_attempt);
}

#[tokio::test]
async fn convert_url_without_reader_fails_immediately() {
    let _g = db_lock().await;
    unsafe { std::env::remove_var("DOCREADER_ADDR") };
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Wu", "wu")
        .await
        .unwrap();
    let body = b"url:https://example.com/doc";
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(body);
    write_blob(&hash, body).unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "u",
            file_name: "remote.md",
            file_size: body.len() as i64,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    convert_document(&pool, did, 1, &[], false).await.unwrap();
    let (status, err): (String, String) = sqlx::query_as(
        "SELECT parse_status, COALESCE(error_message,'') FROM knowledge_documents WHERE id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(err.contains("DOCREADER_ADDR"), "{err}");
}

#[tokio::test]
async fn wiki_ingest_job_is_direct_idempotent_and_finalizes() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Ww", "ww")
        .await
        .unwrap();
    let vid = seeded.library_version_id;
    sqlx::query("UPDATE knowledge_product_versions SET indexing_strategy='{\"vector\":false,\"keyword\":true,\"wiki\":true,\"graph\":false}'::jsonb WHERE id=$1").bind(vid).execute(&pool).await.unwrap();
    let did = Uuid::new_v4();
    let hash = platform::sha256_hex(b"wiki body");
    write_blob(&hash, b"wiki body").unwrap();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: vid,
            title: &did.to_string(),
            file_name: "w.txt",
            file_size: 9,
            file_hash: &hash,
            object_ref: &format!("objects/{hash}"),
        },
    )
    .await
    .unwrap();
    knowledge::set_document_progress(&pool, did, knowledge::ParseStatus::Finalizing, 1)
        .await
        .unwrap();
    let cid = Uuid::new_v4();
    knowledge::replace_document_chunks(
        &pool,
        did,
        &[knowledge::Chunk {
            id: cid,
            document_id: did,
            product_version_id: vid,
            chunk_type: "text".into(),
            content: "wiki body about the product".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 27,
            parent_chunk_id: None,
            generated_questions: vec![],
            source_locator: None,
        }],
        &[],
    )
    .await
    .unwrap();
    knowledge::workflow::put(&pool, did, vid, 1, knowledge::workflow::Work::Wiki)
        .await
        .unwrap();
    if let Err(error) = process_wiki_ingest(&pool, vid, did, knowledge::wiki::OP_INGEST, 1).await {
        assert!(error.contains("Oxana Redis is not configured"), "{error}");
    }
    process_wiki_finalize(&pool, vid, did, 1).await.unwrap();
    let postgres_queue_tables: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.task_pending_ops') IS NOT NULL
                 OR to_regclass('public.task_dead_letters') IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!postgres_queue_tables);
    let (status, pending): (String, i32) = sqlx::query_as(
        "SELECT parse_status, pending_subtasks_count FROM knowledge_documents WHERE id = $1",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(status, "completed");
    let completed: bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_job_receipts WHERE document_id=$1 AND attempt=1 AND job_key='wiki')")
        .bind(did).fetch_one(&pool).await.unwrap();
    assert!(completed, "Wiki completion must be durably acknowledged");
    let pages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_wiki_pages WHERE product_version_id = $1 AND status = 'published'",
    )
    .bind(vid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(pages >= 1, "wiki page persisted");
    let wiki_chunks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_chunks WHERE document_id = $1 AND chunk_type = 'wiki_page'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(wiki_chunks >= 1, "wiki_page chunk persisted");
    let original_page: (Uuid, String, serde_json::Value) = sqlx::query_as(
        "SELECT id,content,source_refs FROM knowledge_wiki_pages WHERE product_version_id=$1
               AND page_type='summary' AND source_refs @> jsonb_build_array($2::text) ORDER BY slug LIMIT 1",
    )
    .bind(vid)
    .bind(did.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();

    let mut concurrent_ids = Vec::new();
    for suffix in ["two", "three"] {
        let document_id = Uuid::new_v4();
        concurrent_ids.push(document_id);
        insert_document(
            &pool,
            knowledge::NewDocument {
                id: document_id,
                product_version_id: vid,
                title: &document_id.to_string(),
                file_name: &format!("w-{suffix}.txt"),
                file_size: 9,
                file_hash: &hash,
                object_ref: &format!("objects/{hash}"),
            },
        )
        .await
        .unwrap();
        knowledge::set_document_progress(&pool, document_id, knowledge::ParseStatus::Finalizing, 1)
            .await
            .unwrap();
        knowledge::workflow::put(&pool, document_id, vid, 1, knowledge::workflow::Work::Wiki)
            .await
            .unwrap();
        let chunk_id = Uuid::new_v4();
        knowledge::replace_document_chunks(
            &pool,
            document_id,
            &[knowledge::Chunk {
                id: chunk_id,
                document_id,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "wiki body about the product".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 27,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            }],
            &[],
        )
        .await
        .unwrap();
    }
    let left_pool = pool.clone();
    let right_pool = pool.clone();
    let left = concurrent_ids[0];
    let right = concurrent_ids[1];
    let (left_result, right_result) = tokio::join!(
        process_wiki_ingest(&left_pool, vid, left, knowledge::wiki::OP_INGEST, 1),
        process_wiki_ingest(&right_pool, vid, right, knowledge::wiki::OP_INGEST, 1),
    );
    for result in [left_result, right_result] {
        if let Err(error) = result {
            assert!(error.contains("Oxana Redis is not configured"), "{error}");
        }
    }
    for document_id in [did, left, right] {
        let owned_page: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM knowledge_wiki_pages WHERE product_version_id=$1
                   AND source_refs @> jsonb_build_array($2::text))",
        )
        .bind(vid)
        .bind(document_id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            owned_page,
            "each concurrent document must retain source ownership"
        );
    }
    let original_page_after: (Uuid, String, serde_json::Value) =
        sqlx::query_as("SELECT id,content,source_refs FROM knowledge_wiki_pages WHERE id=$1")
            .bind(original_page.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        original_page, original_page_after,
        "a second document job must not rewrite an unrelated page"
    );

    process_wiki_ingest(&pool, vid, left, knowledge::wiki::OP_RETRACT, 1)
        .await
        .unwrap_or_else(|error| {
            assert!(error.contains("Oxana Redis is not configured"), "{error}");
        });
    let retracted_source_remains: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_wiki_pages WHERE product_version_id=$1
               AND source_refs @> jsonb_build_array($2::text))",
    )
    .bind(vid)
    .bind(left.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!retracted_source_remains);
    let survivor_is_searchable: bool = sqlx::query_scalar(
        "SELECT EXISTS(
                SELECT 1 FROM knowledge_wiki_pages page
                JOIN knowledge_chunks chunk ON chunk.product_version_id=page.product_version_id
                    AND chunk.chunk_type='wiki_page' AND chunk.context_header=page.slug
                WHERE page.product_version_id=$1
                  AND page.source_refs @> jsonb_build_array($2::text)
                  AND page.content<>'' AND chunk.content<>''
             )",
    )
    .bind(vid)
    .bind(right.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(survivor_is_searchable);

    let before_failure: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM knowledge_wiki_pages WHERE product_version_id=$1),
                    (SELECT count(*) FROM knowledge_wiki_folders WHERE product_version_id=$1),
                    (SELECT count(*) FROM knowledge_chunks WHERE product_version_id=$1 AND chunk_type='wiki_page')",
        )
        .bind(vid)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE FUNCTION kb_test_reject_wiki_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'forced wiki write failure'; END $$")
            .execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER kb_test_reject_wiki_write BEFORE INSERT OR UPDATE OR DELETE ON knowledge_wiki_pages FOR EACH ROW EXECUTE FUNCTION kb_test_reject_wiki_write()")
            .execute(&pool).await.unwrap();
    let pages = knowledge::list_wiki_pages(&pool, vid).await.unwrap();
    let mut changed_page = pages
        .into_iter()
        .find(|page| page.product_version_id == vid && page.source_refs.contains(&right))
        .unwrap();
    changed_page.content.push_str(" forced change");
    let folder_rows = sqlx::query(
        "SELECT id, product_version_id, parent_id, name, path, depth, sort_order
             FROM knowledge_wiki_folders
             WHERE product_version_id = $1 AND deleted_at IS NULL",
    )
    .bind(vid)
    .fetch_all(&pool)
    .await
    .unwrap();
    let changed_folders = folder_rows
        .into_iter()
        .map(|row| knowledge::WikiFolder {
            id: row.get("id"),
            product_version_id: row.get("product_version_id"),
            parent_id: row.get("parent_id"),
            name: row.get("name"),
            path: row.get("path"),
            depth: row.get("depth"),
            sort_order: row.get("sort_order"),
        })
        .collect::<Vec<_>>();
    let source_generations = [(left, 1), (right, 1)];
    assert!(
        knowledge::persist_wiki_changes_atomic(
            &pool,
            knowledge::WikiAtomicChanges {
                version_id: vid,
                pages: &[changed_page],
                removed_page_ids: &[],
                folders: &changed_folders,
                removed_folder_ids: &[],
                changed_slugs: &[],
                chunks: &[],
                embeddings: &[],
                source_generations: &source_generations,
                guard: None,
            },
        )
        .await
        .is_err()
    );
    sqlx::query("DROP TRIGGER kb_test_reject_wiki_write ON knowledge_wiki_pages")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION kb_test_reject_wiki_write()")
        .execute(&pool)
        .await
        .unwrap();
    let after_failure: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM knowledge_wiki_pages WHERE product_version_id=$1),
                    (SELECT count(*) FROM knowledge_wiki_folders WHERE product_version_id=$1),
                    (SELECT count(*) FROM knowledge_chunks WHERE product_version_id=$1 AND chunk_type='wiki_page')",
        )
        .bind(vid)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before_failure, after_failure,
        "Wiki publication must roll back atomically"
    );
}

#[tokio::test]
async fn wiki_disabled_skips_without_error() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Wn", "wn")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE knowledge_product_versions SET indexing_strategy = '{\"wiki\":false}'::jsonb WHERE id = $1",
    )
    .bind(seeded.library_version_id)
    .execute(&pool)
    .await
    .unwrap();
    process_wiki_ingest(
        &pool,
        seeded.library_version_id,
        Uuid::new_v4(),
        knowledge::wiki::OP_INGEST,
        1,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn version_clone_worker_copies_doc_and_sets_active() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Wc", "wc")
        .await
        .unwrap();
    let src = seeded.library_version_id;
    let src_doc = Uuid::new_v4();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: src_doc,
            product_version_id: src,
            title: "iso",
            file_name: "iso.txt",
            file_size: 3,
            file_hash: &platform::sha256_hex(src_doc.as_bytes()),
            object_ref: &platform::object_ref(&platform::sha256_hex(src_doc.as_bytes())),
        },
    )
    .await
    .unwrap();
    let dst = Uuid::new_v4();
    knowledge::insert_version_cloning(&pool, dst, seeded.library_id, "2026", src)
        .await
        .unwrap();
    process_version_clone(
        &pool,
        &VersionCloneJob {
            source_version_id: src,
            target_version_id: dst,
            diffs: serde_json::json!([]),
            make_current: false,
            task_type: platform::TYPE_VERSION_CLONE.into(),
        },
    )
    .await
    .unwrap();
    let src_n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_documents WHERE product_version_id = $1",
    )
    .bind(src)
    .fetch_one(&pool)
    .await
    .unwrap();
    let dst_n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_documents WHERE product_version_id = $1",
    )
    .bind(dst)
    .fetch_one(&pool)
    .await
    .unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status FROM knowledge_product_versions WHERE id = $1")
            .bind(dst)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(src_n, 1);
    assert_eq!(dst_n, 1);
    assert_eq!(status, "active");
    let dst_id: Uuid =
        sqlx::query_scalar("SELECT id FROM knowledge_documents WHERE product_version_id = $1")
            .bind(dst)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(dst_id, src_doc);
}

#[tokio::test]
async fn worker_shutdown_state_is_persistent() {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    stop_tx.send(true).unwrap();

    tokio::time::timeout(
        std::time::Duration::from_millis(100),
        wait_for_worker_shutdown(stop_rx),
    )
    .await
    .expect("a receiver created before shutdown must observe the persisted stop state");
}

#[tokio::test]
async fn process_post_process_clone_keep_requires_typed_wiki_delivery() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Pp", "pp")
        .await
        .unwrap();
    sqlx::query("UPDATE knowledge_product_versions SET indexing_strategy='{\"vector\":false,\"keyword\":true,\"wiki\":true,\"graph\":false}'::jsonb WHERE id=$1").bind(seeded.library_version_id).execute(&pool).await.unwrap();
    let did = Uuid::new_v4();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "keep",
            file_name: "keep.txt",
            file_size: 8,
            file_hash: &platform::sha256_hex(did.as_bytes()),
            object_ref: &platform::object_ref(&platform::sha256_hex(did.as_bytes())),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE knowledge_documents SET enable_status='enabled' WHERE id=$1")
        .bind(did)
        .execute(&pool)
        .await
        .unwrap();
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    let cid = Uuid::new_v4();
    knowledge::replace_document_chunks(
        &pool,
        did,
        &[knowledge::Chunk {
            id: cid,
            document_id: did,
            product_version_id: seeded.library_version_id,
            chunk_type: "text".into(),
            content: "throughput keep".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 15,
            parent_chunk_id: None,
            generated_questions: vec![],
            source_locator: None,
        }],
        &[knowledge::ChunkEmbedding {
            chunk_id: cid,
            product_version_id: seeded.library_version_id,
            document_id: did,
            content: "throughput keep".into(),
            vector: vec![0.1; knowledge::models::EMBEDDING_DIM],
            tsv: String::new(),
        }],
    )
    .await
    .unwrap();
    knowledge::workflow::put(
        &pool,
        did,
        seeded.library_version_id,
        1,
        knowledge::workflow::Work::Postprocess {
            clone_keep: true,
            render_source: None,
        },
    )
    .await
    .unwrap();
    if let Err(error) = process_post_process(&pool, did, seeded.library_version_id, true, 1).await {
        assert!(error.contains("Oxana Redis is not configured"), "{error}");
    }
    let status: String =
        sqlx::query_scalar("SELECT parse_status FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    let pending: i32 =
        sqlx::query_scalar("SELECT pending_subtasks_count FROM knowledge_documents WHERE id = $1")
            .bind(did)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "finalizing");
    assert!(
        pending >= 1,
        "typed Wiki work must remain counted until its Oxana job settles"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_post_process_writes_summary_and_keeps_question_payload_closed() {
    let _g = db_lock().await;
    let Ok(pool) = connect().await else {
        eprintln!("skip: postgres down");
        return;
    };
    require_test_schema(&pool).await;
    let owner = Uuid::new_v4();
    insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
        .await
        .unwrap();
    let seeded = create_workspace_with_library(&pool, owner, "Sm", "sm")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE knowledge_product_versions SET summary_model_id = 'stub-chat' WHERE id = $1",
    )
    .bind(seeded.library_version_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE knowledge_product_versions SET indexing_strategy='{\"vector\":false,\"keyword\":true,\"wiki\":false,\"graph\":false}'::jsonb WHERE id=$1").bind(seeded.library_version_id).execute(&pool).await.unwrap();
    let did = Uuid::new_v4();
    insert_document(
        &pool,
        knowledge::NewDocument {
            id: did,
            product_version_id: seeded.library_version_id,
            title: "spec",
            file_name: "spec.txt",
            file_size: 80,
            file_hash: &platform::sha256_hex(did.as_bytes()),
            object_ref: &platform::object_ref(&platform::sha256_hex(did.as_bytes())),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE knowledge_documents SET enable_status='enabled' WHERE id=$1")
        .bind(did)
        .execute(&pool)
        .await
        .unwrap();
    knowledge::set_parse_status(&pool, did, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    let body = "The product delivers forty gigabit throughput on the line card. \
                    Operators use this guide to install the switch in a rack and verify ISO9001.";
    let cid = Uuid::new_v4();
    knowledge::replace_document_chunks(
        &pool,
        did,
        &[knowledge::Chunk {
            id: cid,
            document_id: did,
            product_version_id: seeded.library_version_id,
            chunk_type: "text".into(),
            content: body.into(),
            context_header: String::new(),
            start_at: 0,
            end_at: body.len() as i32,
            parent_chunk_id: None,
            generated_questions: vec![],
            source_locator: None,
        }],
        &[knowledge::ChunkEmbedding {
            chunk_id: cid,
            product_version_id: seeded.library_version_id,
            document_id: did,
            content: body.into(),
            vector: vec![0.1; knowledge::models::EMBEDDING_DIM],
            tsv: String::new(),
        }],
    )
    .await
    .unwrap();
    knowledge::workflow::put(
        &pool,
        did,
        seeded.library_version_id,
        1,
        knowledge::workflow::Work::Image {
            image_key: "images/p1.jpg".into(),
            image_source_type: "scanned_pdf".into(),
        },
    )
    .await
    .unwrap();
    let image = process_image_pg(&pool, did, "images/p1.jpg", "scanned_pdf", true, true, 1).await;
    if platform::vlm_configured() {
        image.unwrap();
        let text_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_chunks WHERE document_id = $1 AND chunk_type = 'text'",
        )
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text_n, 1, "multimodal append must keep text chunks");
        let ocr_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_chunks WHERE document_id = $1 AND chunk_type = 'image_ocr'",
        )
        .bind(did)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(ocr_n >= 1, "multimodal OCR chunk persisted");
    } else {
        assert!(image.is_err(), "no VLM must not stub OCR chunks");
    }

    knowledge::workflow::put(
        &pool,
        did,
        seeded.library_version_id,
        1,
        knowledge::workflow::Work::Postprocess {
            clone_keep: false,
            render_source: None,
        },
    )
    .await
    .unwrap();
    process_post_process(&pool, did, seeded.library_version_id, false, 1)
        .await
        .unwrap();
    let _ = process_summary_pg(&pool, did, 1, false).await;
    let _ = knowledge::pipeline::run_questions(&pool, did, &[cid], &[], &[], 1).await;
    let summaries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_chunks WHERE document_id = $1 AND chunk_type = 'summary'",
    )
    .bind(did)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(summaries >= 1, "summary chunk persisted");
    let qs: serde_json::Value =
        sqlx::query_scalar("SELECT generated_questions FROM knowledge_chunks WHERE id = $1")
            .bind(cid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        qs.as_array().is_some(),
        "generated_questions must remain a closed array: {qs}"
    );
}

#[tokio::test]
async fn semantic_index_v2_business_lifecycle_is_fenced() {
    use knowledge::knowledge_index_v2::SemanticIndexPreparationV2;
    use knowledge::knowledge_retrieval::{
        EMBEDDING_DIMENSION_V2, EMBEDDING_OUTPUT_NORMALIZATION_VERSION_V2,
        EMBEDDING_PROVIDER_PROTOCOL_VERSION_V2, EMBEDDING_REVISION_SCHEMA_V2, EmbeddingRevisionV2,
    };

    let _g = db_lock().await;
    let pool = match connect().await {
        Ok(pool) => pool,
        Err(error)
            if std::env::var("KNOWLEDGEBRAIN_REQUIRE_POSTGRES_TESTS").as_deref() == Ok("1") =>
        {
            panic!("required semantic-index V2 PostgreSQL test unavailable: {error}")
        }
        Err(error) => {
            eprintln!("skip: postgres down: {error}");
            return;
        }
    };
    require_test_schema(&pool).await;
    let schema_ready: bool =
        sqlx::query_scalar("SELECT to_regclass('knowledge_semantic_index_intents') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap_or(false);
    if !schema_ready {
        if std::env::var("KNOWLEDGEBRAIN_REQUIRE_POSTGRES_TESTS").as_deref() == Ok("1") {
            panic!("required semantic-index V2 schema is unavailable");
        }
        eprintln!("skip: semantic-index V2 schema unavailable");
        return;
    }

    let workspace_id = Uuid::new_v4();
    let product_id = Uuid::new_v4();
    let version_id = Uuid::new_v4();
    let document_id = Uuid::new_v4();
    let chunk_id = Uuid::new_v4();
    let file_hash = platform::sha256_hex(document_id.as_bytes());
    let object_ref = format!("objects/{file_hash}");
    let revision = EmbeddingRevisionV2 {
        schema_version: EMBEDDING_REVISION_SCHEMA_V2,
        provider_protocol_version: EMBEDDING_PROVIDER_PROTOCOL_VERSION_V2.into(),
        provider_model_identifier: format!("lifecycle-v2-{version_id}@2025-01-15"),
        provider_model_revision_sha256: platform::sha256_hex(b"lifecycle-v2-model"),
        endpoint_config_sha256: platform::sha256_hex(b"lifecycle-v2-endpoint"),
        endpoint_identity: "https://embeddings.example.test/v1/embeddings".into(),
        dimension: EMBEDDING_DIMENSION_V2,
        request_config_sha256: EmbeddingRevisionV2::canonical_request_config_sha256(),
        output_normalization_version: EMBEDDING_OUTPUT_NORMALIZATION_VERSION_V2.into(),
    };
    let revision_sha256 = revision.sha256().unwrap();

    insert_user(
        &pool,
        workspace_id,
        &format!("{workspace_id}@worker.test"),
        None,
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO knowledge_workspaces(id,name,slug,kind,owner_user_id) VALUES($1,'semantic lifecycle',$2,'product_line',$1)")
            .bind(workspace_id)
            .bind(format!("semantic-lifecycle-{workspace_id}"))
            .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_products(id,workspace_id,kind,name,slug) VALUES($1,$2,'product','semantic lifecycle',$3)")
            .bind(product_id).bind(workspace_id)
            .bind(format!("semantic-lifecycle-{product_id}"))
            .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO knowledge_product_versions(id,product_id,label,status) VALUES($1,$2,'v2','active')",
    )
    .bind(version_id)
    .bind(product_id)
    .execute(&pool)
    .await
    .unwrap();

    let unbound =
        knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap();
    assert_eq!(unbound, SemanticIndexPreparationV2::Unbound);

    sqlx::query("INSERT INTO knowledge_embedding_revisions(revision_sha256,canonical_revision_payload,schema_version,provider_protocol_version,provider_model_identifier,provider_model_revision_sha256,endpoint_config_sha256,endpoint_identity,dimension,request_config_sha256,output_normalization_version,credential_ref) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'env:KNOWLEDGEBRAIN_TEST_MISSING_SEMANTIC_V2')")
            .bind(&revision_sha256)
            .bind(revision.canonical_bytes().unwrap())
            .bind(i16::try_from(revision.schema_version).unwrap())
            .bind(&revision.provider_protocol_version)
            .bind(&revision.provider_model_identifier)
            .bind(&revision.provider_model_revision_sha256)
            .bind(&revision.endpoint_config_sha256)
            .bind(&revision.endpoint_identity)
            .bind(i32::try_from(revision.dimension).unwrap())
            .bind(&revision.request_config_sha256)
            .bind(&revision.output_normalization_version)
            .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_product_version_embedding_bindings(product_version_id,embedding_revision_sha256) VALUES($1,$2)")
            .bind(version_id).bind(&revision_sha256).execute(&pool).await.unwrap();

    let empty_intent =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected empty bound intent, got {other:?}"),
        };
    let empty_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::new()),
    };
    process_semantic_index_intent_v2(
        &pool,
        empty_intent.id,
        empty_intent.target_revision,
        Some(&empty_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(empty_provider.calls.load(Ordering::SeqCst), 0);
    let empty_completed = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        empty_intent.id,
        empty_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        empty_completed.status,
        knowledge::SemanticIndexIntentStatus::Completed
    );
    sqlx::query("INSERT INTO platform_objects(object_ref,content_sha256,media_type,byte_length,state) VALUES($1,$2,'text/plain',0,'available')")
            .bind(&object_ref).bind(&file_hash).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO platform_object_references(object_ref,owner_kind,owner_id,occurrence) VALUES($1,'knowledge_document',$2,'original')")
            .bind(&object_ref).bind(document_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_documents(id,product_version_id,title,parse_status,pending_subtasks_count,summary_status,enable_status,index_ready,file_name,byte_length,content_sha256,object_ref) VALUES($1,$2,'lifecycle','finalizing',1,'pending','enabled',true,$3,0,$4,$5)")
            .bind(document_id).bind(version_id).bind(format!("{document_id}.txt"))
            .bind(&file_hash).bind(&object_ref).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_chunks(id,product_version_id,document_id,chunk_type,content,context_header) VALUES($1,$2,$3,'text','settled source','# lifecycle')")
            .bind(chunk_id).bind(version_id).bind(document_id).execute(&pool).await.unwrap();

    assert_eq!(
        knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap(),
        SemanticIndexPreparationV2::PendingDerived
    );
    knowledge::set_document_progress(&pool, document_id, knowledge::ParseStatus::Completed, 0)
        .await
        .unwrap();
    knowledge::set_summary_status(&pool, document_id, knowledge::SummaryStatus::Completed)
        .await
        .unwrap();
    let source_intent =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected settled source intent, got {other:?}"),
        };
    let scheduled_targets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let first_calls = scheduled_targets.clone();
    assert!(
        knowledge::pipeline::schedule_semantic_index_v2_if_ready_with(
            &pool,
            version_id,
            move |id, revision| {
                let first_calls = first_calls.clone();
                async move {
                    first_calls.lock().unwrap().push((id, revision));
                    Ok(None)
                }
            }
        )
        .await
        .is_err(),
        "queue unavailability must remain an Oxana-retryable parent error"
    );
    let second_calls = scheduled_targets.clone();
    knowledge::pipeline::schedule_semantic_index_v2_if_ready_with(
        &pool,
        version_id,
        move |id, revision| {
            let second_calls = second_calls.clone();
            async move {
                second_calls.lock().unwrap().push((id, revision));
                Ok(Some("accepted".into()))
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        scheduled_targets.lock().unwrap().as_slice(),
        &[
            (source_intent.id, source_intent.target_revision),
            (source_intent.id, source_intent.target_revision),
        ],
        "parent retry must replay the same unique business target"
    );
    assert_eq!(
        knowledge::document_parse_status(&pool, document_id)
            .await
            .unwrap(),
        Some(knowledge::ParseStatus::Completed),
        "V2 enqueue failure must not rewrite completed V1 status"
    );

    let unavailable_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::from([
            LifecycleProviderResult::Unavailable,
            LifecycleProviderResult::Unavailable,
            LifecycleProviderResult::Unavailable,
            LifecycleProviderResult::Unavailable,
        ])),
    };
    for _ in 0..=platform::SEMANTIC_INDEX_V2_MAX_RETRY {
        assert!(
            process_semantic_index_intent_v2(
                &pool,
                source_intent.id,
                source_intent.target_revision,
                Some(&unavailable_provider),
                None,
            )
            .await
            .is_err()
        );
    }
    let retryable = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        source_intent.id,
        source_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        retryable.status,
        knowledge::SemanticIndexIntentStatus::Pending
    );
    assert_eq!(
        retryable.last_error_code.as_deref(),
        Some("PROVIDER_UNAVAILABLE")
    );

    assert_eq!(unavailable_provider.calls.load(Ordering::SeqCst), 4);
    // A fresh provider instance models native dead-job revival: the
    // business target remained pending and the same envelope can run again.
    let restarted_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::from([LifecycleProviderResult::Success])),
    };
    process_semantic_index_intent_v2(
        &pool,
        source_intent.id,
        source_intent.target_revision,
        Some(&restarted_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(restarted_provider.calls.load(Ordering::SeqCst), 1);
    let ready = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        source_intent.id,
        source_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        ready.status,
        knowledge::SemanticIndexIntentStatus::Completed
    );
    assert_eq!(
        ready.generation_marker_sha256.as_deref(),
        Some(source_intent.source_snapshot_sha256.as_str())
    );
    let complete_generation: bool = sqlx::query_scalar(
            "SELECT EXISTS(
               SELECT 1
                 FROM knowledge_product_version_keyword_generations keyword_generation
                 JOIN knowledge_product_version_vector_generations vector_generation
                   ON vector_generation.product_version_id=keyword_generation.product_version_id
                  AND vector_generation.embedding_revision_sha256=keyword_generation.embedding_revision_sha256
                  AND vector_generation.source_snapshot_sha256=keyword_generation.source_snapshot_sha256
                 JOIN knowledge_semantic_index_intents intent
                   ON intent.product_version_id=keyword_generation.product_version_id
                  AND intent.embedding_revision_sha256=keyword_generation.embedding_revision_sha256
                  AND intent.source_snapshot_sha256=keyword_generation.source_snapshot_sha256
                  AND intent.status='completed'
                  AND intent.generation_marker_sha256=intent.source_snapshot_sha256
                WHERE keyword_generation.product_version_id=$1
                  AND keyword_generation.source_snapshot_sha256=$2)",
        )
        .bind(version_id)
        .bind(&source_intent.source_snapshot_sha256)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(complete_generation);
    process_semantic_index_intent_v2(
        &pool,
        source_intent.id,
        source_intent.target_revision,
        Some(&restarted_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        restarted_provider.calls.load(Ordering::SeqCst),
        1,
        "duplicate delivery must noop"
    );
    let v1_ready: bool =
        sqlx::query_scalar("SELECT index_ready FROM knowledge_documents WHERE id=$1")
            .bind(document_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(v1_ready, "V1 document readiness must remain unchanged");

    sqlx::query("UPDATE knowledge_chunks SET content='aba generation b' WHERE id=$1")
        .bind(chunk_id)
        .execute(&pool)
        .await
        .unwrap();
    let aba_b =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected ABA generation B target, got {other:?}"),
        };
    let aba_b_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::new()),
    };
    process_semantic_index_intent_v2(
        &pool,
        aba_b.id,
        aba_b.target_revision,
        Some(&aba_b_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(aba_b_provider.calls.load(Ordering::SeqCst), 1);

    sqlx::query("UPDATE knowledge_chunks SET content='settled source' WHERE id=$1")
        .bind(chunk_id)
        .execute(&pool)
        .await
        .unwrap();
    let aba_a =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected a new ABA generation A target, got {other:?}"),
        };
    assert_eq!(
        aba_a.source_snapshot_sha256,
        source_intent.source_snapshot_sha256
    );
    assert!(aba_a.target_revision > aba_b.target_revision);
    assert_ne!(aba_a.id, source_intent.id);

    let pending_after_provider = PendingAfterLifecycleProvider {
        pool: pool.clone(),
        document_id,
        calls: AtomicUsize::new(0),
    };
    assert!(
        process_semantic_index_intent_v2(
            &pool,
            aba_a.id,
            aba_a.target_revision,
            Some(&pending_after_provider),
            None,
        )
        .await
        .is_err(),
        "pending derived work introduced after provider I/O must fence publication"
    );
    assert_eq!(pending_after_provider.calls.load(Ordering::SeqCst), 1);
    let aba_pending = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        aba_a.id,
        aba_a.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        aba_pending.status,
        knowledge::SemanticIndexIntentStatus::Pending
    );
    sqlx::query("UPDATE knowledge_documents SET pending_subtasks_count=0 WHERE id=$1")
        .bind(document_id)
        .execute(&pool)
        .await
        .unwrap();
    let aba_retry_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::new()),
    };
    process_semantic_index_intent_v2(
        &pool,
        aba_a.id,
        aba_a.target_revision,
        Some(&aba_retry_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        aba_retry_provider.calls.load(Ordering::SeqCst),
        0,
        "the already fenced vector generation is reused without duplicate provider I/O"
    );

    let prior_marker: String = sqlx::query_scalar("SELECT source_snapshot_sha256 FROM knowledge_product_version_vector_generations WHERE product_version_id=$1")
            .bind(version_id).fetch_one(&pool).await.unwrap();
    sqlx::query("UPDATE knowledge_chunks SET content='stale source generation' WHERE id=$1")
        .bind(chunk_id)
        .execute(&pool)
        .await
        .unwrap();
    let stale_intent =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected stale source intent, got {other:?}"),
        };
    sqlx::query(
        "UPDATE knowledge_chunks SET content='new immutable source generation' WHERE id=$1",
    )
    .bind(chunk_id)
    .execute(&pool)
    .await
    .unwrap();
    let terminal_intent =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected newer source intent, got {other:?}"),
        };
    let stale_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::new()),
    };
    let stale_successor = process_semantic_index_intent_v2(
        &pool,
        stale_intent.id,
        stale_intent.target_revision,
        Some(&stale_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        stale_provider.calls.load(Ordering::SeqCst),
        0,
        "superseded delivery must not reach the provider"
    );
    let stale = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        stale_intent.id,
        stale_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        stale.status,
        knowledge::SemanticIndexIntentStatus::Superseded
    );
    assert_eq!(
        stale_successor.as_ref().map(|successor| successor.id),
        Some(terminal_intent.id),
        "stale delivery must replay exactly the current successor target"
    );
    let credential_calls = Arc::new(AtomicUsize::new(0));
    let strict = knowledge::knowledge_index_v2::StrictVectorEmbeddingClientV2::new(Arc::new(
        MissingLifecycleCredential {
            calls: credential_calls.clone(),
        },
    ))
    .unwrap();
    process_semantic_index_intent_v2(
        &pool,
        terminal_intent.id,
        terminal_intent.target_revision,
        Some(&strict),
        None,
    )
    .await
    .unwrap();
    process_semantic_index_intent_v2(
        &pool,
        terminal_intent.id,
        terminal_intent.target_revision,
        Some(&strict),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        credential_calls.load(Ordering::SeqCst),
        1,
        "terminal intent must never be reserved twice"
    );
    let terminal = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        terminal_intent.id,
        terminal_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        terminal.status,
        knowledge::SemanticIndexIntentStatus::Terminal
    );
    assert_eq!(
        terminal.last_error_code.as_deref(),
        Some("INVALID_IMMUTABLE_CONFIGURATION")
    );
    let retained_marker: String = sqlx::query_scalar("SELECT source_snapshot_sha256 FROM knowledge_product_version_vector_generations WHERE product_version_id=$1")
            .bind(version_id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        retained_marker, prior_marker,
        "failed publication must preserve the prior complete generation"
    );
    let current_snapshot = knowledge::knowledge_index_v2::source_snapshot_v2(
        &mut pool.acquire().await.unwrap(),
        version_id,
        &revision_sha256,
    )
    .await
    .unwrap()
    .0;
    let stale_ready: bool = sqlx::query_scalar(
        "SELECT EXISTS(
               SELECT 1 FROM knowledge_semantic_index_intents
                WHERE product_version_id=$1 AND embedding_revision_sha256=$2
                  AND source_snapshot_sha256=$3 AND status='completed'
                  AND generation_marker_sha256=$3)",
    )
    .bind(version_id)
    .bind(&revision_sha256)
    .bind(&current_snapshot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !stale_ready,
        "a failed new source generation must never be retrieval-ready"
    );

    sqlx::query("UPDATE knowledge_chunks SET content='revision fence generation' WHERE id=$1")
        .bind(chunk_id)
        .execute(&pool)
        .await
        .unwrap();
    let revoked_intent =
        match knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap()
        {
            SemanticIndexPreparationV2::Enqueue(intent) => intent,
            other => panic!("expected pre-revocation intent, got {other:?}"),
        };
    sqlx::query("UPDATE knowledge_embedding_revisions SET support_state='revoked',updated_at=clock_timestamp() WHERE revision_sha256=$1")
            .bind(&revision_sha256).execute(&pool).await.unwrap();
    let revoked_provider = LifecycleProvider {
        calls: AtomicUsize::new(0),
        results: std::sync::Mutex::new(VecDeque::new()),
    };
    process_semantic_index_intent_v2(
        &pool,
        revoked_intent.id,
        revoked_intent.target_revision,
        Some(&revoked_provider),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        revoked_provider.calls.load(Ordering::SeqCst),
        0,
        "revoked revision must fence before provider I/O"
    );
    let revoked = knowledge::knowledge_index_v2::semantic_index_intent_v2(
        &pool,
        revoked_intent.id,
        revoked_intent.target_revision,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        revoked.status,
        knowledge::SemanticIndexIntentStatus::Terminal
    );
    assert_eq!(
        knowledge::knowledge_index_v2::prepare_semantic_index_intent_v2(&pool, version_id)
            .await
            .unwrap(),
        SemanticIndexPreparationV2::Terminal(revoked.clone()),
        "terminal immutable generation must not be re-enqueued"
    );
}
