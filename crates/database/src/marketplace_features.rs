//! Marketplace software made into a feature of plans (`app_<slug>`).

use sqlx::{PgPool, Row};

/// One piece of software that is a feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppFeature {
    /// The marketplace slug.
    pub slug: String,
    /// Its name.
    pub name: String,
}

impl AppFeature {
    /// Its feature key.
    #[must_use]
    pub fn key(&self) -> String {
        key(&self.slug)
    }
}

/// The feature key of a piece of software: `app_` and the slug with `_` for `-`.
#[must_use]
pub fn key(slug: &str) -> String {
    format!("app_{}", slug.replace('-', "_"))
}

/// All of them, by name.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool) -> Result<Vec<AppFeature>, sqlx::Error> {
    let rows =
        sqlx::query("SELECT slug, name FROM marketplace_features ORDER BY lower(name), slug")
            .fetch_all(pool)
            .await?;
    rows.iter()
        .map(|r| {
            Ok(AppFeature {
                slug: r.try_get("slug")?,
                name: r.try_get("name")?,
            })
        })
        .collect()
}

/// Makes a piece of software a feature (again: its name is refreshed).
///
/// # Errors
/// Database errors.
pub async fn add(pool: &PgPool, slug: &str, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO marketplace_features (slug, name) VALUES ($1, $2) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name",
    )
    .bind(slug)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(())
}

/// Takes the feature away again; returns whether it was one.
///
/// # Errors
/// Database errors.
pub async fn remove(pool: &PgPool, slug: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM marketplace_features WHERE slug = $1")
        .bind(slug)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_key_is_a_feature_key() {
        assert_eq!(super::key("mongodb"), "app_mongodb");
        assert_eq!(super::key("elasticsearch-8"), "app_elasticsearch_8");
    }
}
