//! The flyers and boxes the shop packs orders in, managed by staff. The
//! packer chooses among the active ones for each order.
//!
//! A flyer's size is its flat size, with `height_mm` how thick it can be
//! filled; a box's size is its inside. Packagings are reference data: orders
//! keep their own copy of the parcels they were packed into, so changing or
//! deleting one never changes a past order.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::Size;
use crate::{
    catalog::{double_option, require_name},
    error::DataError,
};

/// Mirrors the `packagings.kind` check constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum PackagingKind {
    /// A plastic flyer.
    Satchel,
    /// A carton.
    Box,
}

/// A flyer or box the shop has, as staff described it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Packaging {
    /// The packaging's id; parcels packed in it point back to it.
    pub id: Uuid,
    /// Flyer or box: decides how `size` is read and what may go in it.
    pub kind: PackagingKind,
    /// e.g. "Flyer L (A3)", "Box 30×20×15".
    pub name: String,
    /// A box's inside; a flyer's flat size, with `height_mm` how thick it can be filled.
    pub size: Size,
    /// What it can hold, in grams; no limit when null.
    pub max_weight_g: Option<i32>,
    /// Its own weight in grams, added to the parcel's.
    pub weight_g: i32,
    /// Only active packagings are used for new orders; archive one the shop
    /// has run out of instead of deleting it.
    pub active: bool,
    /// Display order for staff, lowest first. Also breaks ties between
    /// packagings of the same size.
    pub position: i32,
}

/// A new flyer or box.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NewPackaging {
    /// Flyer or box.
    pub kind: PackagingKind,
    /// Staff-facing name; can't be blank.
    pub name: String,
    /// A box's inside; a flyer's flat size, with `height_mm` how thick it can
    /// be filled (less than its width). Each side 1 to 3000 mm.
    pub size: Size,
    /// What it can hold, in grams, more than 0; no limit when null.
    pub max_weight_g: Option<i32>,
    /// Its own weight in grams. Default 0.
    #[serde(default)]
    pub weight_g: i32,
    /// Used for new orders. Default true.
    #[serde(default = "yes")]
    #[schema(default = true)]
    pub active: bool,
    /// Display order, lowest first. Default 0.
    #[serde(default)]
    pub position: i32,
}

fn yes() -> bool {
    true
}

/// Partial update. The kind can't change: add a new one instead.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct PackagingPatch {
    /// New name; can't be blank.
    pub name: Option<String>,
    /// New size, read as for [`NewPackaging::size`].
    pub size: Option<Size>,
    /// `null` removes the limit; leave it out to keep it.
    #[serde(default, deserialize_with = "double_option")]
    pub max_weight_g: Option<Option<i32>>,
    /// Its own weight in grams.
    pub weight_g: Option<i32>,
    /// Archive (false) or bring back (true).
    pub active: Option<bool>,
    /// Display order, lowest first.
    pub position: Option<i32>,
}

fn invalid(msg: impl Into<String>) -> DataError {
    DataError::InvalidInput(msg.into())
}

fn validate(kind: PackagingKind, size: &Size, max_weight_g: Option<i32>, weight_g: i32) -> Result<(), DataError> {
    size.validate("size").map_err(invalid)?;
    // A flyer filled to its thickness loses that much off its length and width.
    if kind == PackagingKind::Satchel && size.height_mm >= size.width_mm.min(size.length_mm) {
        return Err(invalid("a flyer can't be filled thicker than it is wide"));
    }
    if max_weight_g.is_some_and(|m| m <= 0) {
        return Err(invalid("max_weight_g must be more than 0"));
    }
    if weight_g < 0 {
        return Err(invalid("weight_g can't be negative"));
    }
    Ok(())
}

/// Every packaging, archived ones too, in the order staff arranged them.
///
/// # Errors
/// Only database errors.
pub async fn list(conn: &mut PgConnection) -> Result<Vec<Packaging>, sqlx::Error> {
    load(conn, None, false).await
}

/// The packagings the packer may use, in the same order as [`list`].
///
/// # Errors
/// Only database errors.
pub async fn active(conn: &mut PgConnection) -> Result<Vec<Packaging>, sqlx::Error> {
    load(conn, None, true).await
}

/// One packaging, archived or not.
///
/// # Errors
/// `NotFound` for an unknown id.
pub async fn get(conn: &mut PgConnection, id: Uuid) -> Result<Packaging, DataError> {
    load(conn, Some(id), false).await?.pop().ok_or(DataError::NotFound)
}

/// Adds a flyer or box.
///
/// # Errors
/// `InvalidInput` for a blank name, a side outside 1 to 3000 mm, a flyer
/// filled as thick as it's wide, a `max_weight_g` of 0 or less, or a
/// negative `weight_g`.
pub async fn create(db: &PgPool, p: NewPackaging) -> Result<Packaging, DataError> {
    let name = require_name(&p.name).map_err(|e| invalid(e.to_string()))?;
    validate(p.kind, &p.size, p.max_weight_g, p.weight_g)?;
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO packagings (id, kind, name, length_mm, width_mm, height_mm, max_weight_g, weight_g, active, position)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        id,
        p.kind as PackagingKind,
        name,
        p.size.length_mm,
        p.size.width_mm,
        p.size.height_mm,
        p.max_weight_g,
        p.weight_g,
        p.active,
        p.position,
    )
    .execute(db)
    .await?;
    get(&mut *db.acquire().await?, id).await
}

/// Changes a packaging. The result is checked as a whole, as in [`create`].
/// Orders already packed keep their own copy of the parcel.
///
/// # Errors
/// `NotFound` for an unknown id; `InvalidInput` as for [`create`].
pub async fn update(db: &PgPool, id: Uuid, p: PackagingPatch) -> Result<Packaging, DataError> {
    let mut conn = db.acquire().await?;
    let current = get(&mut conn, id).await?;
    let name = p
        .name
        .as_deref()
        .map(require_name)
        .transpose()
        .map_err(|e| invalid(e.to_string()))?;
    let size = p.size.unwrap_or(current.size);
    let max_weight_g = p.max_weight_g.unwrap_or(current.max_weight_g);
    validate(
        current.kind,
        &size,
        max_weight_g,
        p.weight_g.unwrap_or(current.weight_g),
    )?;
    sqlx::query!(
        "UPDATE packagings SET
             name         = COALESCE($2, name),
             length_mm    = $3,
             width_mm     = $4,
             height_mm    = $5,
             max_weight_g = $6,
             weight_g     = COALESCE($7, weight_g),
             active       = COALESCE($8, active),
             position     = COALESCE($9, position),
             updated_at   = now()
         WHERE id = $1",
        id,
        name,
        size.length_mm,
        size.width_mm,
        size.height_mm,
        max_weight_g,
        p.weight_g,
        p.active,
        p.position,
    )
    .execute(&mut *conn)
    .await?;
    get(&mut conn, id).await
}

/// Deletes a packaging. Parcels packed in it keep their sizes but lose the
/// link to it; setting `active` false keeps the link.
///
/// # Errors
/// `NotFound` for an unknown id.
pub async fn delete(db: &PgPool, id: Uuid) -> Result<(), DataError> {
    let deleted = sqlx::query!("DELETE FROM packagings WHERE id = $1", id)
        .execute(db)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(DataError::NotFound);
    }
    Ok(())
}

async fn load(conn: &mut PgConnection, id: Option<Uuid>, active_only: bool) -> Result<Vec<Packaging>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT id, kind AS "kind: PackagingKind", name, length_mm, width_mm, height_mm, max_weight_g, weight_g,
                  active, position
           FROM packagings
           WHERE ($1::uuid IS NULL OR id = $1) AND (active OR NOT $2)
           ORDER BY position, kind, name, id"#,
        id,
        active_only,
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Packaging {
            id: r.id,
            kind: r.kind,
            name: r.name,
            size: Size::new(r.length_mm, r.width_mm, r.height_mm),
            max_weight_g: r.max_weight_g,
            weight_g: r.weight_g,
            active: r.active,
            position: r.position,
        })
        .collect())
}
