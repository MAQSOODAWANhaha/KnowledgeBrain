use sqlx::{PgPool, Row};
use uuid::Uuid;

pub async fn workspace_slug_taken(
    pool: &PgPool,
    owner_user_id: Uuid,
    slug: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_workspaces WHERE owner_user_id = $2 AND slug = $1 AND deleted_at IS NULL)")
        .bind(slug)
        .bind(owner_user_id)
        .fetch_one(pool)
        .await
}

pub async fn list_tags_for_workspace(
    pool: &PgPool,
    workspace_id: Uuid,
) -> Result<Vec<crate::Tag>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, slug FROM knowledge_tags WHERE workspace_id = $1 ORDER BY name",
    )
    .bind(workspace_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for t in rows {
        let id: Uuid = t.try_get("id")?;
        out.push(crate::Tag {
            id,
            workspace_id,
            name: t.try_get("name")?,
            slug: t.try_get("slug")?,
        });
    }
    Ok(out)
}

pub async fn load_tag(pool: &PgPool, tag_id: Uuid) -> Result<Option<crate::Tag>, sqlx::Error> {
    let t = sqlx::query("SELECT id, workspace_id, name, slug FROM knowledge_tags WHERE id = $1")
        .bind(tag_id)
        .fetch_optional(pool)
        .await?;
    let Some(t) = t else {
        return Ok(None);
    };
    Ok(Some(crate::Tag {
        id: t.try_get("id")?,
        workspace_id: t.try_get("workspace_id")?,
        name: t.try_get("name")?,
        slug: t.try_get("slug")?,
    }))
}

pub async fn tags_in_workspace(
    pool: &PgPool,
    workspace_id: Uuid,
    tag_ids: &[Uuid],
) -> Result<Vec<Uuid>, sqlx::Error> {
    if tag_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar("SELECT id FROM knowledge_tags WHERE workspace_id = $1 AND id = ANY($2)")
        .bind(workspace_id)
        .bind(tag_ids)
        .fetch_all(pool)
        .await
}

pub async fn tags_belong_to_workspace(
    pool: &PgPool,
    workspace_id: Uuid,
    tag_ids: &[Uuid],
) -> Result<bool, sqlx::Error> {
    if tag_ids.is_empty() {
        return Ok(true);
    }
    let mut unique = tag_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let kept = tags_in_workspace(pool, workspace_id, tag_ids).await?;
    Ok(kept.len() == unique.len())
}

/// Columns decoded by `wiki_page_from_row`. Version lists and single-page loads
/// share this projection so a stored page field cannot be added to only one of them.
macro_rules! wiki_page_row_sql {
    ($tail:literal) => {
        concat!(
            "SELECT id, product_version_id, slug, title, content, page_type, status,
                    COALESCE(summary, '') AS summary, aliases, source_refs,
                    COALESCE(chunk_refs, '[]'::jsonb) AS chunk_refs, category_path, folder_id
             FROM knowledge_wiki_pages ",
            $tail
        )
    };
}

fn wiki_page_from_row(p: &sqlx::postgres::PgRow) -> Result<crate::WikiPage, sqlx::Error> {
    let id: Uuid = p.try_get("id")?;
    let vid: Uuid = p.try_get("product_version_id")?;
    let slug: String = p.try_get("slug")?;
    let aliases: Vec<String> = p
        .try_get::<serde_json::Value, _>("aliases")
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let refs: Vec<String> = p
        .try_get::<serde_json::Value, _>("source_refs")
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let chunk_refs: Vec<String> = p
        .try_get::<serde_json::Value, _>("chunk_refs")
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let path: Vec<String> = p
        .try_get::<serde_json::Value, _>("category_path")
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(crate::WikiPage {
        id,
        product_version_id: vid,
        slug,
        title: p.try_get("title")?,
        content: p.try_get("content").unwrap_or_default(),
        page_type: p.try_get("page_type").unwrap_or_else(|_| "summary".into()),
        status: p.try_get("status")?,
        summary: p.try_get("summary").unwrap_or_default(),
        aliases,
        source_refs: refs
            .into_iter()
            .filter_map(|s| Uuid::parse_str(&s).ok())
            .collect(),
        chunk_refs: chunk_refs
            .into_iter()
            .filter_map(|s| Uuid::parse_str(&s).ok())
            .collect(),
        category_path: path,
        folder_id: p.try_get::<Option<Uuid>, _>("folder_id").ok().flatten(),
    })
}

pub async fn list_wiki_pages(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Vec<crate::WikiPage>, sqlx::Error> {
    let rows = sqlx::query(wiki_page_row_sql!(
        "WHERE product_version_id = $1 AND deleted_at IS NULL
         ORDER BY slug"
    ))
    .bind(version_id)
    .fetch_all(pool)
    .await?;
    rows.iter().map(wiki_page_from_row).collect()
}

pub async fn load_wiki_page(
    pool: &PgPool,
    version_id: Uuid,
    slug: &str,
) -> Result<Option<crate::WikiPage>, sqlx::Error> {
    let row = sqlx::query(wiki_page_row_sql!(
        "WHERE product_version_id = $1 AND slug = $2 AND deleted_at IS NULL"
    ))
    .bind(version_id)
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(wiki_page_from_row).transpose()
}

pub use platform::{list_api_keys_for_user, load_api_key};

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_same_page(left: &crate::WikiPage, right: &crate::WikiPage) {
        assert_eq!(left.id, right.id);
        assert_eq!(left.product_version_id, right.product_version_id);
        assert_eq!(left.slug, right.slug);
        assert_eq!(left.title, right.title);
        assert_eq!(left.content, right.content);
        assert_eq!(left.page_type, right.page_type);
        assert_eq!(left.status, right.status);
        assert_eq!(left.summary, right.summary);
        assert_eq!(left.aliases, right.aliases);
        assert_eq!(left.source_refs, right.source_refs);
        assert_eq!(left.chunk_refs, right.chunk_refs);
        assert_eq!(left.category_path, right.category_path);
        assert_eq!(left.folder_id, right.folder_id);
    }

    #[tokio::test]
    async fn list_and_load_read_the_same_wiki_page_row() {
        let _permit = crate::TEST_PG_SERIAL
            .acquire()
            .await
            .expect("test semaphore closed");
        let Ok(database_url) = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL") else {
            eprintln!("skip: isolated postgres test database not configured");
            return;
        };
        let options: sqlx::postgres::PgConnectOptions = database_url.parse().unwrap();
        assert_eq!(options.get_host(), "127.0.0.1");
        assert!(
            options
                .get_database()
                .is_some_and(|name| name.starts_with("knowledgebrain_test_"))
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        let owner = Uuid::new_v4();
        crate::insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let slug = format!("w{}", owner.simple());
        let seeded = crate::create_workspace_with_library(&pool, owner, "Wiki pages", &slug)
            .await
            .unwrap();
        let version_id = seeded.library_version_id;
        let folder_id = Uuid::new_v4();
        crate::upsert_wiki_folder(
            &pool,
            &crate::WikiFolder {
                id: folder_id,
                product_version_id: version_id,
                parent_id: None,
                name: "Guides".to_string(),
                path: "guides".to_string(),
                depth: 0,
                sort_order: 1,
            },
        )
        .await
        .unwrap();
        let source_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let detailed = crate::WikiPage {
            id: Uuid::new_v4(),
            product_version_id: version_id,
            slug: "shared-row".into(),
            title: "Shared row".into(),
            content: "Same columns".into(),
            page_type: "concept".into(),
            status: crate::WikiStatus::Published,
            summary: "One projection".into(),
            aliases: vec!["alias".into()],
            source_refs: vec![source_id],
            chunk_refs: vec![chunk_id],
            category_path: vec!["guides".into(), "shared".into()],
            folder_id: Some(folder_id),
        };
        let plain = crate::WikiPage::published(
            Uuid::new_v4(),
            version_id,
            "plain".into(),
            "Plain".into(),
            String::new(),
            "summary".into(),
            String::new(),
        );
        crate::upsert_wiki_page(&pool, &detailed, None)
            .await
            .unwrap();
        crate::upsert_wiki_page(&pool, &plain, None).await.unwrap();

        let listed = list_wiki_pages(&pool, version_id).await.unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|page| page.slug.as_str())
                .collect::<Vec<_>>(),
            vec!["plain", "shared-row"]
        );
        let listed_detailed = listed
            .iter()
            .find(|page| page.slug == "shared-row")
            .expect("detailed page");
        let loaded = load_wiki_page(&pool, version_id, "shared-row")
            .await
            .unwrap()
            .expect("loaded page");
        assert_same_page(listed_detailed, &loaded);
        assert_eq!(loaded.source_refs, vec![source_id]);
        assert_eq!(loaded.chunk_refs, vec![chunk_id]);
        assert_eq!(loaded.folder_id, Some(folder_id));
        assert_eq!(loaded.status, crate::WikiStatus::Published);

        let loaded_plain = load_wiki_page(&pool, version_id, "plain")
            .await
            .unwrap()
            .expect("plain page");
        let listed_plain = listed
            .iter()
            .find(|page| page.slug == "plain")
            .expect("listed plain page");
        assert_same_page(listed_plain, &loaded_plain);
        assert!(loaded_plain.aliases.is_empty());
        assert!(loaded_plain.source_refs.is_empty());
        assert!(loaded_plain.chunk_refs.is_empty());
        assert!(loaded_plain.category_path.is_empty());
        assert_eq!(loaded_plain.folder_id, None);
        assert!(
            load_wiki_page(&pool, version_id, "missing")
                .await
                .unwrap()
                .is_none()
        );
    }
}
