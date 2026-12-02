//! Value extraction from tokio-postgres rows to serde_json::Value.
//!
//! This plugin owns the PG type → JSON mapping outright: the built-in driver it
//! once mirrored (`src-tauri/src/drivers/postgres/extract/`) has been removed
//! from the host, so this file is the source of truth for the output contract
//! the host and persisted fixtures expect.
//!
//! The four temporal types (DATE/TIME/TIMESTAMP/TIMESTAMPTZ) decode via custom
//! `FromSql` impls (`PgDate`/`PgTime`/`PgTimestamp`/`PgTimestampTz` below) that
//! read the raw Postgres wire bytes directly and format to fixed strings
//! (`%Y-%m-%d`, `%H:%M:%S`, `%Y-%m-%d %H:%M:%S`; TIMESTAMPTZ in UTC with no
//! zone suffix). The custom decode covers the full Postgres range (4713 BC –
//! ~5.88M AD for DATE) and matches chrono's `%Y` padding — the sign lives
//! outside the 4-digit field (`-0050`, `+10000`) — which neither jiff (i16
//! year bound, sign-ins-width) nor a stock library `strftime` reproduces.
//! Infinity sentinels (`i32::MAX`/`i64::MAX`/MIN) decode to `null`, matching
//! the old chrono path. See the wire-format tests in `extract_tests`.

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde_json::Value as JsonValue;
use tokio_postgres::types::{FromSql, Kind, Type};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::utils::values::float4_to_json;

/// JavaScript's Number.MAX_SAFE_INTEGER (2^53 - 1).
pub(crate) const JS_MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Mirror of [`JS_MAX_SAFE_INTEGER`] for unsigned values (XID8's wire format
/// is unsigned). Matches the builtin driver's `common/safe_int.rs::JS_MAX_SAFE_UINT`.
const JS_MAX_SAFE_UINT: u64 = 9_007_199_254_740_991;

/// Extract a single column value from a row as a JSON value.
/// Matches the builtin driver's extraction behavior exactly.
///
/// Dispatches on `ty.kind()` first — Simple/Enum/Array/Range — mirroring the
/// builtin driver's `extract/mod.rs` structure, so new types slot into the
/// bucket that matches how the builtin organizes `extract/simple.rs`,
/// `extract/array.rs`, `extract/range.rs`, etc. Each bucket below still runs
/// the exact same `Type::` equality checks (and falls through to the same
/// string-or-null fallback) the single flat match used before this
/// restructure — this change is purely structural.
pub fn extract_value(row: &Row, index: usize) -> JsonValue {
    let col_type = row.columns()[index].type_().clone();

    match col_type.kind() {
        Kind::Simple => extract_simple_kind(&col_type, row, index),
        Kind::Enum(_) => try_extract::<EnumLabel>(row, index, |v| JsonValue::String(v.0)),
        Kind::Array(_) => extract_array_kind(&col_type, row, index),
        Kind::Range(_) => extract_range_kind(&col_type, row, index),
        Kind::Multirange(_) => try_extract::<MultirangeValue>(row, index, |v| v.0),
        // Domain types unwrap to their base type and recurse — a domain
        // over int4 decodes exactly like a plain int4 column. Matches the
        // builtin's `Kind::Domain(ty) => simple::extract_or_null(ty, raw)`.
        Kind::Domain(ref base) => extract_simple_kind(base, row, index),
        Kind::Composite(_) => try_extract::<CompositeValue>(row, index, |v| v.0),
        // Anything not yet modeled above falls through to the same
        // string-or-null fallback every unmatched type used before this
        // restructure.
        _ => extract_string_or_null_fallback(row, index),
    }
}

/// `Kind::Simple` bucket: scalar types with no element/subtype (everything
/// except enum/array/range/composite/domain/multirange).
fn extract_simple_kind(col_type: &Type, row: &Row, index: usize) -> JsonValue {
    match *col_type {
        ref t if *t == Type::BOOL => try_extract::<bool>(row, index, JsonValue::Bool),
        ref t if *t == Type::INT2 => try_extract::<i16>(row, index, JsonValue::from),
        ref t if *t == Type::INT4 => try_extract::<i32>(row, index, JsonValue::from),
        ref t if *t == Type::INT8 => try_extract::<i64>(row, index, i64_to_json),
        ref t if *t == Type::FLOAT4 => try_extract::<f32>(row, index, float4_to_json),
        ref t if *t == Type::FLOAT8 => try_extract::<f64>(row, index, |v| {
            serde_json::Number::from_f64(v)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null)
        }),
        ref t if *t == Type::NUMERIC => {
            try_extract::<Decimal>(row, index, |v| JsonValue::String(v.to_string()))
        }
        ref t
            if *t == Type::TEXT
                || *t == Type::VARCHAR
                || *t == Type::BPCHAR
                || *t == Type::NAME =>
        {
            try_extract::<String>(row, index, JsonValue::String)
        }
        ref t if *t == Type::UUID => {
            try_extract::<Uuid>(row, index, |v| JsonValue::String(v.to_string()))
        }
        ref t if *t == Type::DATE => try_extract::<PgDate>(row, index, JsonValue::from),
        ref t if *t == Type::TIME => try_extract::<PgTime>(row, index, JsonValue::from),
        ref t if *t == Type::TIMETZ => try_extract::<TimeTz>(row, index, JsonValue::from),
        ref t if *t == Type::INTERVAL => try_extract::<Interval>(row, index, JsonValue::from),
        ref t if *t == Type::TIMESTAMP => try_extract::<PgTimestamp>(row, index, JsonValue::from),
        ref t if *t == Type::TIMESTAMPTZ => {
            try_extract::<PgTimestampTz>(row, index, JsonValue::from)
        }
        ref t if *t == Type::JSON || *t == Type::JSONB => {
            try_extract::<serde_json::Value>(row, index, |v| v)
        }
        ref t if *t == Type::BYTEA => try_extract::<Vec<u8>>(row, index, |v| {
            JsonValue::String(crate::utils::blob::encode_blob(&v))
        }),
        ref t if *t == Type::INET || *t == Type::CIDR => {
            try_extract::<CidrOrInet>(row, index, JsonValue::from)
        }
        ref t if *t == Type::MACADDR => try_extract::<MacAddr>(row, index, JsonValue::from),
        ref t if *t == Type::MACADDR8 => try_extract::<MacAddr8>(row, index, JsonValue::from),
        ref t if *t == Type::BIT || *t == Type::VARBIT => {
            try_extract::<BitOrVarBit>(row, index, JsonValue::from)
        }
        ref t if *t == Type::XID => try_extract::<Xid>(row, index, JsonValue::from),
        ref t if *t == Type::CID => try_extract::<Cid>(row, index, JsonValue::from),
        ref t if *t == Type::TID => try_extract::<Tid>(row, index, JsonValue::from),
        ref t if *t == Type::XID8 => try_extract::<Xid8>(row, index, JsonValue::from),
        ref t if *t == Type::REGPROC => try_extract::<RegProc>(row, index, JsonValue::from),
        ref t if *t == Type::REGPROCEDURE => {
            try_extract::<RegProcedure>(row, index, JsonValue::from)
        }
        ref t if *t == Type::REGOPER => try_extract::<RegOper>(row, index, JsonValue::from),
        ref t if *t == Type::REGOPERATOR => try_extract::<RegOperator>(row, index, JsonValue::from),
        ref t if *t == Type::REGCLASS => try_extract::<RegClass>(row, index, JsonValue::from),
        ref t if *t == Type::REGTYPE => try_extract::<RegType>(row, index, JsonValue::from),
        ref t if *t == Type::REGCONFIG => try_extract::<RegConfig>(row, index, JsonValue::from),
        ref t if *t == Type::REGDICTIONARY => {
            try_extract::<RegDictionary>(row, index, JsonValue::from)
        }
        ref t if *t == Type::REGNAMESPACE => {
            try_extract::<RegNamespace>(row, index, JsonValue::from)
        }
        ref t if *t == Type::REGROLE => try_extract::<RegRole>(row, index, JsonValue::from),
        ref t if *t == Type::REGCOLLATION => {
            try_extract::<RegCollation>(row, index, JsonValue::from)
        }
        ref t if *t == Type::OID => try_extract::<u32>(row, index, JsonValue::from),
        ref t if *t == Type::MONEY => try_extract::<Money>(row, index, JsonValue::from),
        ref t if *t == Type::POINT => try_extract::<Point>(row, index, JsonValue::from),
        ref t if *t == Type::LSEG => try_extract::<Lseg>(row, index, JsonValue::from),
        ref t if *t == Type::BOX => try_extract::<PgBox>(row, index, JsonValue::from),
        ref t if *t == Type::POLYGON => try_extract::<Polygon>(row, index, JsonValue::from),
        ref t if *t == Type::PATH => try_extract::<Path>(row, index, JsonValue::from),
        ref t if *t == Type::LINE => try_extract::<Line>(row, index, JsonValue::from),
        ref t if *t == Type::CIRCLE => try_extract::<Circle>(row, index, JsonValue::from),
        ref t if *t == Type::XML => try_extract::<Xml>(row, index, JsonValue::from),
        ref t if *t == Type::REFCURSOR => try_extract::<RefCursor>(row, index, JsonValue::from),
        ref t if *t == Type::PG_NODE_TREE => try_extract::<PgNodeTree>(row, index, JsonValue::from),
        ref t if *t == Type::JSONPATH => try_extract::<JsonPath>(row, index, JsonValue::from),
        ref t if *t == Type::TS_VECTOR => try_extract::<TsVector>(row, index, JsonValue::from),
        ref t if *t == Type::TSQUERY => try_extract::<TsQuery>(row, index, JsonValue::from),
        ref t if *t == Type::GTS_VECTOR => try_extract::<GtsVector>(row, index, JsonValue::from),
        ref t if *t == Type::PG_LSN => try_extract::<PgLsn>(row, index, JsonValue::from),
        ref t if *t == Type::TXID_SNAPSHOT || *t == Type::PG_SNAPSHOT => {
            try_extract::<TxidSnapshotOrPgSnapshot>(row, index, JsonValue::from)
        }
        ref t if *t == Type::PG_MCV_LIST => try_extract::<PgMcvList>(row, index, JsonValue::from),
        ref t if *t == Type::PG_DEPENDENCIES => {
            try_extract::<PgDependencies>(row, index, JsonValue::from)
        }
        ref t if *t == Type::PG_NDISTINCT => {
            try_extract::<PgNdistinct>(row, index, JsonValue::from)
        }
        ref t if *t == Type::PG_BRIN_BLOOM_SUMMARY => {
            try_extract::<PgBrinBloomSummary>(row, index, JsonValue::from)
        }
        ref t if *t == Type::PG_BRIN_MINMAX_MULTI_SUMMARY => {
            try_extract::<PgBrinMinmaxMultiSummary>(row, index, JsonValue::from)
        }
        // pgvector types have dynamic OIDs (no `Type::` constant exists),
        // so they must be matched by name rather than by equality above —
        // same reasoning as the `hstore` arm just below.
        ref t if t.name() == "vector" => try_extract::<PgVector>(row, index, JsonValue::from),
        ref t if t.name() == "halfvec" => try_extract::<PgHalfVector>(row, index, JsonValue::from),
        ref t if t.name() == "sparsevec" => {
            try_extract::<PgSparseVector>(row, index, JsonValue::from)
        }
        // hstore is an extension type (no well-known OID), matched by name like
        // the builtin driver's `extract/simple.rs::extract_or_null`. tokio-postgres
        // decodes it natively as HashMap<String, Option<String>>.
        ref t if t.name() == "hstore" => {
            try_extract::<HashMap<String, Option<String>>>(row, index, |v| {
                serde_json::to_value(v).unwrap_or(JsonValue::Null)
            })
        }
        _ => extract_string_or_null_fallback(row, index),
    }
}

/// Lossless extraction for the table-copy read path (`read_rows`). Parallel to
/// [`extract_value`], but the display-lossy scalar types use full-precision
/// decoders: FLOAT4/FLOAT8 return NaN/Infinity as text strings (not `null`),
/// DATE/TIMESTAMP/TIMESTAMPTZ return infinity sentinels as text (not `null`)
/// and emit BC dates in PostgreSQL's `"0043-01-01 BC"` format (not
/// `"-0043-01-01"`), TIME accepts 24:00:00, TIME/TIMESTAMP keep fractional
/// seconds, TIMESTAMPTZ keeps the `+00:00` offset, BYTEA is base64-encoded in
/// full (not the 10 KB preview), NUMERIC is decoded from its base-10000 wire
/// bytes via [`PgNumeric`] (the display path's `rust_decimal::Decimal` is
/// 96-bit and cannot represent wide values or `NaN`), MONEY is formatted as a
/// decimal text string (not integer cents), JSON/JSONB returns serialized
/// JSON text (so `jsonb '"hello"'` round-trips as `"\"hello\""`), and INTERVAL
/// does not normalize months/hours into years/days (matching PostgreSQL's
/// `interval_out`). Arrays delegate to [`extract_array_lossless`], which
/// decodes each element through the lossless byte-level dispatcher.
/// Ranges, composites, and multiranges still delegate to [`extract_value`]
/// — temporal values nested in those stay lossy (documented limitation).
pub fn extract_value_lossless(row: &Row, index: usize) -> JsonValue {
    let col_type = row.columns()[index].type_().clone();

    match col_type.kind() {
        Kind::Simple => extract_simple_kind_lossless(&col_type, row, index),
        Kind::Array(_) => extract_array_lossless(&col_type, row, index),
        // Non-simple kinds delegate to the display path (lossy for temporal
        // ranges/composites — out of scope for this PR, scalar+array-only copy).
        _ => extract_value(row, index),
    }
}

/// The lossless `Kind::Simple` bucket: overrides the display-lossy arms
/// (FLOAT4, FLOAT8, DATE, TIME, TIMESTAMP, TIMESTAMPTZ, BYTEA, NUMERIC, MONEY,
/// JSON/JSONB) and delegates the rest to [`extract_simple_kind`].
fn extract_simple_kind_lossless(col_type: &Type, row: &Row, index: usize) -> JsonValue {
    match *col_type {
        // FLOAT4: `serde_json::Number::from_f64` rejects NaN/Infinity (JSON has
        // no representation for them) and the display path's `float4_to_json`
        // silently turns them into `Null` for the same reason. The lossless
        // path returns the text strings PostgreSQL uses (`'nan'::float4` →
        // "NaN"), so a NaN/Infinity survives the copy instead of becoming NULL.
        ref t if *t == Type::FLOAT4 => try_extract::<f32>(row, index, |v| {
            if v.is_nan() {
                JsonValue::String("NaN".to_string())
            } else if v.is_infinite() {
                JsonValue::String(if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
            } else {
                float4_to_json(v)
            }
        }),
        ref t if *t == Type::FLOAT8 => try_extract::<f64>(row, index, |v| {
            if v.is_nan() {
                JsonValue::String("NaN".to_string())
            } else if v.is_infinite() {
                JsonValue::String(if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
            } else {
                serde_json::Number::from_f64(v)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null)
            }
        }),
        ref t if *t == Type::DATE => try_extract::<PgDateFull>(row, index, JsonValue::from),
        ref t if *t == Type::TIME => try_extract::<PgTimeFull>(row, index, JsonValue::from),
        ref t if *t == Type::TIMESTAMP => {
            try_extract::<PgTimestampFull>(row, index, JsonValue::from)
        }
        ref t if *t == Type::TIMESTAMPTZ => {
            try_extract::<PgTimestampTzFull>(row, index, JsonValue::from)
        }
        ref t if *t == Type::BYTEA => try_extract::<Vec<u8>>(row, index, |v| {
            JsonValue::String(crate::utils::blob::encode_blob_full(&v))
        }),
        // NUMERIC: the display path (`extract_simple_kind`) decodes through
        // `rust_decimal::Decimal`, a 96-bit mantissa that cannot represent
        // values beyond ~28-29 significant digits or `NaN` — they silently
        // become `Null`. The lossless path must keep wide values and `NaN`,
        // so it decodes the base-10000 wire bytes directly via `PgNumeric`
        // (#214 item 1). The display path keeps `Decimal` (truncation is
        // acceptable there).
        ref t if *t == Type::NUMERIC => {
            try_extract::<PgNumeric>(row, index, |v| JsonValue::String(v.0))
        }
        // MONEY: the display path decodes the i64 cents and renders them as
        // a JS-safe integer via `i64_to_json` — losing the decimal-point
        // semantics (`$123.45` → `12345`, a raw integer). The lossless path
        // formats the cents as a decimal string (`12345` → `"123.45"`), so
        // the value round-trips through `insert_records`'s money parser
        // (#220 item 3). Matches PostgreSQL's `money_out` format: sign,
        // dollars, '.', zero-padded 2-digit cents.
        ref t if *t == Type::MONEY => try_extract::<PgMoneyText>(row, index, JsonValue::from),
        // JSON/JSONB: the display path returns the bare `JsonValue` (so
        // `jsonb '"hello"'` → `Value::String("hello")` → host receives the
        // raw string "hello" without JSON quotes). The lossless path returns
        // `v.to_string()` — the serialized JSON text (`"\"hello\""`) — so a
        // scalar JSON string round-trips through `insert_records`.
        ref t if *t == Type::JSON || *t == Type::JSONB => {
            try_extract::<serde_json::Value>(row, index, |v| JsonValue::String(v.to_string()))
        }
        // INTERVAL: the display path (`extract_simple_kind`) normalizes months
        // > 11 into years and hours > 23 into days, matching the old built-in.
        // The lossless path must NOT normalize — PostgreSQL's `interval_out`
        // keeps `48 hours` as `48:00:00` (not `2 days`) and `13 months` as
        // `13 mons` (not `1 year 1 mons`). Without this, a read→insert round-trip
        // rewrites the value's text form, which changes the result of
        // `timestamptz + interval` across a DST boundary (#222).
        ref t if *t == Type::INTERVAL => try_extract::<PgIntervalText>(row, index, JsonValue::from),
        // All other scalar types are already lossless — reuse the display path.
        _ => extract_simple_kind(col_type, row, index),
    }
}

/// Lossless `Kind::Array(_)` bucket for the table-copy read path. Mirrors
/// [`extract_array_kind`] but every element is decoded through the lossless
/// byte-level dispatcher ([`extract_simple_kind_from_bytes`], which has
/// lossless overrides for FLOAT4/FLOAT8/DATE/TIME/TIMESTAMP/TIMESTAMPTZ/
/// NUMERIC/MONEY/JSON) instead of the display-path decoders. The eight
/// hardcoded fast-paths in [`extract_array_kind`] use tokio-postgres's
/// `Vec<Option<T>>: FromSql` with display-lossy `T`s (e.g. `f32` →
/// `float4_to_json` turns NaN into `Null`); this function replaces those with
/// [`ArrayValue::from_sql`], which parses the wire format directly and calls
/// the lossless per-element decoder for every element type — so a `float8[]`
/// containing NaN, or a `timestamptz[]` containing infinity, survives the copy
/// the same way a scalar column does.
fn extract_array_lossless(col_type: &Type, row: &Row, index: usize) -> JsonValue {
    // Every array type — the eight hardcoded fast-paths and the generic
    // fallback alike — goes through `ArrayValue::from_sql`, which parses the
    // 1-D array wire format and decodes each element via
    // `extract_simple_kind_from_bytes` (now lossless for the display-lossy
    // types). Multi-dimensional arrays fall back to the display path (which
    // returns null for them — same as the scalar lossless path's infinity
    // behavior before this PR; multi-dim lossless is out of scope).
    match try_extract::<ArrayValue>(row, index, |v| v.0) {
        JsonValue::Null => {
            // `ArrayValue::from_sql` rejects multi-dimensional arrays with an
            // error, which `try_extract` turns into `Null`. Try the display
            // path as a last resort — it may produce a text representation for
            // some multi-dim arrays via the string fallback.
            extract_array_kind(col_type, row, index)
        }
        other => other,
    }
}

/// `Kind::Array(_)` bucket: the eight hardcoded fast-paths (checked against
/// the outer array `Type::` constant), falling back to the generic per-element
/// decoder for any other array element type (e.g. `enum[]`, `hstore[]`).
fn extract_array_kind(col_type: &Type, row: &Row, index: usize) -> JsonValue {
    match *col_type {
        ref t if *t == Type::INT2_ARRAY => try_extract::<Vec<Option<i16>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| e.map(JsonValue::from).unwrap_or(JsonValue::Null))
                    .collect(),
            )
        }),
        ref t if *t == Type::INT4_ARRAY => try_extract::<Vec<Option<i32>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| e.map(JsonValue::from).unwrap_or(JsonValue::Null))
                    .collect(),
            )
        }),
        ref t if *t == Type::INT8_ARRAY => try_extract::<Vec<Option<i64>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| e.map(i64_to_json).unwrap_or(JsonValue::Null))
                    .collect(),
            )
        }),
        ref t if *t == Type::TEXT_ARRAY || *t == Type::VARCHAR_ARRAY => {
            try_extract::<Vec<Option<String>>>(row, index, |v| {
                JsonValue::Array(
                    v.into_iter()
                        .map(|e| e.map(JsonValue::String).unwrap_or(JsonValue::Null))
                        .collect(),
                )
            })
        }
        ref t if *t == Type::FLOAT4_ARRAY => try_extract::<Vec<Option<f32>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| e.map(float4_to_json).unwrap_or(JsonValue::Null))
                    .collect(),
            )
        }),
        ref t if *t == Type::FLOAT8_ARRAY => try_extract::<Vec<Option<f64>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| {
                        e.and_then(serde_json::Number::from_f64)
                            .map(JsonValue::Number)
                            .unwrap_or(JsonValue::Null)
                    })
                    .collect(),
            )
        }),
        ref t if *t == Type::BOOL_ARRAY => try_extract::<Vec<Option<bool>>>(row, index, |v| {
            JsonValue::Array(
                v.into_iter()
                    .map(|e| e.map(JsonValue::Bool).unwrap_or(JsonValue::Null))
                    .collect(),
            )
        }),
        // Generic fallback for arrays whose element type isn't one of the
        // hardcoded fast-paths above (int2/int4/int8/float4/float8/bool/
        // text/varchar) — e.g. enum[] or hstore[]. tokio_postgres's built-in
        // `Vec<T>: FromSql` requires a single concrete `T`, which can't
        // express "decode each element the way `extract_value` would for a
        // scalar column of that type" — so this parses the array wire
        // format directly and recurses per-element, matching the builtin
        // driver's generic `Kind::Array` dispatch (`extract/mod.rs` +
        // `extract/array.rs::try_extract_elem`).
        _ => try_extract::<ArrayValue>(row, index, |v| v.0),
    }
}

/// `Kind::Range(_)` bucket. PostgreSQL's six built-in range types are
/// enumerated explicitly (unchanged from the pre-restructure flat match)
/// rather than accepting any `Kind::Range` generically — an
/// extension-defined range type falls to the same string-or-null fallback
/// every other unhandled type does, matching pre-restructure behavior
/// exactly (broadening this to "any Kind::Range" is new-type scope, not a
/// restructure).
fn extract_range_kind(col_type: &Type, row: &Row, index: usize) -> JsonValue {
    match *col_type {
        ref t
            if *t == Type::INT4_RANGE
                || *t == Type::INT8_RANGE
                || *t == Type::NUM_RANGE
                || *t == Type::TS_RANGE
                || *t == Type::TSTZ_RANGE
                || *t == Type::DATE_RANGE =>
        {
            try_extract_range(row, index)
        }
        _ => extract_string_or_null_fallback(row, index),
    }
}

/// Fallback for any type not explicitly handled: many types have text
/// representations, so try decoding as a plain string before giving up and
/// returning `Null`. This is the single fallback path every unmatched type
/// (in any `Kind`) reaches — unchanged from the pre-restructure catch-all.
fn extract_string_or_null_fallback(row: &Row, index: usize) -> JsonValue {
    match row.try_get::<_, String>(index) {
        Ok(s) => JsonValue::String(s),
        Err(_) => JsonValue::Null,
    }
}

/// Safely convert i64 to JSON: numbers within JS safe integer range are
/// JSON numbers; larger values become JSON strings to prevent precision loss.
fn i64_to_json(v: i64) -> JsonValue {
    // `unsigned_abs`, not `abs`: `i64::MIN` has no positive counterpart.
    if v.unsigned_abs() <= JS_MAX_SAFE_UINT {
        JsonValue::from(v)
    } else {
        JsonValue::String(v.to_string())
    }
}

/// Safely convert u64 to JSON: mirrors [`i64_to_json`] for XID8's unsigned
/// wire format. Matches the builtin driver's `common/safe_int.rs::u64_to_json`.
fn u64_to_json(v: u64) -> JsonValue {
    if v <= JS_MAX_SAFE_UINT {
        JsonValue::from(v)
    } else {
        JsonValue::String(v.to_string())
    }
}

/// Helper: try to extract a typed value from the row, returning JsonValue::Null
/// on any failure (NULL column, type mismatch, etc.).
fn try_extract<'a, T>(row: &'a Row, index: usize, map: impl FnOnce(T) -> JsonValue) -> JsonValue
where
    T: tokio_postgres::types::FromSql<'a>,
{
    match row.try_get::<_, Option<T>>(index) {
        Ok(Some(v)) => map(v),
        Ok(None) => JsonValue::Null,
        Err(_) => {
            // Type mismatch — try string fallback
            match row.try_get::<_, Option<String>>(index) {
                Ok(Some(s)) => JsonValue::String(s),
                _ => JsonValue::Null,
            }
        }
    }
}

/// Extract a range-typed column (INT4RANGE, TSRANGE, etc.) using the generic
/// `Type::kind()` dispatch (matches the builtin's `Kind::Range(subtype)`
/// handling) rather than per-range-type constants, since range subtypes are
/// resolved dynamically from the column's element type.
fn try_extract_range(row: &Row, index: usize) -> JsonValue {
    match row.try_get::<_, Option<RangeValue>>(index) {
        Ok(Some(v)) => JsonValue::String(v.0),
        Ok(None) => JsonValue::Null,
        Err(_) => JsonValue::Null,
    }
}

/// Wraps the raw range wire format: 1 flag byte, then 0-2 length-prefixed
/// bound values (each a 4-byte big-endian length followed by that many
/// bytes), formatted as `"[lower, upper)"` (bracket/paren per bound
/// inclusivity) matching `src-tauri/src/drivers/postgres/extract/range.rs`.
struct RangeValue(String);

impl<'a> FromSql<'a> for RangeValue {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let subtype = match ty.kind() {
            Kind::Range(t) => t.clone(),
            _ => return Err("expected a range type".into()),
        };
        let mut buf = raw;
        match extract_range_or_null(&subtype, &mut buf) {
            JsonValue::String(s) => Ok(Self(s)),
            _ => Err("empty range buffer".into()),
        }
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Range(_))
    }
}

/// Decode one range value from a mutable buffer, advancing `buf` past
/// everything it consumes — the shape every caller with a shared, advancing
/// buffer needs (both the scalar `RangeValue` wrapper above and
/// `Multirange`'s per-range loop, which must call this repeatedly without
/// re-slicing from scratch each time). Matches
/// `extract/range.rs::extract_or_null` in the builtin, including its
/// `Null` return for an empty buffer (used by both callers to signal
/// "nothing left to decode").
fn extract_range_or_null(subtype: &Type, buf: &mut &[u8]) -> JsonValue {
    if buf.is_empty() {
        return JsonValue::Null;
    }
    let flag = buf[0];
    *buf = &buf[1..];

    // RANGE_EMPTY flag bit 0
    if (flag & 1) == 1 {
        return JsonValue::String("empty".to_string());
    }

    let lower_char = if (flag & (1 << 1)) == 0 { '(' } else { '[' };
    let upper_char = if (flag & (1 << 2)) == 0 { ')' } else { ']' };

    let mut out = String::new();
    out.push(lower_char);

    // RANGE_LB_INF flag bit 3 — lower bound is unbounded (nothing pushed).
    if flag & (1 << 3) == 0 {
        // A present-but-unextractable lower bound short-circuits the
        // whole range to "null, null" and returns immediately — matches
        // the builtin's early-return on lower-bound extraction failure.
        match extract_range_bound(subtype, buf) {
            Some(s) => out.push_str(&s),
            None => {
                out.push_str("null, null");
                out.push(upper_char);
                return JsonValue::String(out);
            }
        }
    }
    out.push_str(", ");

    // RANGE_UB_INF flag bit 4 — upper bound is unbounded (nothing pushed).
    if flag & (1 << 4) == 0 {
        if let Some(s) = extract_range_bound(subtype, buf) {
            out.push_str(&s);
        } else {
            out.push_str("null");
        }
    }
    out.push(upper_char);

    JsonValue::String(out)
}

/// Read one length-prefixed bound value from a range buffer and format it
/// the same way `extract_value` would for a plain column of that subtype.
fn extract_range_bound(subtype: &Type, buf: &mut &[u8]) -> Option<String> {
    if buf.len() < 4 {
        return None;
    }
    let len = i32::from_be_bytes(buf[..4].try_into().ok()?);
    *buf = &buf[4..];
    if len < 0 {
        return None;
    }
    let len = len as usize;
    if buf.len() < len {
        return None;
    }
    let (value_buf, rest) = buf.split_at(len);
    *buf = rest;

    let json = extract_simple_from_bytes(subtype, value_buf);
    match json {
        JsonValue::Null => None,
        // Matches the builtin's `range.push_str(&val.to_string())`: calling
        // `.to_string()` on a serde_json::Value quotes strings (producing
        // `"2026-01-01 00:00:00"` inside the range) but leaves numbers bare
        // (producing `1` not `"1"`) — do not special-case String here.
        other => Some(other.to_string()),
    }
}

/// MULTIRANGE (`int4multirange`, `int8multirange`, `nummultirange`,
/// `tsmultirange`, `tstzmultirange`, `datemultirange`): 4-byte range count,
/// then that many ranges, each a 4-byte length prefix followed by that
/// many bytes in the same wire format `extract_range_or_null` already
/// decodes. Formatted as `"{range1,range2,...}"` (ranges joined by a bare
/// comma, no space — distinct from the `", "` separator used *inside* each
/// range between its own bounds). Matches
/// `extract/multi_range.rs::extract_or_null`.
pub(crate) struct MultirangeValue(JsonValue);

impl<'a> FromSql<'a> for MultirangeValue {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let subtype = match ty.kind() {
            Kind::Multirange(t) => t.clone(),
            _ => return Err("expected a multirange type".into()),
        };

        if raw.len() < 4 {
            return Ok(Self(JsonValue::Null));
        }
        let count = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let mut buf = &raw[4..];

        if count == 0 {
            return Ok(Self(JsonValue::from("{}")));
        }

        let mut ranges = String::from('{');

        for _ in 0..count - 1 {
            // 4-byte length prefix ahead of each range's own bytes — skip it.
            // The builtin's loop also pushes a comma unconditionally after each
            // non-last range and relies on the next iteration starting cleanly.
            // If the next range's length prefix is missing/truncated, the comma
            // already in `ranges` would produce invalid syntax (e.g. `"{[1, 5),}"`).
            // The builtin shares this truncation-path quirk, but unlike the builtin
            // we strip the trailing comma before closing — producing a valid, parseable
            // multirange string even for truncated wire data. This is a deliberate,
            // documented deviation from the builtin in an otherwise-unreachable
            // code path (the server always sends complete, atomic wire values).
            if buf.len() < 4 {
                if ranges.ends_with(',') {
                    ranges.pop();
                }
                ranges.push('}');
                return Ok(Self(JsonValue::String(ranges)));
            }
            buf = &buf[4..];

            match extract_range_or_null(&subtype, &mut buf) {
                JsonValue::String(r) => ranges.push_str(&r),
                other => ranges.push_str(&other.to_string()),
            }
            ranges.push(',');
        }

        // The final range has no trailing comma. Strip any leftover comma from
        // a prior loop iteration in case the final length prefix is missing.
        if buf.len() < 4 {
            if ranges.ends_with(',') {
                ranges.pop();
            }
            ranges.push('}');
            return Ok(Self(JsonValue::String(ranges)));
        }
        buf = &buf[4..];

        match extract_range_or_null(&subtype, &mut buf) {
            JsonValue::String(r) => ranges.push_str(&r),
            other => ranges.push_str(&other.to_string()),
        }
        ranges.push('}');

        Ok(Self(JsonValue::String(ranges)))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Multirange(_))
    }
}

impl From<MultirangeValue> for JsonValue {
    fn from(v: MultirangeValue) -> Self {
        v.0
    }
}

/// COMPOSITE (any user-defined `CREATE TYPE ... AS (...)` row type, e.g.
/// `pg_type`'s row type itself, or a custom struct-like type): 4-byte
/// field count (unused here — the real field names/types come from
/// `Type::fields()`, known ahead of time from the column's type metadata,
/// not from the wire), then per field a 4-byte type OID (skipped — the
/// type is already known from `Field::type_()`) and a 4-byte
/// length-prefixed value (-1 length = NULL). Decodes each field the same
/// way `extract_simple_kind`/`extract_array_kind`/etc. would for a scalar
/// column of that type. A field whose value can't be extracted (buffer
/// truncated, unsupported type) gets `null`, and every field after it
/// also gets `null` rather than aborting the whole composite — matches
/// the builtin's "extract or fill nulls" recovery behavior. Matches
/// `extract/composite.rs::extract_or_null`.
pub(crate) struct CompositeValue(JsonValue);

impl<'a> FromSql<'a> for CompositeValue {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let fields = match ty.kind() {
            Kind::Composite(fields) => fields,
            _ => return Err("expected a composite type".into()),
        };

        if raw.is_empty() {
            return Ok(Self(JsonValue::Null));
        }

        let mut buf = raw;
        Ok(Self(extract_composite_fields(fields, &mut buf)))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Composite(_))
    }
}

impl From<CompositeValue> for JsonValue {
    fn from(v: CompositeValue) -> Self {
        v.0
    }
}

fn extract_composite_fields(fields: &[tokio_postgres::types::Field], buf: &mut &[u8]) -> JsonValue {
    let mut map = serde_json::Map::with_capacity(fields.len());

    // Skip the 4-byte field count — the real field list comes from `fields`.
    if buf.len() < 4 {
        fill_composite_nulls(fields, &mut map);
        return JsonValue::Object(map);
    }
    *buf = &buf[4..];

    for (i, field) in fields.iter().enumerate() {
        // Skip the 4-byte field type OID — already known from `field.type_()`.
        if buf.len() < 4 {
            fill_composite_nulls(&fields[i..], &mut map);
            return JsonValue::Object(map);
        }
        *buf = &buf[4..];

        match extract_composite_field_value(field.type_(), buf) {
            Some(value) => {
                map.insert(field.name().to_string(), value);
            }
            None => {
                map.insert(field.name().to_string(), JsonValue::Null);
                if i + 1 < fields.len() {
                    fill_composite_nulls(&fields[i + 1..], &mut map);
                    return JsonValue::Object(map);
                }
            }
        }
    }

    JsonValue::Object(map)
}

fn fill_composite_nulls(
    fields: &[tokio_postgres::types::Field],
    map: &mut serde_json::Map<String, JsonValue>,
) {
    for field in fields {
        map.insert(field.name().to_string(), JsonValue::Null);
    }
}

/// Extract one composite field's length-prefixed value (-1 length = NULL,
/// returned as `None` so the caller can fill it and every later field with
/// `null` per the builtin's recovery behavior — see `extract_composite_fields`).
/// Delegates to `extract_kind_from_bytes` (shared with array-element
/// decoding) for the actual per-`Kind` dispatch, rather than duplicating
/// it — a composite field's type can be any `Kind` an array element can
/// be, plus `Composite` again (nested composites) and `Range`/
/// `Multirange` (PostgreSQL allows range/multirange-typed composite
/// fields; it does NOT allow them as array element types recursively in
/// the same way, but the dispatch function handles both callers' needs
/// identically either way).
fn extract_composite_field_value(field_type: &Type, buf: &mut &[u8]) -> Option<JsonValue> {
    if buf.len() < 4 {
        return None;
    }
    let len = i32::from_be_bytes(buf[..4].try_into().ok()?);
    *buf = &buf[4..];
    if len < 0 {
        return Some(JsonValue::Null);
    }
    let len = len as usize;
    if buf.len() < len {
        return None;
    }
    let (value_buf, rest) = buf.split_at(len);
    *buf = rest;

    Some(extract_kind_from_bytes(field_type, value_buf))
}

/// Format a raw byte buffer as JSON for the subset of simple PG types that
/// can appear as range bounds in this plugin's test corpus (integers,
/// numeric, date/timestamp). Falls back to Null for anything else.
pub(crate) fn extract_simple_from_bytes(ty: &Type, buf: &[u8]) -> JsonValue {
    match *ty {
        Type::INT4 => i32::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        Type::INT8 => i64::from_sql(ty, buf)
            .map(i64_to_json)
            .unwrap_or(JsonValue::Null),
        Type::NUMERIC => Decimal::from_sql(ty, buf)
            .map(|v| JsonValue::String(v.to_string()))
            .unwrap_or(JsonValue::Null),
        Type::DATE => PgDate::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        Type::TIMESTAMP => PgTimestamp::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        Type::TIMESTAMPTZ => PgTimestampTz::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ => JsonValue::Null,
    }
}

/// Wraps the raw wire format of a 1-D Postgres array whose element type
/// isn't one of the hardcoded fast-paths in `extract_value` (e.g. `enum[]`
/// or `hstore[]`). Format: 4-byte dimension count, 4-byte has-nulls flag,
/// 4-byte element type OID, then per dimension an 8-byte (length,
/// lower_bound) pair, then the elements themselves as length-prefixed
/// values (-1 length = NULL element). Decodes each element the same way
/// `extract_value` would for a scalar column of that type, matching the
/// builtin driver's generic `Kind::Array` dispatch
/// (`extract/mod.rs` + `extract/array.rs::try_extract_elem`). Multi-
/// dimensional arrays fall back to `Null`, consistent with this file's
/// existing hardcoded array arms (which only ever handle 1-D arrays).
pub(crate) struct ArrayValue(pub(crate) JsonValue);

impl<'a> FromSql<'a> for ArrayValue {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let elem_type = match ty.kind() {
            Kind::Array(t) => t.clone(),
            _ => return Err("expected an array type".into()),
        };

        if raw.len() < 12 {
            return Err("array buffer too short for header".into());
        }
        let dimensions = i32::from_be_bytes(raw[0..4].try_into().unwrap());
        if dimensions == 0 {
            return Ok(Self(JsonValue::Array(vec![])));
        }
        if dimensions != 1 {
            // Multi-dimensional arrays aren't modeled by this decoder —
            // fall back to Null rather than misinterpreting the layout.
            return Err("multi-dimensional array not supported".into());
        }

        let mut buf = &raw[12..];
        if buf.len() < 8 {
            return Err("array buffer too short for dimension header".into());
        }
        let len = i32::from_be_bytes(buf[0..4].try_into().unwrap());
        if len < 0 {
            return Err("invalid array dimension length".into());
        }
        buf = &buf[8..]; // skip length + lower_bound

        // Don't pre-allocate based on the claimed length: it's untrusted
        // (comes straight off the wire) and a truncated/malformed buffer
        // could claim up to i32::MAX elements while containing far fewer
        // bytes, turning a single bad row into a multi-gigabyte allocation
        // before the truncation check below ever runs. `Vec::new()` grows
        // by amortized doubling as elements are actually read, so the
        // allocation stays proportional to what's really in the buffer.
        let mut elements = Vec::new();
        for _ in 0..len {
            if buf.len() < 4 {
                return Err("array buffer truncated before element length".into());
            }
            let elem_len = i32::from_be_bytes(buf[0..4].try_into().unwrap());
            buf = &buf[4..];
            if elem_len < 0 {
                elements.push(JsonValue::Null);
                continue;
            }
            let elem_len = elem_len as usize;
            if buf.len() < elem_len {
                return Err("array buffer truncated before element value".into());
            }
            let (elem_buf, rest) = buf.split_at(elem_len);
            buf = rest;
            elements.push(extract_element_from_bytes(&elem_type, elem_buf));
        }

        Ok(Self(JsonValue::Array(elements)))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Array(_))
    }
}

/// Decode one array element's raw bytes as JSON. A thin wrapper around
/// `extract_kind_from_bytes` — kept as a separate name for readability at
/// `ArrayValue::from_sql`'s call site.
fn extract_element_from_bytes(ty: &Type, buf: &[u8]) -> JsonValue {
    extract_kind_from_bytes(ty, buf)
}

/// Decode a raw byte buffer as JSON for *any* `Kind` — the shared dispatcher
/// behind both `ArrayValue`'s per-element decoding and
/// `CompositeValue`'s per-field decoding. A value nested inside an array or
/// a composite can be any of these `Kind`s (PostgreSQL allows composite
/// fields of array/range/multirange/domain/nested-composite type; it does
/// NOT allow an array's element type to itself be an array, but the
/// dispatch is identical either way, so one function serves both callers).
/// Mirrors the builtin's `try_extract_elem`/`try_extract_field`, which are
/// themselves near-identical `Kind` dispatches for the same reason.
fn extract_kind_from_bytes(ty: &Type, buf: &[u8]) -> JsonValue {
    match ty.kind() {
        Kind::Range(subtype) => {
            let mut inner_buf = buf;
            extract_range_or_null(subtype, &mut inner_buf)
        }
        Kind::Multirange(_) => MultirangeValue::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        Kind::Domain(base) => extract_kind_from_bytes(base, buf),
        Kind::Composite(fields) => {
            let mut inner_buf = buf;
            extract_composite_fields(fields, &mut inner_buf)
        }
        // Array-of-array is not a real PostgreSQL element type (multi-
        // dimensional arrays use a different wire encoding entirely, and
        // ArrayValue::from_sql already rejects `dimensions != 1` for
        // that), but dispatch here defensively rather than assuming a
        // caller never passes one.
        Kind::Array(_) => ArrayValue::from_sql(ty, buf)
            .map(|v| v.0)
            .unwrap_or(JsonValue::Null),
        _ => extract_simple_kind_from_bytes(ty, buf),
    }
}

/// `Kind::Simple` + `Kind::Enum` + hstore-by-name dispatch, from raw bytes
/// with no `Row`/`index` available (used by array elements and composite
/// fields, both of which only ever hand this function a length-delimited
/// value slice, not a whole row). Covers the exact same type set as
/// `extract_simple_kind` (the `Row`-based scalar-column dispatcher) — kept
/// as a separate function because every arm here calls `T::from_sql`
/// directly against a byte slice rather than `try_extract`'s
/// `row.try_get::<_, Option<T>>`.
pub(crate) fn extract_simple_kind_from_bytes(ty: &Type, buf: &[u8]) -> JsonValue {
    match ty {
        _ if *ty == Type::BOOL => bool::from_sql(ty, buf)
            .map(JsonValue::Bool)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::INT2 => i16::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::OID => u32::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::FLOAT4 => f32::from_sql(ty, buf)
            .map(|v| {
                if v.is_nan() {
                    JsonValue::String("NaN".to_string())
                } else if v.is_infinite() {
                    JsonValue::String(if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
                } else {
                    float4_to_json(v)
                }
            })
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::FLOAT8 => f64::from_sql(ty, buf)
            .map(|v| {
                if v.is_nan() {
                    JsonValue::String("NaN".to_string())
                } else if v.is_infinite() {
                    JsonValue::String(if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
                } else {
                    serde_json::Number::from_f64(v)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null)
                }
            })
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TEXT
            || *ty == Type::VARCHAR
            || *ty == Type::BPCHAR
            || *ty == Type::NAME =>
        {
            String::from_sql(ty, buf)
                .map(JsonValue::String)
                .unwrap_or(JsonValue::Null)
        }
        _ if *ty == Type::UUID => Uuid::from_sql(ty, buf)
            .map(|v| JsonValue::String(v.to_string()))
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TIMETZ => TimeTz::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::INTERVAL => PgIntervalText::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::JSON || *ty == Type::JSONB => serde_json::Value::from_sql(ty, buf)
            .map(|v| JsonValue::String(v.to_string()))
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::BYTEA => Vec::<u8>::from_sql(ty, buf)
            .map(|v| JsonValue::String(crate::utils::blob::encode_blob(&v)))
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::INET || *ty == Type::CIDR => CidrOrInet::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::MACADDR => MacAddr::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::MACADDR8 => MacAddr8::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::BIT || *ty == Type::VARBIT => BitOrVarBit::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::XID => Xid::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::CID => Cid::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TID => Tid::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::XID8 => Xid8::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGPROC => RegProc::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGPROCEDURE => RegProcedure::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGOPER => RegOper::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGOPERATOR => RegOperator::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGCLASS => RegClass::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGTYPE => RegType::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGCONFIG => RegConfig::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGDICTIONARY => RegDictionary::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGNAMESPACE => RegNamespace::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGROLE => RegRole::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REGCOLLATION => RegCollation::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::MONEY => PgMoneyText::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::POINT => Point::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::LSEG => Lseg::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::BOX => PgBox::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::POLYGON => Polygon::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PATH => Path::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::LINE => Line::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::CIRCLE => Circle::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::XML => Xml::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::REFCURSOR => RefCursor::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_NODE_TREE => PgNodeTree::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::JSONPATH => JsonPath::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TS_VECTOR => TsVector::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TSQUERY => TsQuery::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::GTS_VECTOR => GtsVector::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_LSN => PgLsn::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TXID_SNAPSHOT || *ty == Type::PG_SNAPSHOT => {
            TxidSnapshotOrPgSnapshot::from_sql(ty, buf)
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null)
        }
        _ if *ty == Type::PG_MCV_LIST => PgMcvList::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_DEPENDENCIES => PgDependencies::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_NDISTINCT => PgNdistinct::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_BRIN_BLOOM_SUMMARY => PgBrinBloomSummary::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::PG_BRIN_MINMAX_MULTI_SUMMARY => {
            PgBrinMinmaxMultiSummary::from_sql(ty, buf)
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null)
        }
        _ if matches!(ty.kind(), Kind::Enum(_)) => EnumLabel::from_sql(ty, buf)
            .map(|v| JsonValue::String(v.0))
            .unwrap_or(JsonValue::Null),
        // pgvector types have dynamic OIDs (no `Type::` constant exists),
        // so they must be matched by name rather than by equality above.
        _ if ty.name() == "vector" => PgVector::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if ty.name() == "halfvec" => PgHalfVector::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if ty.name() == "sparsevec" => PgSparseVector::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if ty.name() == "hstore" => HashMap::<String, Option<String>>::from_sql(ty, buf)
            .map(|v| serde_json::to_value(v).unwrap_or(JsonValue::Null))
            .unwrap_or(JsonValue::Null),
        // Lossless temporal/numeric overrides for array elements and composite
        // fields: the display-path decoders below (`extract_simple_from_bytes`)
        // use `PgDate`/`PgTimestamp`/`PgTimestampTz` which reject infinity
        // sentinels (→ null) and `Decimal` which can't hold wide NUMERIC. For
        // array/composite elements the lossless equivalents are needed so a
        // NaN/Infinity, date infinity, or 38-digit numeric inside an array or
        // composite doesn't silently become null — matching the scalar
        // lossless path (`extract_simple_kind_lossless`).
        _ if *ty == Type::DATE => PgDateFull::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TIME => PgTimeFull::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TIMESTAMP => PgTimestampFull::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::TIMESTAMPTZ => PgTimestampTzFull::from_sql(ty, buf)
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
        _ if *ty == Type::NUMERIC => PgNumeric::from_sql(ty, buf)
            .map(|v| JsonValue::String(v.0))
            .unwrap_or(JsonValue::Null),
        _ => extract_simple_from_bytes(ty, buf),
    }
}

/// PostgreSQL enum wire format is just the label's UTF-8 bytes — no length
/// prefix, no OID-checked decoding. Matches
/// `src-tauri/src/drivers/postgres/extract/enum.rs::extract_or_null`.
pub(crate) struct EnumLabel(pub(crate) String);

impl<'a> FromSql<'a> for EnumLabel {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(std::str::from_utf8(raw)?.to_string()))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Enum(_))
    }
}

/// MONEY (display path): total value in cents (or the smallest fractional
/// unit of the database's locale). Wire format is identical to INT8 — a
/// big-endian i64 — so decoding just reinterprets those bytes and reuses
/// `i64_to_json` for the same JS-safe-integer stringification `INT8` gets.
/// Matches `src-tauri/src/drivers/postgres/extract/advanced_types.rs::Money`.
///
/// The lossless `read_rows` path uses [`PgMoneyText`] instead, which formats
/// the cents as a decimal string (`"123.45"`) so the value round-trips
/// through `insert_records` without a 100x scale error.
pub(crate) struct Money(i64);

impl<'a> FromSql<'a> for Money {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(<i64 as FromSql>::from_sql(&Type::INT8, raw)?))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::MONEY
    }
}

impl From<Money> for JsonValue {
    fn from(value: Money) -> Self {
        i64_to_json(value.0)
    }
}

/// Lossless MONEY decoder for the table-copy read path. The display path's
/// [`Money`] renders the raw i64 cents as a JS-safe integer (`12345` →
/// `12345`), losing the decimal semantics. This decoder formats the cents as
/// a decimal string matching PostgreSQL's `money_out`: sign, dollars, `.`,
/// zero-padded 2-digit cents (`12345` → `"123.45"`, `-3` → `"-0.03"`). The
/// string round-trips through `insert_records`'s money parser (#220 item 3).
pub(crate) struct PgMoneyText(String);

impl<'a> FromSql<'a> for PgMoneyText {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for MONEY, got {}", raw.len()).into());
        }
        let cents = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        let sign = if cents < 0 { "-" } else { "" };
        let abs = cents.unsigned_abs();
        let dollars = abs / 100;
        let remaining_cents = abs % 100;
        Ok(Self(format!("{sign}{dollars}.{remaining_cents:02}")))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::MONEY
    }
}

impl From<PgMoneyText> for JsonValue {
    fn from(v: PgMoneyText) -> Self {
        JsonValue::String(v.0)
    }
}

/// NUMERIC's base-10000 wire format, decoded to its exact decimal text for the
/// lossless `read_rows` path (#214 item 1). `rust_decimal::Decimal` (the
/// display path's decoder, `extract_simple_kind`) holds a 96-bit mantissa
/// (~28–29 significant digits) and cannot represent `NaN`, so a
/// `numeric(38,10)` value over 29 digits or a `NaN` makes `Decimal::from_sql`
/// return `Err`; `try_extract`'s `String` fallback rejects `NUMERIC`, so the
/// cell silently becomes `Null`. This decoder reads the wire bytes directly
/// and builds the decimal string with no big-number crate, reproducing
/// PostgreSQL 16's `numeric_out`/`get_str_from_var` (`numeric.c`,
/// `DEC_DIGITS = 4`, `NBASE = 10000`) so a wide value or `NaN` survives the
/// copy instead of turning into `NULL`.
pub(crate) struct PgNumeric(pub String);

/// NUMERIC sign flags, from `numeric.c` / `rust_decimal`'s driver.
const NUMERIC_NEG: u16 = 0x4000;
const NUMERIC_SPECIAL: u16 = 0xC000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_PINF: u16 = 0xD000;
const NUMERIC_NINF: u16 = 0xF000;

impl<'a> FromSql<'a> for PgNumeric {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        use std::io::Cursor;
        let mut cur = Cursor::new(raw);
        let two = |c: &mut Cursor<&[u8]>| -> std::io::Result<u16> {
            let mut b = [0u8; 2];
            std::io::Read::read_exact(c, &mut b)?;
            Ok(u16::from_be_bytes(b))
        };

        let ndigits = two(&mut cur)?;
        let weight = two(&mut cur)? as i16;
        let sign = two(&mut cur)?;
        let dscale = two(&mut cur)?;

        // Specials (NaN, ±Infinity): `numeric_out` returns the bare string;
        // dscale is ignored. A value whose sign has the special high bits is a
        // special regardless of its digit array. An unrecognized special sign
        // (e.g. 0xE000) is an error, not a silent "NaN" — a corrupted/
        // non-canonical wire payload must not fabricate a value (#214 review).
        if (sign & NUMERIC_SPECIAL) == NUMERIC_SPECIAL {
            return Ok(Self(match sign {
                NUMERIC_NAN => "NaN".to_string(),
                NUMERIC_PINF => "Infinity".to_string(),
                NUMERIC_NINF => "-Infinity".to_string(),
                _ => {
                    return Err(format!("PgNumeric: unrecognized special sign 0x{sign:04X}").into())
                }
            }));
        }
        // A non-special sign other than 0x0000 (positive) or 0x4000 (negative)
        // is not defined by PostgreSQL's numeric wire format — reject it
        // rather than silently decoding as positive (#214 review finding).
        if sign != 0x0000 && sign != NUMERIC_NEG {
            return Err(format!("PgNumeric: unrecognized sign 0x{sign:04X}").into());
        }

        let mut digits = Vec::with_capacity(ndigits as usize);
        for _ in 0..ndigits {
            let dig = two(&mut cur)?;
            // Each base-10000 group must be 0..=9999. A group >= 10000 would
            // make the digit-extraction arithmetic emit non-digit ASCII chars
            // (e.g. (b'0' + 10) = ':') into the output — reject it instead of
            // silently producing garbage (#214 review finding).
            if dig > 9999 {
                return Err(
                    format!("PgNumeric: digit group {dig} exceeds base-10000 range").into(),
                );
            }
            digits.push(dig);
        }

        // Reproduce `get_str_from_var` (PostgreSQL 16, `DEC_DIGITS == 4`).
        let mut out = String::new();
        if sign == NUMERIC_NEG {
            out.push('-');
        }

        // Integer part: iterate d = 0..=weight, reading digit d from the
        // array when in range, else 0. The first group suppresses leading
        // zeros; if weight < 0 a single '0' is emitted and `d` is set to
        // `weight + 1` so the fractional loop starts there — reading leading
        // zero groups (d < 0 → digit 0) before reaching `digits[0]`. This
        // matches PostgreSQL's `get_str_from_var`, which sets `d = weight + 1`
        // in the weight < 0 case. Without this, `0.00001234` (weight=-2,
        // digits=[1234], dscale=8) would decode as `0.12340000` — silent data
        // corruption on any value below 0.0001.
        let mut d: i32 = if weight < 0 {
            out.push('0');
            weight as i32 + 1
        } else {
            0
        };
        if weight >= 0 {
            while d <= weight as i32 {
                let dig = if (d as usize) < digits.len() {
                    digits[d as usize]
                } else {
                    0
                };
                let mut putit = d > 0;
                // Extract the four decimal digits of this base-10000 group,
                // most-significant first, suppressing leading zeros only in the
                // first group (`d == 0`).
                let mut rem = dig;
                let d1 = rem / 1000;
                rem -= d1 * 1000;
                putit |= d1 > 0;
                if putit {
                    out.push((b'0' + d1 as u8) as char);
                }
                let d1 = rem / 100;
                rem -= d1 * 100;
                putit |= d1 > 0;
                if putit {
                    out.push((b'0' + d1 as u8) as char);
                }
                let d1 = rem / 10;
                rem -= d1 * 10;
                putit |= d1 > 0;
                if putit {
                    out.push((b'0' + d1 as u8) as char);
                }
                out.push((b'0' + rem as u8) as char);
                d += 1;
            }
        }

        // Fractional part: if dscale > 0, emit '.' then exactly dscale digits
        // (four per group, continuing `d` past the integer groups and reading 0
        // for missing digits). Truncate to dscale total.
        if dscale > 0 {
            out.push('.');
            let mut emitted = 0u16;
            while emitted < dscale {
                let dig = if d >= 0 && (d as usize) < digits.len() {
                    digits[d as usize]
                } else {
                    0
                };
                let mut rem = dig;
                let d1 = rem / 1000;
                rem -= d1 * 1000;
                if emitted < dscale {
                    out.push((b'0' + d1 as u8) as char);
                    emitted += 1;
                }
                let d1 = rem / 100;
                rem -= d1 * 100;
                if emitted < dscale {
                    out.push((b'0' + d1 as u8) as char);
                    emitted += 1;
                }
                let d1 = rem / 10;
                rem -= d1 * 10;
                if emitted < dscale {
                    out.push((b'0' + d1 as u8) as char);
                    emitted += 1;
                }
                if emitted < dscale {
                    out.push((b'0' + rem as u8) as char);
                    emitted += 1;
                }
                d += 1;
            }
        }

        Ok(Self(out))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

/// Convert days-since-2000-01-01 to (astronomical_year, month, day) over the
/// full Postgres DATE range (4713 BC – ~5.88M AD). Uses Howard Hinnant's
/// `civil_from_days` algorithm (https://howardhinnant.github.io/date_algorithms.html),
/// which operates in signed `i64` arithmetic — no modular u32 wrapping, so it
/// covers the full range where the Neri-Schneider u32 algorithm collides past
/// ~year 2.9M AD. Astronomical year 0 = 1 BC, matching chrono and the proleptic
/// Gregorian calendar. `pub(crate)` so the sibling test module can exercise
/// the algorithm directly (repo's TDD-for-parity convention).
pub(crate) fn days_since_2000_to_ymd(days_since_2000: i64) -> (i64, u8, u8) {
    // Howard Hinnant's civil_from_days (era-based, i64 arithmetic — no modular
    // u32 wrapping, so it covers the full Postgres range). Input shifts:
    // Postgres days since 2000-01-01 → +10957 → Unix days (1970-01-01) →
    // +719468 → days since 0000-03-01 (Hinnant's epoch).
    let z = days_since_2000 + 10_957 + 719_468; // days since 0000-03-01
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]: day of era
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400; // astronomical year
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]: month index from March
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]: day of month
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y }; // Jan/Feb belong to the prior year
    (year, m as u8, d as u8)
}

/// Inverse of `days_since_2000_to_ymd` — (astronomical_year, month, day) → days
/// since 2000-01-01. Uses Howard Hinnant's `days_from_civil` (i64 arithmetic).
/// Exists for the round-trip property test that de-risks the algorithm; not
/// called on the decode path.
pub(crate) fn ymd_to_days_since_2000(year: i64, month: u8, day: u8) -> i64 {
    let y = if month <= 2 { year - 1 } else { year }; // Jan/Feb belong to prior year
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as i64) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let z = era * 146_097 + doe - 719_468; // days since 1970-01-01
    z - 10_957 // days since 2000-01-01
}

/// Format a year per chrono's `%Y` rule (chrono 0.4.45
/// `src/format/formatting.rs::write_year`). The sign lives OUTSIDE the 4-digit
/// field: 1000..=9999 → 4 digits no sign; 0..=999 → zero-padded to 4 no sign;
/// <0 or >=10000 → `format!("{:+05}")` (forced sign + 4 zero-padded digits).
/// This is the divergence jiff's `strftime` had (sign counted toward the
/// width → `"-050"`; chrono → `"-0050"`). `pub(crate)` for direct unit testing.
pub(crate) fn format_year_chrono(year: i64) -> String {
    if (1000..=9999).contains(&year) {
        format!("{year}")
    } else if (0..=999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{year:+05}")
    }
}

/// Format a date (year-month-day) with PostgreSQL's BC convention for the
/// lossless path. For BC years (astronomical year ≤ 0), PostgreSQL emits the
/// absolute year value zero-padded to 4 digits, followed by ` BC` — e.g.
/// 50 BC → `"0050-01-01 BC"`, not `"-0049-01-01"`. For AD years the output is
/// identical to [`format_year_chrono`] with no suffix. `pub(crate)` for direct
/// unit testing.
pub(crate) fn format_date_with_bc(year: i64, month: u8, day: u8) -> String {
    let base = format_date_no_bc(year, month, day);
    if year <= 0 {
        format!("{base} BC")
    } else {
        base
    }
}

/// Format just the date part (year-month-day) without a `BC` suffix, using
/// PostgreSQL's BC year numbering. Used by [`PgTimestampFull`] and
/// [`PgTimestampTzFull`], which append ` BC` at the *end* of the full string
/// (after the time and timezone offset), not after the date — e.g. PostgreSQL
/// prints a BC timestamp as `"0050-03-15 12:30:45 BC"`, not
/// `"0050-03-15 BC 12:30:45"`. `pub(crate)` for direct unit testing.
pub(crate) fn format_date_no_bc(year: i64, month: u8, day: u8) -> String {
    if year < 0 {
        // PostgreSQL uses the BC year number (not the astronomical year):
        // astronomical year -49 = 50 BC. The conversion is BC_year =
        // -(astronomical_year) + 1, since astronomical year 0 = 1 BC.
        let bc_year = (-(year)) + 1;
        format!("{bc_year:04}-{month:02}-{day:02}")
    } else if year == 0 {
        // Astronomical year 0 = 1 BC in PostgreSQL's convention.
        format!("0001-{month:02}-{day:02}")
    } else {
        // AD years: format the year without `format_year_chrono`'s `+` prefix
        // for years ≥ 10000 — PostgreSQL's date/timestamp input parser rejects
        // the `+` sign ("time zone displacement out of range"), so the
        // lossless round-trip path must emit `10000-01-01`, not `+10000-01-01`.
        if (0..=9999).contains(&year) {
            format!("{year:04}-{month:02}-{day:02}")
        } else {
            format!("{year}-{month:02}-{day:02}")
        }
    }
}

/// DATE: 4-byte big-endian i32 = days since 2000-01-01. Postgres reserves
/// `i32::MAX`/`i32::MIN` as ±infinity sentinels; the old chrono path decoded
/// these via `NaiveDate`, whose range check (±262143) rejected them → `Err` →
/// `null`. The Neri-Schneider decode has no range check, so reject the
/// sentinels explicitly to preserve that null (otherwise they'd decode to a
/// ~5.88M-AD date string — a worse divergence than the one being fixed).
pub(crate) struct PgDate {
    year: i64,
    month: u8,
    day: u8,
}

impl<'a> FromSql<'a> for PgDate {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!("expected 4 bytes for DATE, got {}", raw.len()).into());
        }
        let days = i32::from_be_bytes(raw[0..4].try_into().unwrap());
        if days == i32::MAX || days == i32::MIN {
            return Err("infinity/-infinity sentinel not representable".into());
        }
        let (year, month, day) = days_since_2000_to_ymd(i64::from(days));
        Ok(Self { year, month, day })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::DATE
    }
}

impl From<PgDate> for JsonValue {
    fn from(v: PgDate) -> Self {
        JsonValue::String(format!(
            "{}-{:02}-{:02}",
            format_year_chrono(v.year),
            v.month,
            v.day
        ))
    }
}

/// Lossless variant of [`PgDate`] for the table-copy read path. The display
/// `PgDate` rejects the `i32::MAX`/`i32::MIN` infinity sentinels with `Err`
/// (→ `null` via `try_extract`); this variant returns the text
/// `"infinity"` / `"-infinity"` PostgreSQL uses, so a DATE infinity survives
/// the copy instead of becoming `NULL` (#220 item 2b).
pub(crate) struct PgDateFull {
    /// `Some` for infinity sentinels; `None` for a real date (fields below).
    infinity: Option<String>,
    year: i64,
    month: u8,
    day: u8,
}

impl<'a> FromSql<'a> for PgDateFull {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!("expected 4 bytes for DATE, got {}", raw.len()).into());
        }
        let days = i32::from_be_bytes(raw[0..4].try_into().unwrap());
        if days == i32::MAX {
            return Ok(Self {
                infinity: Some("infinity".to_string()),
                year: 0,
                month: 0,
                day: 0,
            });
        }
        if days == i32::MIN {
            return Ok(Self {
                infinity: Some("-infinity".to_string()),
                year: 0,
                month: 0,
                day: 0,
            });
        }
        let (year, month, day) = days_since_2000_to_ymd(i64::from(days));
        Ok(Self {
            infinity: None,
            year,
            month,
            day,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::DATE
    }
}

impl From<PgDateFull> for JsonValue {
    fn from(v: PgDateFull) -> Self {
        if let Some(s) = v.infinity {
            return JsonValue::String(s);
        }
        JsonValue::String(format_date_with_bc(v.year, v.month, v.day))
    }
}

/// TIME: 8-byte big-endian i64 = microseconds since midnight (0..86_400_000_000).
/// Fractional seconds are truncated (matches chrono `%S`, not `TimeTz`'s
/// `.ffffff` emission — this is the whole-seconds output contract).
pub(crate) struct PgTime {
    hrs: u8,
    mins: u8,
    secs: u8,
}

impl<'a> FromSql<'a> for PgTime {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIME, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if !(0..86_400_000_000).contains(&micros) {
            return Err(format!("time microseconds out of range: {micros}").into());
        }
        let hrs = (micros / 3_600_000_000) as u8;
        let rem = micros % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let rem = rem % 60_000_000;
        let secs = (rem / 1_000_000) as u8; // truncates fractional seconds
        Ok(Self { hrs, mins, secs })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIME
    }
}

impl From<PgTime> for JsonValue {
    fn from(v: PgTime) -> Self {
        JsonValue::String(format!("{:02}:{:02}:{:02}", v.hrs, v.mins, v.secs))
    }
}

/// TIMESTAMP: 8-byte big-endian i64 = microseconds since 2000-01-01 00:00:00.
/// `i64::MAX`/`i64::MIN` are ±infinity sentinels (rejected → null, same as
/// the old chrono `NaiveDateTime` path). Output is the naive instant, no zone.
pub(crate) struct PgTimestamp {
    year: i64,
    month: u8,
    day: u8,
    hrs: u8,
    mins: u8,
    secs: u8,
}

impl<'a> FromSql<'a> for PgTimestamp {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIMESTAMP, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if micros == i64::MAX || micros == i64::MIN {
            return Err("infinity/-infinity sentinel not representable".into());
        }
        let days = micros.div_euclid(86_400_000_000);
        let rem = micros.rem_euclid(86_400_000_000);
        let (year, month, day) = days_since_2000_to_ymd(days);
        let hrs = (rem / 3_600_000_000) as u8;
        let rem = rem % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let secs = (rem % 60_000_000 / 1_000_000) as u8;
        Ok(Self {
            year,
            month,
            day,
            hrs,
            mins,
            secs,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMP
    }
}

impl From<PgTimestamp> for JsonValue {
    fn from(v: PgTimestamp) -> Self {
        JsonValue::String(format!(
            "{}-{:02}-{:02} {:02}:{:02}:{:02}",
            format_year_chrono(v.year),
            v.month,
            v.day,
            v.hrs,
            v.mins,
            v.secs
        ))
    }
}

/// TIMESTAMPTZ: identical wire format to TIMESTAMP (i64 micros since
/// 2000-01-01 UTC). Output is the UTC instant formatted without a zone
/// suffix, matching the old chrono `DateTime<Utc>` path. Separate type only
/// so `accepts` can match `Type::TIMESTAMPTZ`.
pub(crate) struct PgTimestampTz {
    inner: PgTimestamp,
}

impl<'a> FromSql<'a> for PgTimestampTz {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIMESTAMPTZ, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if micros == i64::MAX || micros == i64::MIN {
            return Err("infinity/-infinity sentinel not representable".into());
        }
        let days = micros.div_euclid(86_400_000_000);
        let rem = micros.rem_euclid(86_400_000_000);
        let (year, month, day) = days_since_2000_to_ymd(days);
        let hrs = (rem / 3_600_000_000) as u8;
        let rem = rem % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let secs = (rem % 60_000_000 / 1_000_000) as u8;
        Ok(Self {
            inner: PgTimestamp {
                year,
                month,
                day,
                hrs,
                mins,
                secs,
            },
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMPTZ
    }
}

impl From<PgTimestampTz> for JsonValue {
    fn from(v: PgTimestampTz) -> Self {
        JsonValue::from(v.inner)
    }
}

/// Lossless variant of [`PgTime`] that retains the sub-second micros, for the
/// table-copy read path (`extract_value_lossless`). The display path's `PgTime`
/// truncates to whole seconds (`HH:MM:SS`); this emits `HH:MM:SS.ffffff` when
/// microseconds are nonzero, exactly matching `TimeTz`'s fractional emission.
pub(crate) struct PgTimeFull {
    hrs: u8,
    mins: u8,
    secs: u8,
    microseconds: u32,
}

impl<'a> FromSql<'a> for PgTimeFull {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIME, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        // Inclusive upper bound: 86_400_000_000 µs = 24:00:00, a valid
        // PostgreSQL TIME value (`'24:00:00'::time` round-trips). The display
        // path's `PgTime` uses an exclusive bound (rejects it → null); the
        // lossless path must keep it (#220 item 2c). At 86_400_000_000 µs the
        // arithmetic produces hrs=24, mins=0, secs=0 → "24:00:00".
        if !(0..=86_400_000_000).contains(&micros) {
            return Err(format!("time microseconds out of range: {micros}").into());
        }
        let hrs = (micros / 3_600_000_000) as u8;
        let rem = micros % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let rem = rem % 60_000_000;
        let secs = (rem / 1_000_000) as u8;
        let microseconds = (rem % 1_000_000) as u32;
        Ok(Self {
            hrs,
            mins,
            secs,
            microseconds,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIME
    }
}

impl From<PgTimeFull> for JsonValue {
    fn from(v: PgTimeFull) -> Self {
        let mut s = format!("{:02}:{:02}:{:02}", v.hrs, v.mins, v.secs);
        if v.microseconds > 0 {
            s.push('.');
            // Zero-pad to 6 digits first, then trim trailing zeros, so 100µs
            // → "000100" → "0001" → ".0001" (correct), not "100" → "1" → ".1"
            // (which PostgreSQL parses as 100,000µs — a 1000× error).
            s.push_str(format!("{:06}", v.microseconds).trim_end_matches('0'));
        }
        JsonValue::String(s)
    }
}

/// Lossless variant of [`PgTimestamp`] that retains sub-second micros, for the
/// table-copy read path. Emits `YYYY-MM-DD HH:MM:SS.ffffff` when micros are
/// nonzero (matching `TimeTz`/`Interval`'s fractional emission).
pub(crate) struct PgTimestampFull {
    year: i64,
    month: u8,
    day: u8,
    hrs: u8,
    mins: u8,
    secs: u8,
    microseconds: u32,
    /// Set to `Some("infinity")` / `Some("-infinity")` when the wire value is
    /// the `i64::MAX` / `i64::MIN` sentinel. When `Some`, all other fields are
    /// zero and `From<Self> for JsonValue` emits the string directly — so a
    /// TIMESTAMP infinity survives the lossless copy as the text PostgreSQL
    /// uses, instead of the `null` the display path produces (#220 item 2b).
    infinity: Option<String>,
}

impl<'a> FromSql<'a> for PgTimestampFull {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIMESTAMP, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if micros == i64::MAX {
            return Ok(Self {
                year: 0,
                month: 0,
                day: 0,
                hrs: 0,
                mins: 0,
                secs: 0,
                microseconds: 0,
                infinity: Some("infinity".to_string()),
            });
        }
        if micros == i64::MIN {
            return Ok(Self {
                year: 0,
                month: 0,
                day: 0,
                hrs: 0,
                mins: 0,
                secs: 0,
                microseconds: 0,
                infinity: Some("-infinity".to_string()),
            });
        }
        let days = micros.div_euclid(86_400_000_000);
        let rem = micros.rem_euclid(86_400_000_000);
        let (year, month, day) = days_since_2000_to_ymd(days);
        let hrs = (rem / 3_600_000_000) as u8;
        let rem = rem % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let rem = rem % 60_000_000;
        let secs = (rem / 1_000_000) as u8;
        let microseconds = (rem % 1_000_000) as u32;
        Ok(Self {
            year,
            month,
            day,
            hrs,
            mins,
            secs,
            microseconds,
            infinity: None,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMP
    }
}

impl From<PgTimestampFull> for JsonValue {
    fn from(v: PgTimestampFull) -> Self {
        if let Some(s) = v.infinity {
            return JsonValue::String(s);
        }
        // PostgreSQL places ` BC` at the end of the full timestamp string,
        // not after the date part: `"0050-03-15 12:30:45 BC"`, not
        // `"0050-03-15 BC 12:30:45"`.
        let mut s = format!(
            "{} {:02}:{:02}:{:02}",
            format_date_no_bc(v.year, v.month, v.day),
            v.hrs,
            v.mins,
            v.secs
        );
        if v.microseconds > 0 {
            s.push('.');
            // Zero-pad to 6 digits first, then trim trailing zeros — see
            // `PgTimeFull::from` for why.
            s.push_str(format!("{:06}", v.microseconds).trim_end_matches('0'));
        }
        if v.year <= 0 {
            s.push_str(" BC");
        }
        JsonValue::String(s)
    }
}

/// Lossless variant of [`PgTimestampTz`] that retains sub-second micros and
/// appends the `+00:00` UTC offset, for the table-copy read path. The wire
/// value is UTC micros; `+00:00` is PostgreSQL's native `timestamptz` text
/// format for UTC and round-trips through `bind_pg_temporal_string`. The
/// display path's `PgTimestampTz` drops both the fractional seconds and the
/// offset.
pub(crate) struct PgTimestampTzFull {
    inner: PgTimestampFull,
}

impl<'a> FromSql<'a> for PgTimestampTzFull {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!("expected 8 bytes for TIMESTAMPTZ, got {}", raw.len()).into());
        }
        let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if micros == i64::MAX {
            return Ok(Self {
                inner: PgTimestampFull {
                    year: 0,
                    month: 0,
                    day: 0,
                    hrs: 0,
                    mins: 0,
                    secs: 0,
                    microseconds: 0,
                    infinity: Some("infinity".to_string()),
                },
            });
        }
        if micros == i64::MIN {
            return Ok(Self {
                inner: PgTimestampFull {
                    year: 0,
                    month: 0,
                    day: 0,
                    hrs: 0,
                    mins: 0,
                    secs: 0,
                    microseconds: 0,
                    infinity: Some("-infinity".to_string()),
                },
            });
        }
        let days = micros.div_euclid(86_400_000_000);
        let rem = micros.rem_euclid(86_400_000_000);
        let (year, month, day) = days_since_2000_to_ymd(days);
        let hrs = (rem / 3_600_000_000) as u8;
        let rem = rem % 3_600_000_000;
        let mins = (rem / 60_000_000) as u8;
        let rem = rem % 60_000_000;
        let secs = (rem / 1_000_000) as u8;
        let microseconds = (rem % 1_000_000) as u32;
        Ok(Self {
            inner: PgTimestampFull {
                year,
                month,
                day,
                hrs,
                mins,
                secs,
                microseconds,
                infinity: None,
            },
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMPTZ
    }
}

impl From<PgTimestampTzFull> for JsonValue {
    fn from(v: PgTimestampTzFull) -> Self {
        // Build directly rather than delegating to `PgTimestampFull::into`:
        // PostgreSQL places the `+00:00` offset before the ` BC` suffix —
        // `"0050-03-15 12:30:45+00 BC"`, not `"0050-03-15 12:30:45 BC+00:00"`.
        if let Some(s) = v.inner.infinity {
            return JsonValue::String(s);
        }
        let mut s = format!(
            "{} {:02}:{:02}:{:02}",
            format_date_no_bc(v.inner.year, v.inner.month, v.inner.day),
            v.inner.hrs,
            v.inner.mins,
            v.inner.secs
        );
        if v.inner.microseconds > 0 {
            s.push('.');
            s.push_str(format!("{:06}", v.inner.microseconds).trim_end_matches('0'));
        }
        // `+00:00` UTC offset, then ` BC` suffix for BC years (if any).
        s.push_str("+00:00");
        if v.inner.year <= 0 {
            s.push_str(" BC");
        }
        JsonValue::String(s)
    }
}

/// TIMETZ: time-of-day + UTC offset. Wire format: 8-byte microseconds since
/// midnight (i64, always non-negative), then a 4-byte signed offset in
/// seconds (positive = west of UTC, hence the sign flip below). Matches
/// `src-tauri/src/drivers/postgres/extract/advanced_types.rs::TimeTz`.
struct TimeTz {
    hrs: u8,
    mins: u8,
    secs: u8,
    microseconds: u32,
    offset_sign: char,
    offset_hrs: u8,
    offset_mins: u8,
    offset_secs: u8,
}

impl<'a> FromSql<'a> for TimeTz {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 12 {
            return Err(format!("expected at least 12 bytes for TIMETZ, got {}", raw.len()).into());
        }
        let mut microseconds = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        if microseconds < 0 {
            return Err("microseconds must not be negative for TIMETZ".into());
        }
        let hrs = (microseconds / (1_000_000 * 60 * 60)) as u8;
        microseconds %= 1_000_000 * 60 * 60;
        let mins = (microseconds / (1_000_000 * 60)) as u8;
        microseconds %= 1_000_000 * 60;
        let secs = (microseconds / 1_000_000) as u8;
        let microseconds = (microseconds % 1_000_000) as u32;

        let mut timezone_offset = i32::from_be_bytes(raw[8..12].try_into().unwrap());
        let offset_sign = if timezone_offset.is_positive() {
            '-'
        } else {
            timezone_offset = -timezone_offset;
            '+'
        };
        let offset_hrs = (timezone_offset / 3600) as u8;
        let remainder = timezone_offset % 3600;
        let offset_mins = (remainder / 60) as u8;
        let offset_secs = (remainder % 60) as u8;

        Ok(Self {
            hrs,
            mins,
            secs,
            microseconds,
            offset_sign,
            offset_hrs,
            offset_mins,
            offset_secs,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMETZ
    }
}

impl From<TimeTz> for JsonValue {
    fn from(v: TimeTz) -> Self {
        let mut time = format!("{:02}:{:02}:{:02}", v.hrs, v.mins, v.secs);
        if v.microseconds > 0 {
            time.push('.');
            time.push_str(v.microseconds.to_string().trim_end_matches('0'));
        }
        time.push_str(&format!("{}{:02}", v.offset_sign, v.offset_hrs));
        if v.offset_mins > 0 {
            time.push_str(&format!(":{:02}", v.offset_mins));
        }
        if v.offset_secs > 0 {
            time.push_str(&format!(":{:02}", v.offset_secs));
        }
        JsonValue::String(time)
    }
}

/// INTERVAL (display path): 8-byte microseconds, 4-byte days, 4-byte months
/// (signed). Normalizes months > 11 into years+months and hours > 23 into
/// days+hours, matching the old built-in driver's display behavior. Used by
/// `extract_simple_kind` (the display path for `execute_query`).
///
/// The lossless `read_rows` path uses [`PgIntervalText`] instead, which
/// preserves the raw wire values without normalization.
struct Interval {
    months: i32,
    days: i32,
    time_micros: i64,
}

impl<'a> FromSql<'a> for Interval {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 16 {
            return Err(format!("expected 16 bytes for INTERVAL, got {}", raw.len()).into());
        }
        let time_micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        let days = i32::from_be_bytes(raw[8..12].try_into().unwrap());
        let months = i32::from_be_bytes(raw[12..16].try_into().unwrap());
        Ok(Self {
            months,
            days,
            time_micros,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INTERVAL
    }
}

impl From<Interval> for JsonValue {
    fn from(v: Interval) -> Self {
        // Normalize: split months > 11 into years+months, hours > 23 into
        // days+hours. Matches the old built-in driver's display behavior.
        let mut months = v.months;
        let mut days = v.days;
        let mut micros = v.time_micros;

        let mut years = 0i32;
        if !(-11..=11).contains(&months) {
            years = months / 12;
            months %= 12;
        }

        let sign = if micros < 0 {
            micros = -micros;
            '-'
        } else {
            '+'
        };
        let mut hrs = micros / (1_000_000 * 60 * 60);
        micros %= 1_000_000 * 60 * 60;
        let mins = (micros / (1_000_000 * 60)) as u8;
        micros %= 1_000_000 * 60;
        let secs = (micros / 1_000_000) as u8;
        let micros = (micros % 1_000_000) as u32;

        if !(-23..=23).contains(&hrs) {
            days += (hrs / 24) as i32;
            hrs %= 24;
        }

        let mut s = String::new();
        if years != 0 {
            let unit = if years == 1 || years == -1 {
                "year"
            } else {
                "years"
            };
            s.push_str(&format!("{} {} ", years, unit));
        }
        if months != 0 {
            let unit = if months == 1 || months == -1 {
                "month"
            } else {
                "months"
            };
            s.push_str(&format!("{} {} ", months, unit));
        }
        if days != 0 {
            let unit = if days == 1 || days == -1 {
                "day"
            } else {
                "days"
            };
            s.push_str(&format!("{} {} ", days, unit));
        }
        if hrs != 0 || mins != 0 || secs != 0 || micros != 0 {
            if sign != '+' {
                s.push(sign);
            }
            s.push_str(&format!("{:02}:{:02}:{:02}", hrs, mins, secs));
            if micros != 0 {
                s.push('.');
                s.push_str(format!("{:06}", micros).trim_end_matches('0'));
            }
        }

        if s.is_empty() {
            JsonValue::String("00:00:00".to_string())
        } else {
            JsonValue::String(s.trim_end().to_string())
        }
    }
}

/// INTERVAL (lossless path): preserves raw months/days/micros without
/// normalization, matching PostgreSQL's `interval_out`. `48 hours` stays
/// `"48:00:00"` (not `"2 days"`); `13 months` stays `"13 mons"` (not
/// `"1 year 1 mons"`). The unit name is `"mon"/"mons"` (PostgreSQL's
/// `interval_out` convention, not `"month"/"months"`).
struct PgIntervalText {
    months: i32,
    days: i32,
    time_micros: i64,
}

impl<'a> FromSql<'a> for PgIntervalText {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 16 {
            return Err(format!("expected 16 bytes for INTERVAL, got {}", raw.len()).into());
        }
        let time_micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
        let days = i32::from_be_bytes(raw[8..12].try_into().unwrap());
        let months = i32::from_be_bytes(raw[12..16].try_into().unwrap());
        Ok(Self {
            months,
            days,
            time_micros,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INTERVAL
    }
}

impl From<PgIntervalText> for JsonValue {
    fn from(v: PgIntervalText) -> Self {
        let mut parts: Vec<String> = Vec::new();

        if v.months != 0 {
            let unit = if v.months == 1 || v.months == -1 {
                "mon"
            } else {
                "mons"
            };
            parts.push(format!("{} {}", v.months, unit));
        }
        if v.days != 0 {
            let unit = if v.days == 1 || v.days == -1 {
                "day"
            } else {
                "days"
            };
            parts.push(format!("{} {}", v.days, unit));
        }
        if v.time_micros != 0 {
            let sign = if v.time_micros < 0 { '-' } else { '+' };
            let abs_micros = v.time_micros.unsigned_abs();
            let hrs = abs_micros / (1_000_000 * 60 * 60);
            let rem = abs_micros % (1_000_000 * 60 * 60);
            let mins = rem / (1_000_000 * 60);
            let rem = rem % (1_000_000 * 60);
            let secs = rem / 1_000_000;
            let micros = rem % 1_000_000;

            let mut time_str = String::new();
            if sign == '-' {
                time_str.push(sign);
            }
            // Zero-pad hours to 2 digits, matching PostgreSQL's interval_out.
            time_str.push_str(&format!("{:02}:{:02}:{:02}", hrs, mins, secs));
            if micros != 0 {
                time_str.push('.');
                time_str.push_str(format!("{:06}", micros).trim_end_matches('0'));
            }
            parts.push(time_str);
        }

        if parts.is_empty() {
            JsonValue::String("00:00:00".to_string())
        } else {
            JsonValue::String(parts.join(" "))
        }
    }
}

/// INET/CIDR wire format: 1 byte family (2=IPv4, 3=IPv6), 1 byte netmask,
/// 1 byte is_cidr flag (ignored — INET and CIDR share this layout), 1 byte
/// address length, then the address bytes. Matches
/// `advanced_types.rs::CidrOrInet`.
struct CidrOrInet {
    addr: std::net::IpAddr,
    netmask: u8,
}

impl<'a> FromSql<'a> for CidrOrInet {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err("invalid buffer size for INET/CIDR".into());
        }
        let family = raw[0];
        let netmask = raw[1];
        let len = raw[3];

        match family {
            2 => {
                if netmask > 32 || len != 4 {
                    return Err("invalid IPv4 INET/CIDR buffer".into());
                }
                let octets: [u8; 4] = raw[4..8].try_into().unwrap();
                Ok(Self {
                    addr: std::net::IpAddr::from(octets),
                    netmask,
                })
            }
            3 => {
                if netmask > 128 || len != 16 || raw.len() < 20 {
                    return Err("invalid IPv6 INET/CIDR buffer".into());
                }
                let bytes: [u8; 16] = raw[4..20].try_into().unwrap();
                Ok(Self {
                    addr: std::net::IpAddr::from(bytes),
                    netmask,
                })
            }
            _ => Err(format!("unexpected INET/CIDR family byte: {family}").into()),
        }
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INET || *ty == Type::CIDR
    }
}

impl From<CidrOrInet> for JsonValue {
    fn from(v: CidrOrInet) -> Self {
        JsonValue::String(format!("{}/{}", v.addr, v.netmask))
    }
}

/// MACADDR: exactly 6 raw bytes. Matches `advanced_types.rs::MacAddr`.
struct MacAddr {
    bytes: [u8; 6],
}

impl<'a> FromSql<'a> for MacAddr {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 6 {
            return Err(format!("expected 6 bytes for MACADDR, got {}", raw.len()).into());
        }
        let mut bytes = [0u8; 6];
        bytes.copy_from_slice(raw);
        Ok(Self { bytes })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::MACADDR
    }
}

impl From<MacAddr> for JsonValue {
    fn from(v: MacAddr) -> Self {
        JsonValue::String(format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            v.bytes[0], v.bytes[1], v.bytes[2], v.bytes[3], v.bytes[4], v.bytes[5]
        ))
    }
}

/// MACADDR8 (EUI-64): exactly 8 raw bytes. Matches
/// `extract/advanced_types.rs::MacAddr8`.
pub(crate) struct MacAddr8 {
    bytes: [u8; 8],
}

impl<'a> FromSql<'a> for MacAddr8 {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 8 {
            return Err(format!("expected 8 bytes for MACADDR8, got {}", raw.len()).into());
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(raw);
        Ok(Self { bytes })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::MACADDR8
    }
}

impl From<MacAddr8> for JsonValue {
    fn from(v: MacAddr8) -> Self {
        JsonValue::String(format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            v.bytes[0],
            v.bytes[1],
            v.bytes[2],
            v.bytes[3],
            v.bytes[4],
            v.bytes[5],
            v.bytes[6],
            v.bytes[7]
        ))
    }
}

/// BIT/VARBIT: 4-byte bit count, then the packed bits (padded to a byte
/// boundary), formatted as a string of '0'/'1' characters. Matches
/// `extract/advanced_types.rs::BitOrVarBit`.
pub(crate) struct BitOrVarBit {
    bits: String,
}

impl<'a> FromSql<'a> for BitOrVarBit {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!(
                "expected at least 4 bytes for BIT/VARBIT, got {}",
                raw.len()
            )
            .into());
        }

        let bits_num = i32::from_be_bytes(raw[..4].try_into().unwrap()) as usize;
        let mut bits_len = bits_num / 8;
        let remainder = bits_num % 8;
        if remainder > 0 {
            bits_len += 1;
        }

        if raw.len() < 4 + bits_len {
            return Err(format!(
                "expected at least {} bytes for BIT/VARBIT, got {}",
                4 + bits_len,
                raw.len()
            )
            .into());
        }

        if bits_len == 0 {
            return Ok(Self {
                bits: String::new(),
            });
        }

        let mut bits = String::with_capacity(bits_num);
        for b in &raw[4..4 + bits_len - 1] {
            bits.push_str(&format!("{:08b}", b));
        }

        let last_byte = format!("{:08b}", raw[4 + bits_len - 1]);
        if remainder > 0 {
            // Remove the zero-padding PostgreSQL appends to fill the last byte.
            bits.push_str(&last_byte[..remainder]);
        } else {
            bits.push_str(&last_byte);
        }

        Ok(Self { bits })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::BIT || *ty == Type::VARBIT
    }
}

impl From<BitOrVarBit> for JsonValue {
    fn from(v: BitOrVarBit) -> Self {
        JsonValue::String(v.bits)
    }
}

/// System-identifier and object-reference ("Reg") types are all plain u32
/// OIDs under the hood. Matches the builtin driver's `advanced_types.rs`
/// `u32_wrapper!` macro — introduced here (the plugin's only macro) rather
/// than hand-writing eleven near-identical structs.
macro_rules! u32_oid_wrapper {
    ($name:ident, $pg_type:ident) => {
        pub(crate) struct $name(u32);

        impl<'a> FromSql<'a> for $name {
            fn from_sql(
                ty: &Type,
                raw: &[u8],
            ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
                Ok(Self(<u32 as FromSql>::from_sql(ty, raw)?))
            }

            fn accepts(ty: &Type) -> bool {
                *ty == Type::$pg_type
            }
        }

        impl From<$name> for JsonValue {
            fn from(v: $name) -> Self {
                JsonValue::from(v.0)
            }
        }
    };
}

u32_oid_wrapper!(Xid, XID);
u32_oid_wrapper!(Cid, CID);
u32_oid_wrapper!(RegProc, REGPROC);
u32_oid_wrapper!(RegProcedure, REGPROCEDURE);
u32_oid_wrapper!(RegOper, REGOPER);
u32_oid_wrapper!(RegOperator, REGOPERATOR);
u32_oid_wrapper!(RegClass, REGCLASS);
u32_oid_wrapper!(RegType, REGTYPE);
u32_oid_wrapper!(RegConfig, REGCONFIG);
u32_oid_wrapper!(RegDictionary, REGDICTIONARY);
u32_oid_wrapper!(RegNamespace, REGNAMESPACE);
u32_oid_wrapper!(RegRole, REGROLE);
u32_oid_wrapper!(RegCollation, REGCOLLATION);

/// XID8: an 8-byte transaction ID, wire-identical to INT8 but logically
/// unsigned — reinterpret the bits as u64 and use the same JS-safe-integer
/// stringification u64 gets. Matches `extract/advanced_types.rs::Xid8`.
pub(crate) struct Xid8(u64);

impl<'a> FromSql<'a> for Xid8 {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(<i64 as FromSql>::from_sql(ty, raw)? as u64))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::XID8
    }
}

impl From<Xid8> for JsonValue {
    fn from(v: Xid8) -> Self {
        u64_to_json(v.0)
    }
}

/// TID: a tuple identifier — 4-byte block number, 2-byte offset — formatted
/// as `"(block, offset)"`. Matches `extract/advanced_types.rs::Tid`.
pub(crate) struct Tid {
    block_num: u32,
    offset: u16,
}

impl<'a> FromSql<'a> for Tid {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 6 {
            return Err(format!("expected 6 bytes for TID, got {}", raw.len()).into());
        }
        Ok(Self {
            block_num: <u32 as FromSql>::from_sql(&Type::OID, &raw[..4])?,
            offset: <i16 as FromSql>::from_sql(&Type::INT2, &raw[4..])? as u16,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TID
    }
}

impl From<Tid> for JsonValue {
    fn from(v: Tid) -> Self {
        JsonValue::String(format!("({}, {})", v.block_num, v.offset))
    }
}

/// POINT: two 8-byte big-endian floats (x, y), formatted as `"(x, y)"`.
/// The base geometric primitive every other geometric type below decodes
/// through. Matches `extract/advanced_types.rs::Point`.
pub(crate) struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn extract(raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 16 {
            return Err(format!("expected 16 bytes for Point, got {}", raw.len()).into());
        }
        Ok(Self {
            x: <f64 as FromSql>::from_sql(&Type::FLOAT8, &raw[..8])?,
            y: <f64 as FromSql>::from_sql(&Type::FLOAT8, &raw[8..])?,
        })
    }
}

impl<'a> FromSql<'a> for Point {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Point::extract(raw)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::POINT
    }
}

impl From<Point> for JsonValue {
    fn from(v: Point) -> Self {
        JsonValue::String(format!("({}, {})", v.x, v.y))
    }
}

/// LSEG: two consecutive 16-byte points, formatted as `"[(x1, y1), (x2, y2)]"`.
/// Matches `extract/advanced_types.rs::Lseg`.
pub(crate) struct Lseg {
    p1: Point,
    p2: Point,
}

impl<'a> FromSql<'a> for Lseg {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 32 {
            return Err(format!("expected 32 bytes for Lseg, got {}", raw.len()).into());
        }
        Ok(Self {
            p1: Point::extract(&raw[..16])?,
            p2: Point::extract(&raw[16..])?,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::LSEG
    }
}

impl From<Lseg> for JsonValue {
    fn from(v: Lseg) -> Self {
        JsonValue::String(format!(
            "[({}, {}), ({}, {})]",
            v.p1.x, v.p1.y, v.p2.x, v.p2.y
        ))
    }
}

/// BOX: two consecutive 16-byte points (upper-right, lower-left), formatted
/// as `"((x1, y1), (x2, y2))"`. Named `PgBox` to avoid shadowing
/// `std::boxed::Box`, matching the builtin's own naming
/// (`extract/advanced_types.rs::PgBox`).
pub(crate) struct PgBox {
    upper_right: Point,
    lower_left: Point,
}

impl<'a> FromSql<'a> for PgBox {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 32 {
            return Err(format!("expected 32 bytes for Box, got {}", raw.len()).into());
        }
        Ok(Self {
            upper_right: Point::extract(&raw[..16])?,
            lower_left: Point::extract(&raw[16..])?,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::BOX
    }
}

impl From<PgBox> for JsonValue {
    fn from(v: PgBox) -> Self {
        JsonValue::String(format!(
            "(({}, {}), ({}, {}))",
            v.upper_right.x, v.upper_right.y, v.lower_left.x, v.lower_left.y
        ))
    }
}

/// POLYGON: 4-byte point count, then that many consecutive 16-byte points,
/// formatted as `"((x1, y1), (x2, y2), ...)"`. Matches
/// `extract/advanced_types.rs::Polygon`. PostgreSQL requires at least one
/// point (there is no "empty polygon" literal), but the decoder does not
/// assume that — a zero-point buffer decodes to `"()"` rather than erroring.
pub(crate) struct Polygon {
    points: Vec<Point>,
}

impl<'a> FromSql<'a> for Polygon {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!("expected at least 4 bytes for Polygon, got {}", raw.len()).into());
        }
        let num_points = i32::from_be_bytes(raw[..4].try_into().unwrap());
        if num_points < 0 {
            return Err(format!(
                "expected non-negative number of points for Polygon, got {}",
                num_points
            )
            .into());
        }
        let num_points = num_points as usize;
        if raw.len() < 4 + num_points * 16 {
            return Err(format!(
                "expected at least {} bytes for Polygon, got {}",
                4 + num_points * 16,
                raw.len()
            )
            .into());
        }
        let mut points = Vec::with_capacity(num_points);
        for chunk in raw[4..4 + num_points * 16].as_chunks::<16>().0 {
            points.push(Point::extract(chunk)?);
        }
        Ok(Self { points })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::POLYGON
    }
}

impl From<Polygon> for JsonValue {
    fn from(v: Polygon) -> Self {
        let mut s = String::with_capacity(2 + v.points.len() * 16);
        s.push('(');
        let mut first = true;
        for p in &v.points {
            if !first {
                s.push_str(", ");
            }
            first = false;
            s.push_str(&format!("({}, {})", p.x, p.y));
        }
        s.push(')');
        JsonValue::String(s)
    }
}

/// PATH: 1-byte closed/open flag (bit 0: 1 = closed, 0 = open), 4-byte point
/// count, then that many consecutive 16-byte points, formatted as
/// `"(...)"` when closed or `"[...]"` when open. Matches
/// `extract/advanced_types.rs::Path`.
pub(crate) struct Path {
    flag: u8,
    points: Vec<Point>,
}

impl<'a> FromSql<'a> for Path {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 5 {
            return Err(format!("expected at least 5 bytes for Path, got {}", raw.len()).into());
        }
        let flag = raw[0];
        let num_points = i32::from_be_bytes(raw[1..5].try_into().unwrap());
        if num_points < 0 {
            return Err(format!(
                "expected non-negative number of points for Path, got {}",
                num_points
            )
            .into());
        }
        let num_points = num_points as usize;
        if raw.len() < 5 + num_points * 16 {
            return Err(format!(
                "expected at least {} bytes for Path, got {}",
                5 + num_points * 16,
                raw.len()
            )
            .into());
        }
        let mut points = Vec::with_capacity(num_points);
        for chunk in raw[5..5 + num_points * 16].as_chunks::<16>().0 {
            points.push(Point::extract(chunk)?);
        }
        Ok(Self { flag, points })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::PATH
    }
}

impl From<Path> for JsonValue {
    fn from(v: Path) -> Self {
        let (opening, closing) = if v.flag & 0x01 == 1 {
            ('(', ')')
        } else {
            ('[', ']')
        };
        let mut s = String::with_capacity(2 + v.points.len() * 16);
        s.push(opening);
        let mut first = true;
        for p in &v.points {
            if !first {
                s.push_str(", ");
            }
            first = false;
            s.push_str(&format!("({}, {})", p.x, p.y));
        }
        s.push(closing);
        JsonValue::String(s)
    }
}

/// LINE: three 8-byte big-endian floats (Ax + By + C = 0 coefficients),
/// formatted as `"{A, B, C}"`. Matches `extract/advanced_types.rs::Line`.
pub(crate) struct Line {
    a: f64,
    b: f64,
    c: f64,
}

impl<'a> FromSql<'a> for Line {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 24 {
            return Err(format!("expected 24 bytes for Line, got {}", raw.len()).into());
        }
        Ok(Self {
            a: f64::from_sql(&Type::FLOAT8, &raw[..8])?,
            b: f64::from_sql(&Type::FLOAT8, &raw[8..16])?,
            c: f64::from_sql(&Type::FLOAT8, &raw[16..])?,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::LINE
    }
}

impl From<Line> for JsonValue {
    fn from(v: Line) -> Self {
        JsonValue::String(format!("{{{}, {}, {}}}", v.a, v.b, v.c))
    }
}

/// CIRCLE: a 16-byte center point + an 8-byte radius, formatted as
/// `"<(x, y), r>"`. Matches `extract/advanced_types.rs::Circle`.
pub(crate) struct Circle {
    center: Point,
    radius: f64,
}

impl<'a> FromSql<'a> for Circle {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 24 {
            return Err(format!("expected 24 bytes for Circle, got {}", raw.len()).into());
        }
        Ok(Self {
            center: Point::extract(&raw[..16])?,
            radius: f64::from_sql(&Type::FLOAT8, &raw[16..])?,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::CIRCLE
    }
}

impl From<Circle> for JsonValue {
    fn from(v: Circle) -> Self {
        JsonValue::String(format!("<({}, {}), {}>", v.center.x, v.center.y, v.radius))
    }
}

/// A wire format that's just the raw UTF-8 bytes of a value, no length
/// prefix or other framing. Matches the builtin driver's `utf8_wrapper!`
/// macro (`extract/advanced_types.rs`).
macro_rules! utf8_wrapper {
    ($name:ident, $pg_type:ident) => {
        pub(crate) struct $name(String);

        impl<'a> FromSql<'a> for $name {
            fn from_sql(
                _ty: &Type,
                raw: &[u8],
            ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
                Ok(Self(String::from_utf8(raw.to_vec())?))
            }

            fn accepts(ty: &Type) -> bool {
                *ty == Type::$pg_type
            }
        }

        impl From<$name> for JsonValue {
            fn from(v: $name) -> Self {
                JsonValue::String(v.0)
            }
        }
    };
}

utf8_wrapper!(Xml, XML);
utf8_wrapper!(RefCursor, REFCURSOR);
// ACLITEM is deliberately NOT implemented: PostgreSQL has no binary send
// function for it at all (confirmed live — the server itself rejects the
// query with "no binary output function available for type aclitem",
// SQLSTATE 42883, before any client-side decoding ever runs). Every
// tokio_postgres/deadpool-postgres query uses the binary protocol, so an
// ACLITEM/ACLITEM[] column can never reach either driver's decode layer —
// this matches the builtin's own FIXME comment in `advanced_types.rs`,
// which implements a struct for it anyway but notes it's unreachable.
utf8_wrapper!(PgNodeTree, PG_NODE_TREE);

/// JSONPATH: 1-byte version prefix, then the path's UTF-8 bytes. Matches
/// `extract/advanced_types.rs::JsonPath`. Without stripping the version
/// byte, the raw bytes still happen to decode as a `String` via
/// `tokio_postgres`'s built-in `FromSql` (JSONPATH is text-like), but with
/// the version byte prepended as a stray control character — a silent
/// corruption rather than a `null`, which is why this type needs an
/// explicit arm even though the generic string fallback "works" for it.
pub(crate) struct JsonPath {
    path: String,
}

impl<'a> FromSql<'a> for JsonPath {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.is_empty() {
            return Err("invalid JSON path".into());
        }
        let path = String::from_utf8(raw[1..].to_vec())?;
        Ok(Self { path })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSONPATH
    }
}

impl From<JsonPath> for JsonValue {
    fn from(v: JsonPath) -> Self {
        JsonValue::String(v.path)
    }
}

/// One lexeme entry within a TSVECTOR: a NUL-terminated text, then a
/// 2-byte position count, then that many 2-byte (weight: top 2 bits,
/// position: low 14 bits) entries. Matches
/// `extract/advanced_types.rs::Lexeme`.
struct Lexeme {
    text: String,
    positions_weights: Vec<(u16, char)>,
}

impl Lexeme {
    fn try_extract_from(buf: &mut &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let text = extract_nul_terminated_text(buf)?;

        if buf.len() < 2 {
            return Err("buf too short for position count".into());
        }
        let position_count = i16::from_be_bytes(buf[..2].try_into().unwrap());
        if position_count < 0 {
            return Err(format!(
                "expected non-negative position count, got: {}",
                position_count
            )
            .into());
        }
        if position_count == 0 {
            return Ok(Self {
                text,
                positions_weights: Vec::new(),
            });
        }
        *buf = &buf[2..];

        let position_count = position_count as usize;
        if buf.len() < position_count * 2 {
            return Err(format!(
                "buf too short for positions and weights: expected {} bytes, got {}",
                position_count * 2,
                buf.len()
            )
            .into());
        }

        let mut positions_weights = Vec::with_capacity(position_count);
        for _ in 0..position_count {
            let position_weight = u16::from_be_bytes(buf[..2].try_into().unwrap());
            let weight = match position_weight >> 14 {
                0 => 'D',
                1 => 'C',
                2 => 'B',
                3 => 'A',
                _ => unreachable!(),
            };
            let position = position_weight & 0x3FFF;
            *buf = &buf[2..];
            positions_weights.push((position, weight));
        }

        Ok(Self {
            text,
            positions_weights,
        })
    }
}

/// Read a NUL-terminated string from the front of `buf`, advancing `buf`
/// past the terminator. Shared by `Lexeme` and the TSQUERY operand parser
/// (both formats use this exact framing for lexeme text). Matches
/// `extract/advanced_types.rs::try_extract_lexeme_text`.
fn extract_nul_terminated_text(
    buf: &mut &[u8],
) -> Result<String, Box<dyn std::error::Error + Sync + Send>> {
    let nul_pos = buf
        .iter()
        .position(|b| *b == 0)
        .ok_or("lexeme string not terminated")?;
    let text = String::from_utf8(buf[..nul_pos].to_vec())?;
    *buf = &buf[nul_pos + 1..];
    Ok(text)
}

/// TSVECTOR: 4-byte lexeme count, then that many `Lexeme` entries.
/// Formatted as PostgreSQL's own `'lexeme':pos,pos ...` text form. Matches
/// `extract/advanced_types.rs::TsVector`.
pub(crate) struct TsVector {
    lexemes: Vec<Lexeme>,
}

impl<'a> FromSql<'a> for TsVector {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!(
                "raw buffer too short for TsVector: expected at least 4 bytes, got {}",
                raw.len()
            )
            .into());
        }
        let count = i32::from_be_bytes(raw[..4].try_into().unwrap());
        if count == 0 {
            return Ok(Self {
                lexemes: Vec::new(),
            });
        }
        let mut buf = &raw[4..];
        let mut lexemes = Vec::with_capacity(count as usize);
        for _ in 0..count {
            lexemes.push(Lexeme::try_extract_from(&mut buf)?);
        }
        Ok(Self { lexemes })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TS_VECTOR
    }
}

impl From<TsVector> for JsonValue {
    fn from(v: TsVector) -> Self {
        let mut ss = Vec::with_capacity(v.lexemes.len());
        for lexeme in v.lexemes {
            let mut s = format!("'{}':", lexeme.text);
            let mut positions_weights = lexeme.positions_weights.into_iter();
            if let Some((position, weight)) = positions_weights.next() {
                s.push_str(&position.to_string());
                if weight != 'D' {
                    s.push(weight);
                }
            }
            for (position, weight) in positions_weights {
                s.push(',');
                s.push_str(&position.to_string());
                if weight != 'D' {
                    s.push(weight);
                }
            }
            ss.push(s);
        }
        JsonValue::String(ss.join(" "))
    }
}

/// TSQUERY: a 4-byte length prefix (ignored — the recursive tree below is
/// self-delimiting), then a binary tree of operand/operator nodes.
/// Genuinely complex enough that it's decoded straight to its text
/// representation rather than an intermediate structure. Matches
/// `extract/advanced_types.rs::TsQuery` + `try_extract_ts_query`.
pub(crate) struct TsQuery {
    query: String,
}

impl<'a> FromSql<'a> for TsQuery {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!(
                "error extracting TsQuery: expected at least 4 bytes, got {}",
                raw.len()
            )
            .into());
        }
        let mut buf = &raw[4..];
        let query = extract_ts_query_node(&mut buf, 4)
            .map_err(|e| -> Box<dyn std::error::Error + Sync + Send> { e.into() })?;
        Ok(Self { query })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TSQUERY
    }
}

impl From<TsQuery> for JsonValue {
    fn from(v: TsQuery) -> Self {
        JsonValue::String(v.query)
    }
}

/// Recursively decode one TSQUERY tree node: `buf[0] == 1` is an operand
/// (lexeme + weight + prefix flag), `buf[0] == 2` is an operator (NOT/AND/
/// OR/phrase-distance) with left/right subtrees. `pre_lvl` is the parent
/// operator's precedence level, used to decide whether this subtree needs
/// parenthesizing when rendered — matches PostgreSQL's own `tsquery`
/// output rules. Matches `extract/advanced_types.rs::try_extract_ts_query`.
fn extract_ts_query_node(buf: &mut &[u8], pre_lvl: u8) -> Result<String, String> {
    if buf.is_empty() {
        return Err("fail to extract ts_query: buffer is empty".into());
    }

    match buf[0] {
        1 => {
            if buf.len() < 3 {
                return Err("fail to extract ts_query operand: buffer is too short".into());
            }
            let weight = match buf[1] {
                0 => None,
                1 => Some('D'),
                2 => Some('C'),
                4 => Some('B'),
                8 => Some('A'),
                _ => {
                    return Err(
                        "fail to extract ts_query operand weight: invalid weight value".into(),
                    )
                }
            };
            let prefixed = buf[2] == 1;
            *buf = &buf[3..];

            let lexeme = extract_nul_terminated_text(buf).map_err(|e| e.to_string())?;

            let mut s = format!("'{}'", lexeme);
            if prefixed {
                s.push_str(":*");
            }
            if let Some(weight) = weight {
                if prefixed {
                    s.push(weight);
                } else {
                    s.push(':');
                    s.push(weight);
                }
            }
            Ok(s)
        }
        2 => {
            let operator = *buf
                .get(1)
                .ok_or("fail to extract ts_query operator: buffer is too short")?;
            *buf = &buf[2..];

            let (cur_lvl, operator): (u8, String) = match operator {
                1 => {
                    let operand = extract_ts_query_node(buf, 1)?;
                    return Ok(format!("!{}", operand));
                }
                2 => (3, "&".into()),
                3 => (4, "|".into()),
                4 => {
                    if buf.len() < 2 {
                        return Err(
                            "fail to extract ts_query phrase operator distance: buffer is too short"
                                .into(),
                        );
                    }
                    let distance = i16::from_be_bytes(buf[..2].try_into().unwrap());
                    *buf = &buf[2..];
                    if distance == 1 {
                        (2, "<->".into())
                    } else {
                        (2, format!("<{}>", distance))
                    }
                }
                _ => {
                    return Err(format!(
                        "fail to extract ts_query operator: invalid operator expected 1, 2, 3, or 4, got: {}",
                        operator
                    ));
                }
            };

            let right_operand = extract_ts_query_node(buf, cur_lvl)?;
            let left_operand = extract_ts_query_node(buf, cur_lvl)?;

            if pre_lvl < cur_lvl {
                Ok(format!("({} {} {})", left_operand, operator, right_operand))
            } else {
                Ok(format!("{} {} {}", left_operand, operator, right_operand))
            }
        }
        other => Err(format!(
            "fail to extract ts_query: expected 1 or 2 got: {}",
            other
        )),
    }
}

/// GTSVECTOR (a signature-compressed index-internal representation of
/// TSVECTOR, distinct from TS_VECTOR itself): a 4-byte header + 1-byte
/// signature flag, rendered as a blob string since it has no meaningful
/// text form. Matches `extract/advanced_types.rs::GtsVector`.
pub(crate) struct GtsVector {
    header: [u8; 4],
    signature: u8,
}

impl<'a> FromSql<'a> for GtsVector {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 5 {
            return Err(format!(
                "fail to extract gts_vector: expected at least 5 bytes, got {}",
                raw.len()
            )
            .into());
        }
        Ok(Self {
            header: [raw[0], raw[1], raw[2], raw[3]],
            signature: raw[4],
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::GTS_VECTOR
    }
}

impl From<GtsVector> for JsonValue {
    fn from(v: GtsVector) -> Self {
        let bytes = [
            v.header[0],
            v.header[1],
            v.header[2],
            v.header[3],
            v.signature,
        ];
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
        JsonValue::String(format!("BLOB:{}:application/octet-stream:{}", 5, b64))
    }
}

/// PG_LSN: two 4-byte big-endian halves of a log sequence number,
/// formatted as uppercase-hex `"UPPER/LOWER"`. Matches
/// `extract/advanced_types.rs::PgLsn`.
pub(crate) struct PgLsn {
    upper: u32,
    lower: u32,
}

impl<'a> FromSql<'a> for PgLsn {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() != 8 {
            return Err(
                format!("fail to extract PgLsn: expected 8 bytes, got {}", raw.len()).into(),
            );
        }
        Ok(Self {
            upper: u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
            lower: u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::PG_LSN
    }
}

impl From<PgLsn> for JsonValue {
    fn from(v: PgLsn) -> Self {
        JsonValue::String(format!("{:X}/{:X}", v.upper, v.lower))
    }
}

/// TXID_SNAPSHOT / PG_SNAPSHOT (both share this wire layout): 4-byte
/// active-xid count, 8-byte xmin, 8-byte xmax, then that many 8-byte
/// active xids. Formatted as `"xmin:xmax:active,active,..."`. Matches
/// `extract/advanced_types.rs::TxidSnapshotOrPgSnapshot`.
pub(crate) struct TxidSnapshotOrPgSnapshot {
    xmin: i64,
    xmax: i64,
    active_xids: Vec<i64>,
}

impl<'a> FromSql<'a> for TxidSnapshotOrPgSnapshot {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 20 {
            return Err(format!(
                "fail to extract TxidSnapshotOrPgSnapshot: expected at least 20 bytes, got {}",
                raw.len()
            )
            .into());
        }
        let count = i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        if count < 0 {
            return Err(format!(
                "fail to extract TxidSnapshot/PgSnapshot: count is negative: {}",
                count
            )
            .into());
        }
        let xmin = i64::from_be_bytes(raw[4..12].try_into().unwrap());
        let xmax = i64::from_be_bytes(raw[12..20].try_into().unwrap());
        let count = count as usize;
        if count == 0 {
            return Ok(Self {
                xmin,
                xmax,
                active_xids: Vec::new(),
            });
        }
        let chunks = raw[20..].as_chunks::<8>().0;
        if chunks.len() < count {
            return Err(format!(
                "fail to extract TxidSnapshot/PgSnapshot: expected {} 8-byte chunks, got {}",
                count,
                chunks.len()
            )
            .into());
        }
        let active_xids = chunks[..count]
            .iter()
            .map(|chunk| i64::from_be_bytes(*chunk))
            .collect();
        Ok(Self {
            xmin,
            xmax,
            active_xids,
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TXID_SNAPSHOT || *ty == Type::PG_SNAPSHOT
    }
}

impl From<TxidSnapshotOrPgSnapshot> for JsonValue {
    fn from(v: TxidSnapshotOrPgSnapshot) -> Self {
        JsonValue::String(format!(
            "{}:{}:{}",
            v.xmin,
            v.xmax,
            v.active_xids
                .into_iter()
                .map(|xid| xid.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ))
    }
}

/// A wire format that's just an opaque byte blob with no meaningful text
/// representation — encoded via the same truncated-preview `encode_blob`
/// this plugin's `Type::BYTEA` arm uses (see `crate::utils::blob`).
/// Matches the builtin's `binary_wrapper!` macro (`extract/advanced_types.rs`),
/// which calls the builtin's own `encode_blob` for the same reason: these
/// are internal planner-statistics types too rarely queried directly to be
/// worth a real text representation, but a large one should still be capped
/// like any other BYTEA read.
macro_rules! binary_blob_wrapper {
    ($name:ident, $pg_type:ident) => {
        pub(crate) struct $name(Vec<u8>);

        impl<'a> FromSql<'a> for $name {
            fn from_sql(
                _ty: &Type,
                raw: &[u8],
            ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
                Ok(Self(raw.to_vec()))
            }

            fn accepts(ty: &Type) -> bool {
                *ty == Type::$pg_type
            }
        }

        impl From<$name> for JsonValue {
            fn from(v: $name) -> Self {
                JsonValue::String(crate::utils::blob::encode_blob(&v.0))
            }
        }
    };
}

binary_blob_wrapper!(PgMcvList, PG_MCV_LIST);
binary_blob_wrapper!(PgDependencies, PG_DEPENDENCIES);
binary_blob_wrapper!(PgNdistinct, PG_NDISTINCT);
binary_blob_wrapper!(PgBrinBloomSummary, PG_BRIN_BLOOM_SUMMARY);
binary_blob_wrapper!(PgBrinMinmaxMultiSummary, PG_BRIN_MINMAX_MULTI_SUMMARY);

// pgvector extension types (`vector`, `halfvec`, `sparsevec`). These are
// extension-defined base types with dynamic OIDs — not available as
// `Type::*` constants — so `accepts` matches on the type name instead,
// same as `hstore`. Rendered as pgvector's own canonical text form, since
// pgvector accepts that same text form back on input. Matches
// `extract/advanced_types.rs`'s pgvector section.

/// Format an `f32` the way pgvector's text output does: shortest
/// round-trippable decimal (e.g. `1.0` -> `"1"`, `1.5` -> `"1.5"`). Rust's
/// default `f32` formatter already produces the shortest round-trip
/// representation.
fn format_vector_float(value: f32) -> String {
    value.to_string()
}

/// pgvector `vector`: `int16 dim`, `int16 unused`, then `dim` big-endian
/// `float4` values.
pub(crate) struct PgVector(Vec<f32>);

impl<'a> FromSql<'a> for PgVector {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!("expected at least 4 bytes for vector, got {}", raw.len()).into());
        }
        let dim = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        let expected = 4 + dim * 4;
        if raw.len() < expected {
            return Err(format!(
                "vector of dim {dim} expects {expected} bytes, got {}",
                raw.len()
            )
            .into());
        }
        let mut values = Vec::with_capacity(dim);
        for i in 0..dim {
            let off = 4 + i * 4;
            values.push(f32::from_be_bytes([
                raw[off],
                raw[off + 1],
                raw[off + 2],
                raw[off + 3],
            ]));
        }
        Ok(Self(values))
    }

    fn accepts(ty: &Type) -> bool {
        ty.name() == "vector"
    }
}

impl From<PgVector> for JsonValue {
    fn from(v: PgVector) -> Self {
        let body =
            v.0.iter()
                .map(|f| format_vector_float(*f))
                .collect::<Vec<_>>()
                .join(",");
        JsonValue::String(format!("[{body}]"))
    }
}

/// Decode an IEEE 754 half-precision (`binary16`) value into `f32`.
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = if (bits >> 15) & 1 == 1 {
        -1.0f32
    } else {
        1.0f32
    };
    let exp = (bits >> 10) & 0x1f;
    let mant = bits & 0x3ff;
    match exp {
        0 => sign * (mant as f32) * 2f32.powi(-24), // zero / subnormal
        0x1f if mant == 0 => sign * f32::INFINITY,
        0x1f => f32::NAN,
        _ => sign * (1.0 + (mant as f32) / 1024.0) * 2f32.powi(exp as i32 - 15),
    }
}

/// pgvector `halfvec`: `int16 dim`, `int16 unused`, then `dim` big-endian
/// `float2` (half-precision) values.
pub(crate) struct PgHalfVector(Vec<f32>);

impl<'a> FromSql<'a> for PgHalfVector {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err(format!("expected at least 4 bytes for halfvec, got {}", raw.len()).into());
        }
        let dim = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        let expected = 4 + dim * 2;
        if raw.len() < expected {
            return Err(format!(
                "halfvec of dim {dim} expects {expected} bytes, got {}",
                raw.len()
            )
            .into());
        }
        let mut values = Vec::with_capacity(dim);
        for i in 0..dim {
            let off = 4 + i * 2;
            values.push(f16_bits_to_f32(u16::from_be_bytes([
                raw[off],
                raw[off + 1],
            ])));
        }
        Ok(Self(values))
    }

    fn accepts(ty: &Type) -> bool {
        ty.name() == "halfvec"
    }
}

impl From<PgHalfVector> for JsonValue {
    fn from(v: PgHalfVector) -> Self {
        let body =
            v.0.iter()
                .map(|f| format_vector_float(*f))
                .collect::<Vec<_>>()
                .join(",");
        JsonValue::String(format!("[{body}]"))
    }
}

/// pgvector `sparsevec`: `int32 dim`, `int32 nnz`, `int32 unused`, then
/// `nnz` big-endian `int32` indices (0-based on the wire), then `nnz`
/// big-endian `float4` values. Text form is `{i1:v1,i2:v2}/dim` with
/// 1-based indices — the wire's 0-based indices get `+1`'d when rendered.
pub(crate) struct PgSparseVector {
    dim: i32,
    entries: Vec<(i32, f32)>,
}

impl<'a> FromSql<'a> for PgSparseVector {
    fn from_sql(_ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 12 {
            return Err(format!(
                "expected at least 12 bytes for sparsevec, got {}",
                raw.len()
            )
            .into());
        }
        let dim = i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let nnz = i32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        // raw[8..12] is the unused/reserved header field.
        let expected = 12 + nnz * 4 + nnz * 4;
        if raw.len() < expected {
            return Err(format!(
                "sparsevec with {nnz} entries expects {expected} bytes, got {}",
                raw.len()
            )
            .into());
        }
        let mut entries = Vec::with_capacity(nnz);
        let values_off = 12 + nnz * 4;
        for i in 0..nnz {
            let idx_off = 12 + i * 4;
            let index = i32::from_be_bytes([
                raw[idx_off],
                raw[idx_off + 1],
                raw[idx_off + 2],
                raw[idx_off + 3],
            ]);
            let val_off = values_off + i * 4;
            let value = f32::from_be_bytes([
                raw[val_off],
                raw[val_off + 1],
                raw[val_off + 2],
                raw[val_off + 3],
            ]);
            entries.push((index, value));
        }
        Ok(Self { dim, entries })
    }

    fn accepts(ty: &Type) -> bool {
        ty.name() == "sparsevec"
    }
}

impl From<PgSparseVector> for JsonValue {
    fn from(v: PgSparseVector) -> Self {
        let body = v
            .entries
            .iter()
            // pgvector prints indices 1-based; the wire format stores them 0-based.
            .map(|(idx, val)| format!("{}:{}", idx + 1, format_vector_float(*val)))
            .collect::<Vec<_>>()
            .join(",");
        JsonValue::String(format!("{{{body}}}/{}", v.dim))
    }
}
