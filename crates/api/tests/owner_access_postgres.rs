//! Runs only against an explicitly selected disposable database; no model calls.
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    credential: (&str, &str),
    body: Value,
) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(credential.0, credential.1)
                .header("idempotency-key", Uuid::new_v4().to_string())
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        response.status(),
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn json_request(
    app: &Router,
    method: &str,
    path: &str,
    credential: (&str, &str),
    body: Value,
) -> (StatusCode, Value) {
    let (status, bytes) = request(app, method, path, credential, body).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

// The API process-wide PgPool must keep its Tokio runtime across these cases.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    })
}

#[test]
#[ignore = "requires an isolated initialized database and OBJECT_DIR"]
fn users_and_their_keys_share_identity_without_cross_owner_access() {
    runtime().block_on(owner_boundaries());
}

async fn owner_boundaries() {
    let url = std::env::var("DATABASE_URL").expect("explicit disposable database URL");
    let parsed = reqwest::Url::parse(&url).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert!(parsed.path().starts_with("/knowledgebrain_test_"));
    assert_eq!(
        std::env::var("KNOWLEDGEBRAIN_KNOWLEDGE_ENABLED").as_deref(),
        Ok("true")
    );
    let pool = PgPool::connect(&url).await.unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    knowledge::insert_user(&pool, first, &format!("{first}@isolation.test"), None)
        .await
        .unwrap();
    knowledge::insert_user(&pool, second, &format!("{second}@isolation.test"), None)
        .await
        .unwrap();
    let secret = "isolated-owner-access-test-secret";
    let first_token = format!("Bearer {}", platform::issue_jwt(first, secret).unwrap());
    let second_token = format!("Bearer {}", platform::issue_jwt(second, secret).unwrap());
    let a = ("authorization", first_token.as_str());
    let b = ("authorization", second_token.as_str());
    let app = api::router_with(api::AppState {
        jwt_secret: secret.into(),
        bootstrap_key: String::new(),
    });
    let login_before = knowledge::find_user_by_id(&pool, second)
        .await
        .unwrap()
        .unwrap();
    let (status, rejected) = json_request(
        &app,
        "PATCH",
        "/api/v1/me",
        b,
        json!({"email": "owner-review-admin"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{rejected}");
    assert_eq!(rejected["error"]["code"], "LOGIN_IDENTITY_IMMUTABLE");
    assert_eq!(
        knowledge::find_user_by_id(&pool, second)
            .await
            .unwrap()
            .unwrap(),
        login_before
    );
    assert_eq!(
        json_request(&app, "GET", "/api/v1/models", b, Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let slug = "company";
    let (status, created) = json_request(
        &app,
        "POST",
        "/api/v1/workspaces",
        a,
        json!({"name":"Owner A", "slug":slug}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let workspace: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let (status, other) = json_request(
        &app,
        "POST",
        "/api/v1/workspaces",
        b,
        json!({"name":"Owner B", "slug":slug}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "same slug is allowed for different owners: {other}"
    );
    let other_workspace = other["id"].as_str().unwrap();
    for credential in [a, b] {
        let (status, listed) =
            json_request(&app, "GET", "/api/v1/workspaces", credential, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let forbidden = if credential == a {
            other_workspace.to_owned()
        } else {
            workspace.to_string()
        };
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w["id"] != forbidden)
        );
    }
    for (method, body) in [
        ("GET", Value::Null),
        ("PATCH", json!({"name":"stolen"})),
        ("DELETE", Value::Null),
    ] {
        assert_eq!(
            json_request(
                &app,
                method,
                &format!("/api/v1/workspaces/{workspace}"),
                b,
                body
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    let (status, key) = json_request(
        &app,
        "POST",
        "/api/v1/api-keys",
        a,
        json!({"name":"owner key"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    assert_eq!(key["owner_user_id"], first.to_string());
    assert!(key.get("scopes").is_none());
    let credential = ("x-api-key", key["token"].as_str().unwrap());
    let (status, _) = json_request(
        &app,
        "PATCH",
        &format!("/api/v1/workspaces/{workspace}"),
        credential,
        json!({"name":"changed by key"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "keys have the same read/write rights as their owner"
    );
    assert_eq!(
        json_request(
            &app,
            "GET",
            &format!("/api/v1/workspaces/{other_workspace}"),
            credential,
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let keys = json_request(&app, "GET", "/api/v1/api-keys", b, Value::Null)
        .await
        .1;
    assert!(keys.as_array().unwrap().is_empty());
    assert_eq!(
        json_request(
            &app,
            "DELETE",
            &format!("/api/v1/api-keys/{}", key["id"].as_str().unwrap()),
            b,
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let product = Uuid::new_v4();
    let version = Uuid::new_v4();
    sqlx::query("INSERT INTO knowledge_products(id,workspace_id,kind,name,slug) VALUES($1,$2,'product','private','private')")
        .bind(product).bind(workspace).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_product_versions(id,product_id,label,status,indexing_strategy) VALUES($1,$2,'current','active','{\"vector\":false,\"keyword\":true,\"wiki\":false,\"graph\":false}')")
        .bind(version).bind(product).execute(&pool).await.unwrap();
    sqlx::query("UPDATE knowledge_products SET current_version_id=$1 WHERE id=$2")
        .bind(version)
        .bind(product)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        json_request(
            &app,
            "GET",
            &format!("/api/v1/products/{product}"),
            b,
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        json_request(
            &app,
            "POST",
            "/api/v1/search",
            b,
            json!({"query":"private", "product_id":product})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        json_request(
            &app,
            "POST",
            "/api/v1/match",
            b,
            json!({"query":"private", "workspace_id":workspace})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, matched) = json_request(
        &app,
        "POST",
        "/api/v1/match",
        b,
        json!({"query":"private", "scope":"product_lines"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{matched}");
    let matched: knowledge::search::MatchingResponse = serde_json::from_value(matched).unwrap();
    assert!(matched.candidates.is_empty());

    let bytes = format!("private-source-{first}").into_bytes();
    let (digest, object) = knowledge::put_bytes(&bytes).await.unwrap();
    let document = Uuid::new_v4();
    knowledge::insert_document(
        &pool,
        knowledge::NewDocument {
            id: document,
            product_version_id: version,
            title: "Private",
            file_name: "private.txt",
            file_size: bytes.len() as i64,
            file_hash: &digest,
            object_ref: &object,
        },
    )
    .await
    .unwrap();
    let path = format!("/api/v1/files?key={object}");
    let (status, downloaded) = request(&app, "GET", &path, credential, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(downloaded, bytes);
    assert_eq!(
        request(&app, "GET", &path, b, Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    let own_product = Uuid::new_v4();
    sqlx::query("INSERT INTO knowledge_products(id,workspace_id,kind,name,slug) VALUES($1,$2,'product','B product','b-product')")
        .bind(own_product).bind(Uuid::parse_str(other_workspace).unwrap()).execute(&pool).await.unwrap();
    let (list_status, _) = json_request(
        &app,
        "GET",
        &format!("/api/v1/products/{own_product}/versions/{version}/documents"),
        b,
        Value::Null,
    )
    .await;
    let (clone_status, _) = json_request(
        &app,
        "POST",
        &format!("/api/v1/products/{own_product}/versions"),
        b,
        json!({"label":"stolen-version", "clone_from":version}),
    )
    .await;
    assert_eq!(
        (list_status, clone_status),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
        "owning the path product does not authorize another product's version"
    );
    let copied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM knowledge_product_versions WHERE product_id=$1")
            .bind(own_product)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(copied, 0, "a rejected clone must not persist source data");

    // A textual mention of another owner's CAS path must not grant download rights.
    let own_version = Uuid::new_v4();
    knowledge::insert_version(
        &pool,
        own_version,
        own_product,
        "current",
        knowledge::VersionStatus::Active,
        None,
    )
    .await
    .unwrap();
    let own_document = Uuid::new_v4();
    let mention = format!("See {object}");
    let (mention_digest, mention_object) = knowledge::put_bytes(mention.as_bytes()).await.unwrap();
    knowledge::insert_document(
        &pool,
        knowledge::NewDocument {
            id: own_document,
            product_version_id: own_version,
            title: "Object mention",
            file_name: "mention.txt",
            file_size: mention.len() as i64,
            file_hash: &mention_digest,
            object_ref: &mention_object,
        },
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO knowledge_chunks(id,product_version_id,document_id,chunk_type,content) VALUES($1,$2,$3,'text',$4)")
        .bind(Uuid::new_v4()).bind(own_version).bind(own_document).bind(&mention)
        .execute(&pool).await.unwrap();
    for key in [&object, &digest] {
        let path = format!("/api/v1/products/{own_product}/versions/{own_version}/files?key={key}");
        let (status, leaked) = request(&app, "GET", &path, b, Value::Null).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a text mention must not authorize {key}"
        );
        assert_ne!(leaked, bytes);
        let path = format!("/api/v1/products/{product}/versions/{version}/files?key={key}");
        let (status, downloaded) = request(&app, "GET", &path, credential, Value::Null).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the source owner keeps download access"
        );
        assert_eq!(downloaded, bytes);
    }

    // An image artifact is a real version relationship even if no text mentions its path.
    let image_bytes = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let (image_digest, image_object) = knowledge::put_bytes(&image_bytes).await.unwrap();
    knowledge::append_document_chunks(
        &pool,
        &[knowledge::Chunk {
            id: Uuid::new_v4(),
            document_id: document,
            product_version_id: version,
            chunk_type: "image_ocr".into(),
            content: "private image".into(),
            context_header: image_object.clone(),
            start_at: 0,
            end_at: 13,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        }],
        &[],
    )
    .await
    .unwrap();
    for key in [&image_object, &image_digest] {
        let path = format!("/api/v1/products/{product}/versions/{version}/files?key={key}");
        let (status, downloaded) = request(&app, "GET", &path, credential, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(downloaded, image_bytes);
        assert_eq!(
            request(&app, "GET", &path, b, Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
        let path = format!("/api/v1/products/{own_product}/versions/{own_version}/files?key={key}");
        assert_eq!(
            request(&app, "GET", &path, b, Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
    }
    sqlx::query("UPDATE knowledge_documents SET deleted_at=now() WHERE id=$1")
        .bind(document)
        .execute(&pool)
        .await
        .unwrap();
    for key in [&object, &image_object] {
        let path = format!("/api/v1/products/{product}/versions/{version}/files?key={key}");
        assert_eq!(
            request(&app, "GET", &path, credential, Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
    }

    let (status, project) = json_request(
        &app,
        "POST",
        "/api/v3/tender-projects",
        credential,
        json!({"title":"key project"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(
        json_request(
            &app,
            "GET",
            &format!(
                "/api/v3/tender-projects/{}",
                project["id"].as_str().unwrap()
            ),
            b,
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        json_request(
            &app,
            "DELETE",
            &format!("/api/v1/api-keys/{}", key["id"].as_str().unwrap()),
            a,
            Value::Null
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        json_request(&app, "GET", "/api/v1/workspaces", credential, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}
async fn stage_preview(
    pool: &PgPool,
    version: Uuid,
    document: Uuid,
    digest: &str,
    attempt: i32,
    text: &str,
) {
    knowledge::set_parse_status(pool, document, knowledge::ParseStatus::Processing, "")
        .await
        .unwrap();
    let chunk = knowledge::Chunk {
        id: Uuid::new_v4(),
        document_id: document,
        product_version_id: version,
        chunk_type: "text".into(),
        content: text.into(),
        context_header: String::new(),
        start_at: 0,
        end_at: text.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: Vec::new(),
        source_locator: Some(json!([{"grid":{"cells":["internal cell"]}}])),
    };
    assert!(
        knowledge::workflow::stage_index(
            pool,
            document,
            attempt,
            &[chunk],
            &[],
            knowledge::workflow::StagedIndex::Chunks,
        )
        .await
        .unwrap()
    );
    let prefix = format!("{digest}.{document}.{attempt}");
    platform::write_blob_async(&format!("{prefix}.md"), text.as_bytes())
        .await
        .unwrap();
    platform::write_blob_async(
        &format!("{prefix}.manifest.json"),
        br#"{"source_units":[],"source_contract":null}"#,
    )
    .await
    .unwrap();
}

async fn preview(app: &Router, token: &str, document: Uuid) -> Value {
    let (status, view) = json_request(
        app,
        "GET",
        &format!("/api/v1/documents/{document}/content"),
        ("authorization", token),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    view
}

#[test]
#[ignore = "requires an isolated initialized database and OBJECT_DIR"]
fn published_preview_pins_document_and_generation_across_reparse_and_clone() {
    runtime().block_on(publication_boundaries());
}

async fn publication_boundaries() {
    let dsn = std::env::var("DATABASE_URL").expect("explicit disposable database URL");
    let endpoint = reqwest::Url::parse(&dsn).unwrap();
    assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    assert!(endpoint.path().starts_with("/knowledgebrain_test_"));
    std::env::var("OBJECT_DIR").expect("explicit isolated object directory");
    let pool = PgPool::connect(&dsn).await.unwrap();
    let owner = Uuid::new_v4();
    knowledge::insert_user(&pool, owner, &format!("{owner}@preview.test"), None)
        .await
        .unwrap();
    let ws = knowledge::create_workspace_with_library(&pool, owner, "Preview", &owner.to_string())
        .await
        .unwrap();
    let source = Uuid::new_v4();
    let peer = Uuid::new_v4();
    let peer_version = Uuid::new_v4();
    knowledge::insert_version(
        &pool,
        peer_version,
        ws.library_id,
        "peer",
        knowledge::VersionStatus::Active,
        None,
    )
    .await
    .unwrap();
    let (digest, object) = knowledge::put_bytes(owner.as_bytes()).await.unwrap();
    for (id, version) in [(source, ws.library_version_id), (peer, peer_version)] {
        knowledge::insert_document(
            &pool,
            knowledge::NewDocument {
                id,
                product_version_id: version,
                title: "Manual",
                file_name: "same.txt",
                file_size: 16,
                file_hash: &digest,
                object_ref: &object,
            },
        )
        .await
        .unwrap();
    }
    let key = "isolated-knowledge-preview";
    let token = format!("Bearer {}", platform::issue_jwt(owner, key).unwrap());
    let app = api::router_with(api::AppState {
        jwt_secret: key.into(),
        bootstrap_key: String::new(),
    });
    stage_preview(&pool, ws.library_version_id, source, &digest, 1, "first").await;
    let unsent = preview(&app, &token, source).await;
    assert!(
        knowledge::workflow::begin_postprocess(&pool, source, ws.library_version_id, 1, &[])
            .await
            .unwrap()
    );
    stage_preview(&pool, peer_version, peer, &digest, 1, "peer").await;
    assert!(
        knowledge::workflow::begin_postprocess(&pool, peer, peer_version, 1, &[])
            .await
            .unwrap()
    );
    assert_eq!(
        knowledge::mark_reparse_queued(&pool, source).await.unwrap(),
        2
    );
    stage_preview(
        &pool,
        ws.library_version_id,
        source,
        &digest,
        2,
        "published",
    )
    .await;
    assert!(
        knowledge::workflow::begin_postprocess(&pool, source, ws.library_version_id, 2, &[])
            .await
            .unwrap()
    );
    platform::write_blob_async(&format!("{digest}.md"), b"unattributed legacy content")
        .await
        .unwrap();
    let current = preview(&app, &token, source).await;
    assert!(
        current["chunks"][0].get("source_locator").is_none(),
        "preview must keep parser-internal cells private"
    );
    let other = preview(&app, &token, peer).await;
    let new_version = Uuid::new_v4();
    knowledge::insert_version_cloning(
        &pool,
        new_version,
        ws.library_id,
        "clone",
        ws.library_version_id,
    )
    .await
    .unwrap();
    let follow = knowledge::clone::run_clone(&pool, ws.library_version_id, new_version, &[], false)
        .await
        .unwrap();
    assert_eq!(follow.len(), 1);
    assert!(follow[0].clone_keep);
    let cloned = follow[0].document_id;
    assert_eq!(
        knowledge::mark_reparse_queued(&pool, source).await.unwrap(),
        3
    );
    stage_preview(
        &pool,
        ws.library_version_id,
        source,
        &digest,
        3,
        "failed uncommitted body",
    )
    .await;
    knowledge::workflow::fail_job(&pool, source, 3, "convert", "synthetic failure")
        .await
        .unwrap();
    let failed = preview(&app, &token, source).await;
    assert_eq!(
        knowledge::mark_reparse_queued(&pool, source).await.unwrap(),
        4
    );
    stage_preview(
        &pool,
        ws.library_version_id,
        source,
        &digest,
        4,
        "new published body",
    )
    .await;
    assert!(
        knowledge::workflow::begin_postprocess(&pool, source, ws.library_version_id, 4, &[])
            .await
            .unwrap()
    );

    assert!(
        knowledge::workflow::begin_postprocess(&pool, cloned, new_version, 1, &[])
            .await
            .unwrap()
    );
    let clone = preview(&app, &token, cloned).await;
    let repair_version = Uuid::new_v4();
    knowledge::insert_version_cloning(
        &pool,
        repair_version,
        ws.library_id,
        "repair clone",
        peer_version,
    )
    .await
    .unwrap();
    let repair = knowledge::clone::run_clone(&pool, peer_version, repair_version, &[], false)
        .await
        .unwrap();
    assert_eq!(repair.len(), 1);
    let target = repair[0].document_id;
    assert!(repair[0].clone_keep);
    let path = platform::blob_path(&format!("{digest}.{peer}.1.manifest.json")).unwrap();
    std::fs::write(path, b"corrupt manifest").unwrap();
    assert!(
        !knowledge::workflow::begin_postprocess(&pool, target, repair_version, 1, &[])
            .await
            .unwrap()
    );
    let awaiting = preview(&app, &token, target).await;
    assert_eq!(awaiting["attempt"], 2);
    assert_eq!(awaiting["parse_status"], "pending");
    assert_eq!(awaiting["index_ready"], false);
    assert!(awaiting["published_generation"].is_null());
    assert_eq!(awaiting["chunks"], json!([]));
    assert_eq!(awaiting["markdown"], "");
    let queued: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_job_outbox WHERE document_id=$1 AND attempt=2 AND job_key='convert' AND state='pending')")
        .bind(target).fetch_one(&pool).await.unwrap();
    assert!(queued, "a new attempt must have a durable conversion job");
    assert_eq!(failed["parse_status"], "failed");
    assert_eq!(failed["error_message"], "synthetic failure");
    assert_eq!(failed["attempt"], 3);
    assert_eq!(failed["published_generation"], 2);
    assert_eq!(failed["index_ready"], false);
    let cases = [
        ("never published", unsent),
        ("selected", current),
        ("same digest", other),
        ("clone target generation 1", clone),
        ("failed reparse", failed),
    ];
    let observed: Vec<_> = cases
        .iter()
        .map(|(case, v)| {
            (
                *case,
                v["markdown"].clone(),
                v["chunks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c["content"].clone())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        observed,
        vec![
            ("never published", json!(""), vec![]),
            ("selected", json!("published"), vec![json!("published")]),
            ("same digest", json!("peer"), vec![json!("peer")]),
            (
                "clone target generation 1",
                json!("published"),
                vec![json!("published")]
            ),
            (
                "failed reparse",
                json!("published"),
                vec![json!("published")]
            ),
        ]
    );
}
