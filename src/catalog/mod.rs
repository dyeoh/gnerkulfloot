//! The product catalog: categories, products, SKUs (buyable variants) with
//! per-currency prices, stock levels and images.
//!
//! Admin-side functions take what staff send and validate it; storefront-side
//! functions in [`storefront`] only ever show active products in one currency.

pub mod categories;
pub mod images;
pub mod products;
pub mod skus;
pub mod storefront;

use serde::{Deserialize, Deserializer};

use crate::error::AppError;

/// Why a catalog change or lookup was refused. Converts into an `AppError`
/// with the status named on each variant.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// No such product, SKU, category or image (404).
    #[error("not found")]
    NotFound,
    /// The input broke a rule; the message says which (400).
    #[error("{0}")]
    InvalidInput(String),
    /// Another product or category already has the slug (409).
    #[error("that slug is already used")]
    SlugTaken,
    /// Another SKU already has the code (409).
    #[error("that SKU code is already used")]
    SkuCodeTaken,
    /// A stock adjustment would take stock below zero (409).
    #[error("not enough stock: {available} available")]
    InsufficientStock {
        /// Units in stock now, so the caller can see how many could be removed.
        available: i32,
    },
    /// An upload isn't a JPEG, PNG, WebP or GIF (415).
    #[error("{0}")]
    UnsupportedImage(String),
    /// The database failed; logged, generic 500 for the client.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// Image storage failed; logged, generic 500 for the client.
    #[error("storage error: {0}")]
    Storage(#[from] object_store::Error),
}

impl From<CatalogError> for AppError {
    fn from(err: CatalogError) -> Self {
        match err {
            CatalogError::NotFound => AppError::NotFound,
            CatalogError::InvalidInput(msg) => AppError::BadRequest(msg),
            CatalogError::SlugTaken | CatalogError::SkuCodeTaken | CatalogError::InsufficientStock { .. } => {
                AppError::Conflict(err.to_string())
            }
            CatalogError::UnsupportedImage(msg) => AppError::UnsupportedMediaType(msg),
            CatalogError::Database(e) => e.into(),
            CatalogError::Storage(e) => AppError::Internal(e.into()),
        }
    }
}

/// Maps a unique-constraint violation to a friendly error, by constraint name.
pub(crate) fn map_unique(err: sqlx::Error) -> CatalogError {
    if let sqlx::Error::Database(db) = &err
        && db.is_unique_violation()
    {
        match db.constraint() {
            Some("products_slug_key" | "categories_slug_key") => return CatalogError::SlugTaken,
            Some("skus_code_key") => return CatalogError::SkuCodeTaken,
            _ => {}
        }
    }
    err.into()
}

/// Turns a name into a URL slug: `"Baju Kurung (Red)"` → `"baju-kurung-red"`.
/// Names with no Latin letters or digits (e.g. Chinese) get a short random slug,
/// which staff can replace with a readable one.
#[must_use]
pub fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("item-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
    } else {
        slug.chars()
            .take(80)
            .collect::<String>()
            .trim_end_matches('-')
            .to_owned()
    }
}

/// Accepts lowercase letters, digits and single dashes between them.
/// Slugs appear in storefront URLs, so they're kept to what needs no escaping.
///
/// ```
/// use gnerkulfloot::catalog::validate_slug;
///
/// assert!(validate_slug("baju-kurung-red").is_ok());
/// assert!(validate_slug("Baju Kurung").is_err());
/// ```
///
/// # Errors
/// `InvalidInput` if `slug` is empty, over 100 characters, has anything but
/// lowercase ASCII letters, digits and dashes, or has a leading, trailing or
/// double dash.
pub fn validate_slug(slug: &str) -> Result<(), CatalogError> {
    let ok = !slug.is_empty()
        && slug.len() <= 100
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(CatalogError::InvalidInput(
            "slug must be lowercase letters, digits and single dashes".into(),
        ))
    }
}

pub(crate) fn require_name(name: &str) -> Result<String, CatalogError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(CatalogError::InvalidInput("name must be 1–200 characters".into()));
    }
    Ok(name.to_owned())
}

/// Lets a PATCH body tell "field missing" (leave alone) from `null` (clear it):
/// missing → `None`, `null` → `Some(None)`, value → `Some(Some(v))`.
/// Use with `#[serde(default, deserialize_with = "double_option")]`.
#[expect(
    clippy::option_option,
    reason = "missing, null and a value are three different PATCH requests"
)]
pub(crate) fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slugify("Baju Kurung (Red)"), "baju-kurung-red");
        assert_eq!(slugify("  Kuih -- Lapis!! "), "kuih-lapis");
        assert!(slugify("月饼").starts_with("item-"));
        assert!(validate_slug("baju-kurung-2").is_ok());
        for bad in ["", "Baju", "baju--kurung", "-baju", "baju_kurung", "baju kurung"] {
            assert!(validate_slug(bad).is_err(), "{bad:?}");
        }
    }
}
