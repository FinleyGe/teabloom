use crate::error::{CoreError, Result};

/// System columns present on every user table in `teabloom_data`.
pub const RESERVED_COLUMNS: &[&str] = &[
    "id",
    "parent_id",
    "sort_order",
    "row_version",
    "created_at",
    "updated_at",
];

/// Validate a PostgreSQL identifier against the strict allowlist `^[a-z][a-z0-9_]{0,62}$`.
pub fn validate_ident(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 63 {
        return Err(CoreError::InvalidIdentifier(format!(
            "`{name}` must be 1..=63 characters"
        )));
    }
    let mut bytes = name.bytes();
    let first = bytes.next().unwrap();
    if !first.is_ascii_lowercase() {
        return Err(CoreError::InvalidIdentifier(format!(
            "`{name}` must start with a lowercase ASCII letter"
        )));
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(CoreError::InvalidIdentifier(format!(
            "`{name}` may only contain lowercase letters, digits, and underscores"
        )));
    }
    Ok(())
}

pub fn validate_table_name(name: &str) -> Result<()> {
    validate_ident(name)
}

pub fn validate_column_name(name: &str) -> Result<()> {
    validate_ident(name)?;
    if RESERVED_COLUMNS.contains(&name) {
        return Err(CoreError::InvalidIdentifier(format!(
            "`{name}` is a reserved system column name"
        )));
    }
    Ok(())
}

/// Validate and quote a SQL identifier safely.
pub fn quote_ident(name: &str) -> Result<String> {
    validate_ident(name)?;
    Ok(format!("\"{name}\""))
}

/// Build a safely quoted `teabloom_data."<table>"` table reference.
pub fn qualified_data_table(table_name: &str) -> Result<String> {
    let quoted = quote_ident(table_name)?;
    Ok(format!("teabloom_data.{quoted}"))
}
