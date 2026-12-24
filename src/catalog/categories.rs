//! Categories. They nest (`parent_id`), and the API returns them as a flat list
//! ordered by `position`; storefronts build the tree they want from it.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{CatalogError, double_option, map_unique, require_name, slugify, validate_slug};

/// A product category. Categories nest through `parent_id`; build the tree
/// from the flat list.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Category {
    /// The id products refer to in `category_ids`.
    pub id: Uuid,
    /// The category it sits inside; `null` at the top level.
    pub parent_id: Option<Uuid>,
    /// URL-safe name, unique among categories: lowercase letters, digits, dashes.
    pub slug: String,
    /// Shown to shoppers.
    pub name: String,
    /// Free text, possibly empty.
    pub description: String,
    /// Sort order, lowest first; ties sort by name.
    pub position: i32,
}

/// A category to create.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NewCategory {
    /// 1–200 characters, trimmed.
    pub name: String,
    /// Made from the name when left out.
    pub slug: Option<String>,
    /// An existing category to nest it in; leave out for the top level.
    pub parent_id: Option<Uuid>,
    /// Optional free text.
    #[serde(default)]
    pub description: String,
    /// Sort order, lowest first. Defaults to 0.
    #[serde(default)]
    pub position: i32,
}

/// Changes to a category; omitted fields stay as they are.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct CategoryPatch {
    /// 1–200 characters, trimmed.
    pub name: Option<String>,
    /// Lowercase letters, digits and single dashes; unique among categories.
    pub slug: Option<String>,
    /// `null` moves the category to the top level.
    #[serde(default, deserialize_with = "double_option")]
    pub parent_id: Option<Option<Uuid>>,
    /// Replaces the description.
    pub description: Option<String>,
    /// Sort order, lowest first.
    pub position: Option<i32>,
}

/// Every category, by `position` then name.
///
/// # Errors
/// The database error if they can't be read.
pub async fn list(db: &PgPool) -> Result<Vec<Category>, sqlx::Error> {
    sqlx::query_as!(
        Category,
        "SELECT id, parent_id, slug, name, description, position FROM categories ORDER BY position, name"
    )
    .fetch_all(db)
    .await
}

/// Creates a category, making its slug from the name if none is given.
///
/// # Errors
/// `InvalidInput` for a missing or over-long name, a bad slug or an unknown
/// parent; `SlugTaken` if another category has the slug.
pub async fn create(db: &PgPool, new: NewCategory) -> Result<Category, CatalogError> {
    let name = require_name(&new.name)?;
    let slug = new.slug.unwrap_or_else(|| slugify(&name));
    validate_slug(&slug)?;
    if let Some(parent) = new.parent_id {
        ensure_exists(db, parent).await?;
    }
    sqlx::query_as!(
        Category,
        "INSERT INTO categories (id, parent_id, slug, name, description, position)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, parent_id, slug, name, description, position",
        Uuid::now_v7(),
        new.parent_id,
        slug,
        name,
        new.description,
        new.position,
    )
    .fetch_one(db)
    .await
    .map_err(map_unique)
}

/// Applies a partial update. Moving a category under itself or one of its
/// own subcategories is refused.
///
/// # Errors
/// `InvalidInput` for a bad name or slug, an unknown parent or a cycle;
/// `SlugTaken` for a slug another category has; `NotFound` for an unknown id.
pub async fn update(db: &PgPool, id: Uuid, patch: CategoryPatch) -> Result<Category, CatalogError> {
    let name = patch.name.as_deref().map(require_name).transpose()?;
    if let Some(slug) = &patch.slug {
        validate_slug(slug)?;
    }
    if let Some(Some(parent)) = patch.parent_id {
        ensure_exists(db, parent).await?;
        // Walk up from the new parent; finding ourselves means a cycle.
        let cycle = sqlx::query_scalar!(
            r#"WITH RECURSIVE ancestors AS (
                   SELECT id, parent_id FROM categories WHERE id = $1
                   UNION ALL
                   SELECT c.id, c.parent_id FROM categories c JOIN ancestors a ON c.id = a.parent_id
               )
               SELECT EXISTS (SELECT 1 FROM ancestors WHERE id = $2) AS "cycle!""#,
            parent,
            id
        )
        .fetch_one(db)
        .await?;
        if cycle {
            return Err(CatalogError::InvalidInput(
                "a category can't be placed inside itself or its own subcategory".into(),
            ));
        }
    }
    sqlx::query_as!(
        Category,
        "UPDATE categories SET
             name        = COALESCE($2, name),
             slug        = COALESCE($3, slug),
             parent_id   = CASE WHEN $4 THEN $5 ELSE parent_id END,
             description = COALESCE($6, description),
             position    = COALESCE($7, position),
             updated_at  = now()
         WHERE id = $1
         RETURNING id, parent_id, slug, name, description, position",
        id,
        name,
        patch.slug,
        patch.parent_id.is_some(),
        patch.parent_id.flatten(),
        patch.description,
        patch.position,
    )
    .fetch_optional(db)
    .await
    .map_err(map_unique)?
    .ok_or(CatalogError::NotFound)
}

/// Deletes a category. Its products stay; they just lose this category.
/// Its subcategories move to the top level.
///
/// # Errors
/// `NotFound` for an unknown id.
pub async fn delete(db: &PgPool, id: Uuid) -> Result<(), CatalogError> {
    let deleted = sqlx::query!("DELETE FROM categories WHERE id = $1", id)
        .execute(db)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(CatalogError::NotFound);
    }
    Ok(())
}

async fn ensure_exists(db: &PgPool, id: Uuid) -> Result<(), CatalogError> {
    let exists = sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1) AS "e!""#, id)
        .fetch_one(db)
        .await?;
    if exists {
        Ok(())
    } else {
        Err(CatalogError::InvalidInput(format!("category {id} doesn't exist")))
    }
}
