//! Where the columns of a result set come from (`column_sources`).
//!
//! PostgreSQL's `RowDescription` carries, for every column that is a plain
//! reference to a table column, the OID of that table and the column's
//! attribute number (`Column::table_oid()` / `Column::column_id()` in
//! `tokio_postgres`). Both are zero for expressions. The OIDs are resolved to
//! schema, table and column names with one catalog query per result set, which
//! covers every distinct table of a join at once.
//!
//! The host (Tabularis) uses the field to decide per column what is editable;
//! see `column_sources` in the host's `plugins/PLUGIN_GUIDE.md`. It is an
//! optional, additive field: an absent field means "origin unknown", and the
//! host keeps every column read-only. A failed lookup therefore never fails
//! the query, it only omits the field.
//!
//! The statement and the lookup are kept apart: `exec_query_on_client` only
//! notes the OIDs, and its callers look them up once the transaction the
//! statement ran in is over. A failed lookup then has no transaction to abort,
//! and one that times out can take its connection with it.

use std::collections::HashMap;
use std::time::Duration;

use deadpool_postgres::Object as PgClient;
use serde_json::{json, Value};
use tokio_postgres::Column;

/// Upper bound for the catalog lookup. The query is tiny, so this only guards
/// against a wedged connection or a locked catalog. The result is then reported
/// without origins, and the caller must not use the connection again.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// `(table oid, attribute number)` as reported for one result column.
pub type ColumnOrigin = (Option<u32>, Option<i16>);

/// The names the catalog has for the keys of one or more result sets.
pub type ResolvedOrigins = HashMap<(u32, i16), ResolvedOrigin>;

/// Names resolved from the catalog for one `(table oid, attribute number)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOrigin {
    pub schema: String,
    pub table: String,
    pub column: String,
}

/// The origin of each result column, in column order.
pub fn origins_of(columns: &[Column]) -> Vec<ColumnOrigin> {
    columns
        .iter()
        .map(|c| (c.table_oid(), c.column_id()))
        .collect()
}

/// The distinct, resolvable keys of a result set. Columns without a table
/// (expressions) and system columns (non-positive attribute numbers) are
/// skipped.
pub fn lookup_keys(origins: &[ColumnOrigin]) -> Vec<(u32, i16)> {
    let mut keys: Vec<(u32, i16)> = origins
        .iter()
        .filter_map(|(oid, attnum)| match (oid, attnum) {
            (Some(oid), Some(attnum)) if *oid != 0 && *attnum > 0 => Some((*oid, *attnum)),
            _ => None,
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The catalog query for `keys`. The keys are integers, so they are written
/// into the statement as literals: the unnamed-statement protocol this plugin
/// uses (see `client`) then needs no typed parameters.
pub fn lookup_sql(keys: &[(u32, i16)]) -> String {
    let values = keys
        .iter()
        .map(|(oid, attnum)| format!("({oid}::oid, {attnum}::int2)"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT a.attrelid::int8, a.attnum::int4, n.nspname::text, c.relname::text, a.attname::text \
         FROM (VALUES {values}) AS k(oid, attnum) \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = k.oid AND a.attnum = k.attnum \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE NOT a.attisdropped"
    )
}

/// Builds the `column_sources` array, aligned with the result columns. A
/// column is `null` when it has no table origin or the catalog could not name
/// it (for example the table was dropped while the query ran). Returns `None`
/// when no column resolved at all, so the field is left out.
pub fn build_column_sources(
    origins: &[ColumnOrigin],
    resolved: &ResolvedOrigins,
) -> Option<Vec<Value>> {
    let sources: Vec<Value> = origins
        .iter()
        .map(|(oid, attnum)| {
            let resolved = oid.zip(*attnum).and_then(|key| resolved.get(&key));
            match resolved {
                // The PostgreSQL protocol does not report the alias a table has
                // in the query, so there is no `table_alias`.
                Some(r) => json!({
                    "schema": r.schema,
                    "table": r.table,
                    "column": r.column,
                }),
                None => Value::Null,
            }
        })
        .collect();
    sources.iter().any(|s| !s.is_null()).then_some(sources)
}

/// Looks `keys` up in the catalog. A lookup that fails yields an empty map: the
/// server has answered, so the connection is still good.
///
/// `None` means the lookup timed out. Its statement may still be running, so
/// `client` must be discarded with a server-side cancel, as
/// [`Discard`](crate::handlers::read_only::Discard) does when it is dropped.
///
/// Must not run inside a transaction that still has something to commit.
pub(crate) async fn lookup(client: &PgClient, keys: &[(u32, i16)]) -> Option<ResolvedOrigins> {
    let mut out = ResolvedOrigins::new();
    if keys.is_empty() {
        return Some(out);
    }
    let rows = match tokio::time::timeout(
        LOOKUP_TIMEOUT,
        client.query_typed(&lookup_sql(keys), &[]),
    )
    .await
    {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) => {
            log::debug!("column origin lookup failed: {e}");
            return Some(out);
        }
        Err(_) => {
            log::warn!("PostgreSQL: column origin lookup timed out, closing the connection");
            return None;
        }
    };
    for row in rows {
        let (Ok(oid), Ok(attnum), Ok(schema), Ok(table), Ok(column)) = (
            row.try_get::<_, i64>(0),
            row.try_get::<_, i32>(1),
            row.try_get::<_, String>(2),
            row.try_get::<_, String>(3),
            row.try_get::<_, String>(4),
        ) else {
            continue;
        };
        let (Ok(oid), Ok(attnum)) = (u32::try_from(oid), i16::try_from(attnum)) else {
            continue;
        };
        out.insert(
            (oid, attnum),
            ResolvedOrigin {
                schema,
                table,
                column,
            },
        );
    }
    Some(out)
}

/// Adds `column_sources` to `result` when at least one column has a name.
pub fn insert_column_sources(
    result: &mut Value,
    origins: &[ColumnOrigin],
    resolved: &ResolvedOrigins,
) {
    if let (Some(sources), Some(object)) = (
        build_column_sources(origins, resolved),
        result.as_object_mut(),
    ) {
        object.insert("column_sources".to_string(), Value::Array(sources));
    }
}
