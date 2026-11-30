//! Run against an explicitly disposable, migrated database with OBJECT_DIR configured.
use axum::{Json, Router, routing::post};
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[path = "../../../test-support/paddle_pdf.rs"]
mod paddle_pdf;
use paddle_pdf::sample_pdf;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and local object storage"]
async fn a_nonempty_paddle_pdf_cannot_publish_an_empty_generation() {
    let dsn = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL")
        .expect("disposable test database required");
    let pool = PgPool::connect(&dsn).await.unwrap();
    let owner = Uuid::new_v4();
    knowledge::insert_user(&pool, owner, &format!("{owner}@test.invalid"), None)
        .await
        .unwrap();
    let version =
        knowledge::create_workspace_with_library(&pool, owner, "Paddle test", &owner.to_string())
            .await
            .unwrap()
            .library_version_id;
    sqlx::query("UPDATE knowledge_product_versions SET indexing_strategy=$2 WHERE id=$1")
        .bind(version)
        .bind(json!({"vector":false,"keyword":true,"wiki":false,"graph":false}))
        .execute(&pool)
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = requests.clone();
    let app = Router::new().route(
        "/layout-parsing",
        post(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Json(json!({"errorCode":0,"result":{"layoutParsingResults":[]}}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let data = sample_pdf();
    let digest = platform::sha256_hex(&data);
    platform::write_blob(&digest, &data).unwrap();
    let id = Uuid::new_v4();
    let overrides: knowledge::ProcessOverrides = serde_json::from_value(json!({
        "parser_engine_rules":[{"engine":"paddleocr_vl","file_types":["pdf"]}],
        "parser_engine_overrides":{"paddleocr_vl_endpoint":endpoint}
    }))
    .unwrap();
    knowledge::insert_ingest_document(
        &pool,
        knowledge::NewIngestDocument {
            document: knowledge::NewDocument {
                id,
                product_version_id: version,
                title: "Paddle test",
                file_name: "two.pdf",
                file_size: data.len() as i64,
                file_hash: &digest,
                object_ref: &platform::object_ref(&digest),
            },
            doc_type: "file",
            source_passages: &[],
            process_overrides: Some(&overrides),
            tag_ids: &[],
        },
    )
    .await
    .unwrap();

    let result =
        knowledge::ingest::run_convert(&pool, id, 1, &[], false, &CancellationToken::new()).await;
    server.abort();
    assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 1);
    let (status,ready,error,consumed):(String,bool,String,bool)=sqlx::query_as(
      "SELECT parse_status, index_ready, COALESCE(error_message,''), EXISTS(SELECT 1 FROM knowledge_job_receipts r WHERE r.document_id=d.id AND job_key='convert' AND r.attempt=d.attempt) FROM knowledge_documents d WHERE id=$1"
    ).bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        status, "failed",
        "ready={ready}, consumed={consumed}, outcome={result:?}"
    );
    assert!(!ready);
    assert!(!error.trim().is_empty());
    assert!(!consumed);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and local object storage"]
async fn explicit_budget_applies_to_the_actual_index_input_including_title() {
    let pool = PgPool::connect(&std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let owner = Uuid::new_v4();
    knowledge::insert_user(&pool, owner, &format!("{owner}@example.invalid"), None)
        .await
        .unwrap();
    let version =
        knowledge::create_workspace_with_library(&pool, owner, "Budget", &owner.to_string())
            .await
            .unwrap()
            .library_version_id;
    sqlx::query(
        "UPDATE knowledge_product_versions SET indexing_strategy=$2,chunking_config=$3 WHERE id=$1",
    )
    .bind(version)
    .bind(json!({"vector":false,"keyword":true}))
    .bind(json!({"token_limit":10,"languages":["zh"],"enable_parent_child":true}))
    .execute(&pool)
    .await
    .unwrap();
    for (index, passages) in [vec![], vec!["同一行".repeat(50), "另一行".repeat(50)]]
        .into_iter()
        .enumerate()
    {
        let title = "手册";
        let body = if passages.is_empty() {
            "甲乙丙丁".repeat(60)
        } else {
            passages.join("\n\n")
        };
        let (hash, object) = knowledge::put_bytes(body.as_bytes()).await.unwrap();
        let id = Uuid::new_v4();
        let name = format!("{index}.md");
        knowledge::insert_ingest_document(
            &pool,
            knowledge::NewIngestDocument {
                document: knowledge::NewDocument {
                    id,
                    product_version_id: version,
                    title,
                    file_name: &name,
                    file_size: body.len() as i64,
                    file_hash: &hash,
                    object_ref: &object,
                },
                doc_type: "manual",
                source_passages: &passages,
                process_overrides: None,
                tag_ids: &[],
            },
        )
        .await
        .unwrap();
        worker::knowledge::convert_document(&pool, id, 1, &passages, true)
            .await
            .unwrap();
        let indexed:Vec<(String,String,i32,i32)>=sqlx::query_as("SELECT e.content,c.content,c.start_offset,c.end_offset FROM knowledge_chunk_embeddings e JOIN knowledge_chunks c ON c.id=e.chunk_id WHERE c.document_id=$1 ORDER BY c.start_offset").bind(id).fetch_all(&pool).await.unwrap();
        assert!(indexed.len() > 1);
        let chars: Vec<_> = body.chars().collect();
        for (input, text, start, end) in indexed {
            assert!(input.starts_with("手册\n"));
            assert!(
                input.chars().count() <= 15,
                "indexed input length {}",
                input.chars().count()
            );
            assert_eq!(
                chars[start as usize..end as usize]
                    .iter()
                    .collect::<String>(),
                text
            );
        }
    }
}
