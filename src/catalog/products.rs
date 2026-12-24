//! Products, as staff manage them. Everything here sees drafts and archived
//! products too; the storefront view lives in [`super::storefront`].

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgPool, Postgres, QueryBuilder};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    CatalogError,
    images::{self, ImageView},
    map_unique, require_name,
    skus::{self, Sku},
    slugify, validate_slug,
};
use crate::storage::Storage;

/// Only `active` products are visible to shoppers. Products are archived
/// rather than deleted, so past orders can keep pointing at them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ProductStatus {
    /// Being prepared; hidden from shoppers. New products start here.
    Draft,
    /// On sale: listed and orderable.
    Active,
    /// Withdrawn; hidden from shoppers, kept for past orders.
    Archived,
}

/// How a product travels to the shopper, which decides what the packer may put
/// it in. Every product has one; sizes and weights are per variant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Packing {
    /// Fine in a plastic flyer: soft goods, or a small sturdy box.
    #[default]
    Satchel,
    /// Comes in a box that can be labelled and sent as it is. It may still
    /// share a flyer or a box with other items when that's cheaper.
    PreBoxed,
    /// Fragile or loose: always goes inside one of the shop's boxes.
    RequiresBox,
}

/// A product as staff see it, whatever its status.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Product {
    /// The id the admin API takes in paths.
    pub id: Uuid,
    /// The storefront URL name, unique among products.
    pub slug: String,
    /// Shown to shoppers.
    pub name: String,
    /// Free text, possibly empty.
    pub description: String,
    /// Only `active` products are visible to shoppers.
    pub status: ProductStatus,
    /// How it travels, which decides what it may be packed in.
    pub packing: Packing,
    /// Free-form JSON object for anything the storefront wants to show.
    #[schema(value_type = Object)]
    pub attributes: Value,
    /// RFC 3339.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// RFC 3339; changes with every edit to the product itself.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// A product with everything staff need to edit it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProductDetail {
    /// The product's own fields, flattened into this object.
    #[serde(flatten)]
    pub product: Product,
    /// Categories it's listed in.
    pub category_ids: Vec<Uuid>,
    /// Its variants, by `position`, including inactive ones.
    pub skus: Vec<Sku>,
    /// Its images, in display order.
    pub images: Vec<ImageView>,
}

/// A product to create. Add its SKUs afterwards; it can't be bought
/// without one.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NewProduct {
    /// 1–200 characters, trimmed.
    pub name: String,
    /// Made from the name when left out.
    pub slug: Option<String>,
    /// Optional free text.
    #[serde(default)]
    pub description: String,
    /// Defaults to `draft`.
    pub status: Option<ProductStatus>,
    /// Defaults to `satchel`.
    pub packing: Option<Packing>,
    /// Optional JSON object for the storefront. Defaults to `{}`.
    #[schema(value_type = Option<Object>)]
    pub attributes: Option<Value>,
    /// Existing categories to list it in.
    #[serde(default)]
    pub category_ids: Vec<Uuid>,
}

/// Changes to a product; omitted fields stay as they are.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ProductPatch {
    /// 1–200 characters, trimmed.
    pub name: Option<String>,
    /// Lowercase letters, digits and single dashes; unique among products.
    pub slug: Option<String>,
    /// Replaces the description.
    pub description: Option<String>,
    /// Set `active` to put it on sale, `archived` to withdraw it.
    pub status: Option<ProductStatus>,
    /// How it travels; affects how future orders are packed.
    pub packing: Option<Packing>,
    /// Replaces the attributes; must be a JSON object.
    #[schema(value_type = Option<Object>)]
    pub attributes: Option<Value>,
    /// Replaces the product's categories when present.
    pub category_ids: Option<Vec<Uuid>>,
}

fn validate_attributes(attributes: Option<&Value>) -> Result<(), CatalogError> {
    match attributes {
        Some(v) if !v.is_object() => Err(CatalogError::InvalidInput("attributes must be a JSON object".into())),
        _ => Ok(()),
    }
}

/// Creates a product, making its slug from the name if none is given.
///
/// # Errors
/// `InvalidInput` for a missing or over-long name, a bad slug, attributes
/// that aren't an object or an unknown category; `SlugTaken` if another
/// product has the slug.
pub async fn create(db: &PgPool, storage: &Storage, new: NewProduct) -> Result<ProductDetail, CatalogError> {
    let name = require_name(&new.name)?;
    let slug = new.slug.unwrap_or_else(|| slugify(&name));
    validate_slug(&slug)?;
    validate_attributes(new.attributes.as_ref())?;

    let mut tx = db.begin().await?;
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO products (id, slug, name, description, status, packing, attributes)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
        id,
        slug,
        name,
        new.description,
        new.status.unwrap_or(ProductStatus::Draft) as ProductStatus,
        new.packing.unwrap_or_default() as Packing,
        new.attributes.unwrap_or_else(|| Value::Object(serde_json::Map::new())),
    )
    .execute(&mut *tx)
    .await
    .map_err(map_unique)?;
    set_categories(&mut tx, id, &new.category_ids).await?;
    tx.commit().await?;
    get(db, storage, id).await
}

/// Applies a partial update and returns the product as it is now.
///
/// # Errors
/// As [`create`], plus `NotFound` for an unknown id.
pub async fn update(
    db: &PgPool,
    storage: &Storage,
    id: Uuid,
    patch: ProductPatch,
) -> Result<ProductDetail, CatalogError> {
    let name = patch.name.as_deref().map(require_name).transpose()?;
    if let Some(slug) = &patch.slug {
        validate_slug(slug)?;
    }
    validate_attributes(patch.attributes.as_ref())?;

    let mut tx = db.begin().await?;
    let updated = sqlx::query!(
        "UPDATE products SET
             name        = COALESCE($2, name),
             slug        = COALESCE($3, slug),
             description = COALESCE($4, description),
             status      = COALESCE($5, status),
             attributes  = COALESCE($6, attributes),
             packing     = COALESCE($7, packing),
             updated_at  = now()
         WHERE id = $1",
        id,
        name,
        patch.slug,
        patch.description,
        patch.status as Option<ProductStatus>,
        patch.attributes,
        patch.packing as Option<Packing>,
    )
    .execute(&mut *tx)
    .await
    .map_err(map_unique)?;
    if updated.rows_affected() == 0 {
        return Err(CatalogError::NotFound);
    }
    if let Some(ids) = &patch.category_ids {
        set_categories(&mut tx, id, ids).await?;
    }
    tx.commit().await?;
    get(db, storage, id).await
}

async fn set_categories(conn: &mut PgConnection, product_id: Uuid, category_ids: &[Uuid]) -> Result<(), CatalogError> {
    sqlx::query!("DELETE FROM product_categories WHERE product_id = $1", product_id)
        .execute(&mut *conn)
        .await?;
    let inserted = sqlx::query!(
        "INSERT INTO product_categories (product_id, category_id)
         SELECT $1, id FROM categories WHERE id = ANY($2)",
        product_id,
        category_ids
    )
    .execute(&mut *conn)
    .await?;
    let distinct = category_ids.iter().collect::<std::collections::HashSet<_>>().len() as u64;
    if inserted.rows_affected() != distinct {
        return Err(CatalogError::InvalidInput(
            "one or more category_ids don't exist".into(),
        ));
    }
    Ok(())
}

/// A product with its categories, SKUs and images, whatever its status.
///
/// # Errors
/// `NotFound` for an unknown id; the database error if it can't be read.
pub async fn get(db: &PgPool, storage: &Storage, id: Uuid) -> Result<ProductDetail, CatalogError> {
    let product = sqlx::query_as!(
        Product,
        r#"SELECT id, slug, name, description, status AS "status: ProductStatus", packing AS "packing: Packing",
                  attributes, created_at, updated_at
           FROM products WHERE id = $1"#,
        id
    )
    .fetch_optional(db)
    .await?
    .ok_or(CatalogError::NotFound)?;
    let category_ids = sqlx::query_scalar!("SELECT category_id FROM product_categories WHERE product_id = $1", id)
        .fetch_all(db)
        .await?;
    Ok(ProductDetail {
        product,
        category_ids,
        skus: skus::for_product(db, id).await?,
        images: images::for_product(db, storage, id).await?,
    })
}

/// Filters for the admin product list.
#[derive(Deserialize, Default, utoipa::IntoParams)]
pub struct AdminListQuery {
    /// Only products with this status.
    #[param(inline)]
    pub status: Option<ProductStatus>,
    /// Matches part of a product name, slug or SKU code.
    pub q: Option<String>,
    /// 1-based page number.
    #[param(minimum = 1, default = 1)]
    pub page: Option<u32>,
    /// Products per page, 1–100.
    #[param(minimum = 1, maximum = 100, default = 24)]
    pub per_page: Option<u32>,
}

/// One row of the admin product list.
#[derive(Debug, Serialize, FromRow, utoipa::ToSchema)]
pub struct AdminListItem {
    /// Pass to `GET /v1/admin/products/{id}` for the details.
    pub id: Uuid,
    /// The storefront URL name.
    pub slug: String,
    /// As shoppers see it.
    pub name: String,
    /// Draft, active or archived.
    pub status: ProductStatus,
    /// How many variants it has, active or not.
    pub sku_count: i64,
    /// Units available across all its variants.
    pub total_stock: i64,
    /// Last edit to the product, RFC 3339.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// Admin product list, newest-edited first. Built dynamically because every
/// filter is optional.
/// # Errors
/// The database error if the list can't be read.
pub async fn list(db: &PgPool, q: AdminListQuery) -> Result<super::storefront::Page<AdminListItem>, sqlx::Error> {
    let (page, per_page) = super::storefront::paging(q.page, q.per_page);
    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT p.id, p.slug, p.name, p.status, p.updated_at,
                COUNT(s.id) AS sku_count, COALESCE(SUM(s.stock_available), 0)::bigint AS total_stock
         FROM products p LEFT JOIN skus s ON s.product_id = p.id WHERE true",
    );
    if let Some(status) = q.status {
        sql.push(" AND p.status = ").push_bind(status);
    }
    if let Some(term) = q.q.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        sql.push(" AND (p.name ILIKE ")
            .push_bind(super::storefront::like_pattern(term))
            .push(" OR p.slug ILIKE ")
            .push_bind(super::storefront::like_pattern(term))
            .push(" OR EXISTS (SELECT 1 FROM skus s2 WHERE s2.product_id = p.id AND s2.code ILIKE ")
            .push_bind(super::storefront::like_pattern(term))
            .push("))");
    }
    sql.push(" GROUP BY p.id ORDER BY p.updated_at DESC, p.id LIMIT ")
        .push_bind(i64::from(per_page) + 1)
        .push(" OFFSET ")
        .push_bind(i64::from((page - 1) * per_page));
    let rows = sql.build_query_as::<AdminListItem>().fetch_all(db).await?;
    Ok(super::storefront::Page::new(rows, page, per_page))
}
