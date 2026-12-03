//! SQL persistence split from persist.rs (behavior unchanged).
use super::version::parse_kind;
use crate::{PersistError, retire_workspace};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Columns decoded by `product_from_row`. Workspace lists and single loads share
/// this projection so a field cannot be added to only one of them.
macro_rules! product_row_sql {
    ($tail:literal) => {
        concat!(
            "SELECT id, workspace_id, kind, name, slug, current_version_id
             FROM knowledge_products ",
            $tail
        )
    };
}

fn product_from_row(row: sqlx::postgres::PgRow) -> Result<crate::Product, sqlx::Error> {
    let kind: String = row.try_get("kind")?;
    Ok(crate::Product {
        id: row.try_get("id")?,
        workspace_id: row.try_get("workspace_id")?,
        kind: parse_kind(&kind),
        name: row.try_get("name")?,
        slug: row.try_get("slug")?,
        current_version_id: row.try_get("current_version_id")?,
        embedding_model_id: String::new(),
    })
}

pub async fn list_products_in_workspace(
    pool: &PgPool,
    workspace_id: Uuid,
) -> Result<Vec<crate::Product>, sqlx::Error> {
    let rows = sqlx::query(product_row_sql!("WHERE workspace_id = $1"))
        .bind(workspace_id)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(product_from_row).collect()
}

pub async fn load_product(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Option<crate::Product>, sqlx::Error> {
    let row = sqlx::query(product_row_sql!("WHERE id = $1"))
        .bind(product_id)
        .fetch_optional(pool)
        .await?;
    row.map(product_from_row).transpose()
}

pub async fn product_slug_taken(
    pool: &PgPool,
    workspace_id: Uuid,
    slug: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_products WHERE workspace_id = $1 AND slug = $2)",
    )
    .bind(workspace_id)
    .bind(slug)
    .fetch_one(pool)
    .await
}

pub async fn clear_product_current_if(
    pool: &PgPool,
    product_id: Uuid,
    version_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_products SET current_version_id = NULL WHERE id = $1 AND current_version_id = $2",
    )
    .bind(product_id)
    .bind(version_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn insert_product(
    pool: &PgPool,
    id: Uuid,
    workspace_id: Uuid,
    kind: &str,
    name: &str,
    slug: &str,
    current_version_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_products (id, workspace_id, kind, name, slug, current_version_id)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(workspace_id)
    .bind(kind)
    .bind(name)
    .bind(slug)
    .bind(current_version_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_product_current(
    pool: &PgPool,
    product_id: Uuid,
    version_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE knowledge_products SET current_version_id = $2 WHERE id = $1")
        .bind(product_id)
        .bind(version_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn product_workspace_id(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT workspace_id FROM knowledge_products WHERE id = $1")
        .bind(product_id)
        .fetch_optional(pool)
        .await
}

fn is_default_library(kind: &str, slug: &str) -> bool {
    kind == "library" && slug == "library"
}

pub async fn delete_product(pool: &PgPool, product_id: Uuid) -> Result<(), PersistError> {
    let row = sqlx::query("SELECT kind, slug FROM knowledge_products WHERE id = $1")
        .bind(product_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Err(PersistError::NotFound);
    };
    let kind: String = row.try_get("kind")?;
    let slug: String = row.try_get("slug")?;
    if is_default_library(&kind, &slug) {
        return Err(PersistError::DefaultLibrary);
    }
    delete_product_row(pool, product_id).await?;
    Ok(())
}

pub async fn update_product_name(
    pool: &PgPool,
    product_id: Uuid,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE knowledge_products SET name = $2 WHERE id = $1")
        .bind(product_id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_empty_product(pool: &PgPool, product_id: Uuid) -> Result<bool, sqlx::Error> {
    if product_has_live_version(pool, product_id).await? {
        return Ok(false);
    }
    // Removed versions are purged before the default library is kept.
    purge_removed_versions(pool, product_id).await?;
    let Some(product) = product_removal(pool, product_id).await? else {
        return Ok(false);
    };
    if is_default_library(&product.kind, &product.slug) {
        return Ok(false);
    }
    delete_product_row(pool, product_id).await?;
    retire_workspace_without_products(pool, product.workspace_id).await?;
    Ok(true)
}

async fn product_has_live_version(pool: &PgPool, product_id: Uuid) -> Result<bool, sqlx::Error> {
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge_product_versions WHERE product_id = $1 AND deleted_at IS NULL",
    )
    .bind(product_id)
    .fetch_one(pool)
    .await?;
    Ok(live > 0)
}

/// Drop versions that are already soft-deleted, and documents that still point
/// at them. The product row stays for the caller to keep or delete.
async fn purge_removed_versions(pool: &PgPool, product_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE knowledge_products SET current_version_id = NULL WHERE id = $1")
        .bind(product_id)
        .execute(pool)
        .await?;
    sqlx::query(
        "DELETE FROM knowledge_documents WHERE product_version_id IN (
            SELECT id FROM knowledge_product_versions WHERE product_id = $1 AND deleted_at IS NOT NULL
         )",
    )
    .bind(product_id)
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM knowledge_product_versions WHERE product_id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(product_id)
    .execute(pool)
    .await?;
    Ok(())
}

struct ProductRemoval {
    kind: String,
    slug: String,
    workspace_id: Uuid,
}

async fn product_removal(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Option<ProductRemoval>, sqlx::Error> {
    let row = sqlx::query("SELECT kind, slug, workspace_id FROM knowledge_products WHERE id = $1")
        .bind(product_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(ProductRemoval {
        kind: row.try_get("kind")?,
        slug: row.try_get("slug")?,
        workspace_id: row.try_get("workspace_id")?,
    }))
}

async fn delete_product_row(pool: &PgPool, product_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM knowledge_products WHERE id = $1")
        .bind(product_id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn retire_workspace_without_products(
    pool: &PgPool,
    workspace_id: Uuid,
) -> Result<(), sqlx::Error> {
    let products: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_products WHERE workspace_id = $1")
            .bind(workspace_id)
            .fetch_one(pool)
            .await?;
    if products == 0 {
        retire_workspace(pool, workspace_id).await?;
    }
    Ok(())
}

pub async fn product_name(pool: &PgPool, product_id: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM knowledge_products WHERE id = $1")
        .bind(product_id)
        .fetch_optional(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn list_and_load_read_the_same_product_row() {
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
        let slug = format!("p{}", owner.simple());
        let seeded = crate::create_workspace_with_library(&pool, owner, "Products", &slug)
            .await
            .unwrap();
        let product_id = Uuid::new_v4();
        insert_product(
            &pool,
            product_id,
            seeded.workspace_id,
            "product",
            "Shared row",
            "shared-row",
            None,
        )
        .await
        .unwrap();

        let listed = list_products_in_workspace(&pool, seeded.workspace_id)
            .await
            .unwrap();
        let product = listed
            .iter()
            .find(|product| product.id == product_id)
            .expect("inserted product");
        let loaded = load_product(&pool, product_id)
            .await
            .unwrap()
            .expect("loaded product");
        assert_eq!(loaded.id, product.id);
        assert_eq!(loaded.workspace_id, seeded.workspace_id);
        assert_eq!(loaded.kind, crate::ProductKind::Product);
        assert_eq!(loaded.name, "Shared row");
        assert_eq!(loaded.slug, "shared-row");
        assert_eq!(loaded.current_version_id, None);
        assert!(loaded.embedding_model_id.is_empty());
        assert_eq!(product.workspace_id, loaded.workspace_id);
        assert_eq!(product.kind, loaded.kind);
        assert_eq!(product.name, loaded.name);
        assert_eq!(product.slug, loaded.slug);

        let library = load_product(&pool, seeded.library_id)
            .await
            .unwrap()
            .expect("library");
        assert_eq!(library.kind, crate::ProductKind::Library);
        assert_eq!(library.workspace_id, seeded.workspace_id);
        assert!(listed.iter().any(|product| product.id == library.id));
    }
}
