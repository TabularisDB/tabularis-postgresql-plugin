//! PostgreSQL-dialect role and privilege management:
//! `get_db_privilege_catalog`, `get_db_users`, `get_db_user_grants`,
//! `get_db_user_privileges`, `create_db_user`, `drop_db_user`,
//! `set_db_user_password`, and `apply_db_user_privileges`.
//!
//! Pure SQL builders and ACL formatting/parsing helpers live alongside the
//! async RPC handlers so they stay unit-testable without a live database.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::client;
use crate::models::{
    inner_params, ConnectionParams, DbPrivilegeCatalog, DbUserGrantSet, DbUserInfo,
};
use crate::rpc::{error_response, ok_response};
use crate::utils::identifiers::{qualified, quote_identifier};

/// Role-level attributes managed via `ALTER ROLE ... WITH ...` at the global scope.
pub(crate) const ROLE_ATTRIBUTES: &[&str] = &[
    "LOGIN",
    "SUPERUSER",
    "CREATEDB",
    "CREATEROLE",
    "INHERIT",
    "REPLICATION",
    "BYPASSRLS",
];

/// Privileges valid at the database scope (`ON DATABASE "db"`).
pub(crate) const DATABASE_PRIVILEGES: &[&str] = &[
    "ALL PRIVILEGES",
    "CONNECT",
    "CREATE",
    "TEMPORARY",
    "GRANT OPTION",
];

/// Privileges valid at the schema scope (`ON SCHEMA "schema"`).
pub(crate) const SCHEMA_PRIVILEGES: &[&str] =
    &["ALL PRIVILEGES", "USAGE", "CREATE", "GRANT OPTION"];

/// Privileges valid at the table/relation scope (`ON TABLE "schema"."table"`).
pub(crate) const TABLE_PRIVILEGES: &[&str] = &[
    "ALL PRIVILEGES",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
    "GRANT OPTION",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Global,
    Database,
    Schema,
    Table,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectAclEntry {
    pub(crate) database: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) table: Option<String>,
    pub(crate) privilege: String,
    pub(crate) is_grantable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleFlags {
    pub(crate) can_login: bool,
    pub(crate) is_superuser: bool,
    pub(crate) can_create_db: bool,
    pub(crate) can_create_role: bool,
    pub(crate) inherit: bool,
    pub(crate) replication: bool,
    pub(crate) bypass_rls: bool,
}

impl RoleFlags {
    pub(crate) fn to_privileges(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.can_login {
            out.push("LOGIN".to_string());
        }
        if self.is_superuser {
            out.push("SUPERUSER".to_string());
        }
        if self.can_create_db {
            out.push("CREATEDB".to_string());
        }
        if self.can_create_role {
            out.push("CREATEROLE".to_string());
        }
        if self.inherit {
            out.push("INHERIT".to_string());
        }
        if self.replication {
            out.push("REPLICATION".to_string());
        }
        if self.bypass_rls {
            out.push("BYPASSRLS".to_string());
        }
        out
    }
}

/// Returns the privilege catalog sent to the frontend privilege editor.
/// Single source of truth with [`canonical_privilege`].
pub(crate) fn privilege_catalog() -> DbPrivilegeCatalog {
    let to_vec = |slice: &[&str]| slice.iter().map(|s| (*s).to_string()).collect();
    DbPrivilegeCatalog {
        database: to_vec(DATABASE_PRIVILEGES),
        global: to_vec(ROLE_ATTRIBUTES),
        table: to_vec(TABLE_PRIVILEGES),
        schema: to_vec(SCHEMA_PRIVILEGES),
        supports_host: false,
    }
}

fn check_writable(conn_params: &ConnectionParams) -> Result<(), String> {
    if conn_params.read_only {
        return Err("Connection is read-only".to_string());
    }
    Ok(())
}

fn validate_non_empty(value: &str, label: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if value.contains('\0') {
        return Err(format!("{label} cannot contain NUL bytes"));
    }
    Ok(())
}

fn validate_password(password: &str) -> Result<(), String> {
    if password.contains('\0') {
        return Err("Password cannot contain NUL bytes".to_string());
    }
    Ok(())
}

/// Escapes a PostgreSQL single-quoted string literal so it is parsed safely
/// regardless of `standard_conforming_strings`: uses `E'...'` when backslashes
/// or control characters appear, and `'...'` otherwise.
pub(crate) fn pg_string_literal(s: &str) -> String {
    if s.contains('\\') || s.chars().any(char::is_control) {
        let mut out = String::with_capacity(s.len() + 4);
        out.push_str("E'");
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("''"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// Validates one privilege keyword against the allow-list for `scope` and
/// returns its canonical uppercase form. Rejecting unknown keywords keeps
/// arbitrary SQL out of GRANT/REVOKE/ALTER ROLE statements.
pub(crate) fn canonical_privilege(privilege: &str, scope: Scope) -> Result<String, String> {
    let mut canon = privilege.trim().to_uppercase();
    if scope == Scope::Database && canon == "TEMP" {
        canon = "TEMPORARY".to_string();
    }
    let allowed = match scope {
        Scope::Global => ROLE_ATTRIBUTES.contains(&canon.as_str()),
        Scope::Database => DATABASE_PRIVILEGES.contains(&canon.as_str()),
        Scope::Schema => SCHEMA_PRIVILEGES.contains(&canon.as_str()),
        Scope::Table => TABLE_PRIVILEGES.contains(&canon.as_str()),
    };
    if allowed {
        Ok(canon)
    } else {
        Err(format!("Unsupported privilege for scope: {privilege}"))
    }
}

pub(crate) fn create_role_sql(
    user: &str,
    password: &str,
    login: Option<bool>,
) -> Result<String, String> {
    validate_non_empty(user, "Role name")?;
    validate_password(password)?;
    let role = quote_identifier(user);
    let login_kw = if login.unwrap_or(true) {
        "LOGIN"
    } else {
        "NOLOGIN"
    };
    if password.is_empty() {
        Ok(format!("CREATE ROLE {role} {login_kw}"))
    } else {
        Ok(format!(
            "CREATE ROLE {role} {login_kw} PASSWORD {}",
            pg_string_literal(password)
        ))
    }
}

pub(crate) fn drop_role_sql(user: &str) -> Result<String, String> {
    validate_non_empty(user, "Role name")?;
    Ok(format!("DROP ROLE {}", quote_identifier(user)))
}

/// Builds `ALTER ROLE ... WITH PASSWORD ...`.
///
/// An empty `password` clears the role's stored password (`WITH PASSWORD NULL`).
pub(crate) fn set_role_password_sql(user: &str, password: &str) -> Result<String, String> {
    validate_non_empty(user, "Role name")?;
    validate_password(password)?;
    let role = quote_identifier(user);
    if password.is_empty() {
        Ok(format!("ALTER ROLE {role} WITH PASSWORD NULL"))
    } else {
        Ok(format!(
            "ALTER ROLE {role} WITH PASSWORD {}",
            pg_string_literal(password)
        ))
    }
}

fn resolve_target(
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<(Option<String>, Scope), String> {
    let db = database.map(str::trim).filter(|s| !s.is_empty());
    let sch = schema.map(str::trim).filter(|s| !s.is_empty());
    let tbl = table.map(str::trim).filter(|s| !s.is_empty());

    match (db, sch, tbl) {
        (None, None, None) => Ok((None, Scope::Global)),
        (Some(d), None, None) => {
            validate_non_empty(d, "Database name")?;
            Ok((
                Some(format!("DATABASE {}", quote_identifier(d))),
                Scope::Database,
            ))
        }
        (Some(_), Some(_), _) => Err("Cannot specify both database and schema scopes".to_string()),
        (None, Some(s), None) => {
            validate_non_empty(s, "Schema name")?;
            Ok((
                Some(format!("SCHEMA {}", quote_identifier(s))),
                Scope::Schema,
            ))
        }
        (None, Some(s), Some(t)) => {
            validate_non_empty(s, "Schema name")?;
            validate_non_empty(t, "Table name")?;
            Ok((Some(format!("TABLE {}", qualified(s, t))), Scope::Table))
        }
        (Some(_), None, Some(_)) => Err("A table scope requires a schema".to_string()),
        (None, None, Some(_)) => Err("A table scope requires a schema".to_string()),
    }
}

fn negated_role_attribute(attr: &str) -> Result<&'static str, String> {
    match attr {
        "LOGIN" => Ok("NOLOGIN"),
        "SUPERUSER" => Ok("NOSUPERUSER"),
        "CREATEDB" => Ok("NOCREATEDB"),
        "CREATEROLE" => Ok("NOCREATEROLE"),
        "INHERIT" => Ok("NOINHERIT"),
        "REPLICATION" => Ok("NOREPLICATION"),
        "BYPASSRLS" => Ok("NOBYPASSRLS"),
        other => Err(format!("Unsupported role attribute: {other}")),
    }
}

/// Builds the SQL statements for granting or revoking `privileges` on the
/// selected PostgreSQL scope:
/// - Global (`database/schema/table == None`): `ALTER ROLE "role" WITH ...`
/// - Database (`database = Some(db)`): `GRANT/REVOKE ... ON DATABASE "db"`
/// - Schema (`schema = Some(s)`): `GRANT/REVOKE ... ON SCHEMA "s"`
/// - Table (`schema = Some(s), table = Some(t)`): `GRANT/REVOKE ... ON TABLE "s"."t"`
pub(crate) fn apply_privileges_sqls(
    user: &str,
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    privileges: &[String],
    grant: bool,
) -> Result<Vec<String>, String> {
    validate_non_empty(user, "Role name")?;
    if privileges.is_empty() {
        return Err("No privileges selected".to_string());
    }
    let role = quote_identifier(user);
    let (target, scope) = resolve_target(database, schema, table)?;

    if scope == Scope::Global {
        let mut attrs = Vec::with_capacity(privileges.len());
        for p in privileges {
            let canon = canonical_privilege(p, Scope::Global)?;
            let kw = if grant {
                canon
            } else {
                negated_role_attribute(&canon)?.to_string()
            };
            if !attrs.contains(&kw) {
                attrs.push(kw);
            }
        }
        return Ok(vec![format!("ALTER ROLE {role} WITH {}", attrs.join(" "))]);
    }

    let target = target.expect("non-global scope always has an ON target");
    let mut list = Vec::with_capacity(privileges.len());
    let mut has_grant_option = false;
    for p in privileges {
        let canon = canonical_privilege(p, scope)?;
        if canon == "GRANT OPTION" {
            has_grant_option = true;
        } else if !list.contains(&canon) {
            list.push(canon);
        }
    }
    // PostgreSQL's GRANT/REVOKE syntax forbids combining `ALL [PRIVILEGES]`
    // with other privilege keywords; `ALL PRIVILEGES` already subsumes them.
    if list.iter().any(|p| p == "ALL PRIVILEGES") {
        list.retain(|p| p == "ALL PRIVILEGES");
    }

    if grant {
        if list.is_empty() {
            return Err("Select at least one privilege alongside GRANT OPTION".to_string());
        }
        let suffix = if has_grant_option {
            " WITH GRANT OPTION"
        } else {
            ""
        };
        Ok(vec![format!(
            "GRANT {} ON {target} TO {role}{suffix}",
            list.join(", ")
        )])
    } else {
        let mut stmts = Vec::new();
        if has_grant_option {
            stmts.push(format!(
                "REVOKE GRANT OPTION FOR ALL PRIVILEGES ON {target} FROM {role}"
            ));
        }
        if !list.is_empty() {
            stmts.push(format!(
                "REVOKE {} ON {target} FROM {role}",
                list.join(", ")
            ));
        }
        Ok(stmts)
    }
}

pub(crate) fn format_raw_role_attributes(role_name: &str, flags: &RoleFlags) -> String {
    let attrs = [
        if flags.can_login { "LOGIN" } else { "NOLOGIN" },
        if flags.is_superuser {
            "SUPERUSER"
        } else {
            "NOSUPERUSER"
        },
        if flags.can_create_db {
            "CREATEDB"
        } else {
            "NOCREATEDB"
        },
        if flags.can_create_role {
            "CREATEROLE"
        } else {
            "NOCREATEROLE"
        },
        if flags.inherit {
            "INHERIT"
        } else {
            "NOINHERIT"
        },
        if flags.replication {
            "REPLICATION"
        } else {
            "NOREPLICATION"
        },
        if flags.bypass_rls {
            "BYPASSRLS"
        } else {
            "NOBYPASSRLS"
        },
    ];
    format!(
        "ALTER ROLE {} WITH {}",
        quote_identifier(role_name),
        attrs.join(" ")
    )
}

pub(crate) fn format_raw_role_membership(
    parent_role: &str,
    member_role: &str,
    admin_option: bool,
) -> String {
    let suffix = if admin_option {
        " WITH ADMIN OPTION"
    } else {
        ""
    };
    format!(
        "GRANT {} TO {}{}",
        quote_identifier(parent_role),
        quote_identifier(member_role),
        suffix
    )
}

pub(crate) fn format_raw_object_grant(
    role_name: &str,
    target_sql: &str,
    privileges: &[String],
    with_grant_option: bool,
) -> String {
    let suffix = if with_grant_option {
        " WITH GRANT OPTION"
    } else {
        ""
    };
    format!(
        "GRANT {} ON {target_sql} TO {}{suffix}",
        privileges.join(", "),
        quote_identifier(role_name)
    )
}

pub(crate) fn format_raw_column_grant(
    role_name: &str,
    schema: &str,
    table: &str,
    privilege: &str,
    columns: &[String],
    with_grant_option: bool,
) -> String {
    let cols: Vec<String> = columns.iter().map(|c| quote_identifier(c)).collect();
    let suffix = if with_grant_option {
        " WITH GRANT OPTION"
    } else {
        ""
    };
    format!(
        "GRANT {privilege} ({}) ON TABLE {} TO {}{suffix}",
        cols.join(", "),
        qualified(schema, table),
        quote_identifier(role_name)
    )
}

pub(crate) fn format_raw_default_acl(
    owner_role: &str,
    schema: Option<&str>,
    obj_type_code: &str,
    privileges: &[String],
    grantee_role: &str,
    with_grant_option: bool,
) -> String {
    let obj_kw = match obj_type_code {
        "r" => "TABLES",
        "S" => "SEQUENCES",
        "f" => "FUNCTIONS",
        "T" => "TYPES",
        "n" => "SCHEMAS",
        other => other,
    };
    let in_schema = match schema {
        Some(s) if !s.is_empty() => format!(" IN SCHEMA {}", quote_identifier(s)),
        _ => String::new(),
    };
    let suffix = if with_grant_option {
        " WITH GRANT OPTION"
    } else {
        ""
    };
    format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {}{in_schema} GRANT {} ON {obj_kw} TO {}{suffix}",
        quote_identifier(owner_role),
        privileges.join(", "),
        quote_identifier(grantee_role)
    )
}

/// Converts raw role flags + object ACL rows into structured `DbUserGrantSet`
/// entries for the checkbox editor.
pub(crate) fn build_grant_sets(
    flags: Option<&RoleFlags>,
    entries: &[ObjectAclEntry],
) -> Vec<DbUserGrantSet> {
    let mut sets = Vec::new();
    if let Some(f) = flags {
        sets.push(DbUserGrantSet {
            database: None,
            schema: None,
            table: None,
            privileges: f.to_privileges(),
        });
    }

    type ScopeKey = (Option<String>, Option<String>, Option<String>);
    let mut grouped: BTreeMap<ScopeKey, Vec<String>> = BTreeMap::new();
    for entry in entries {
        let scope = match (&entry.database, &entry.schema, &entry.table) {
            (Some(_), None, None) => Scope::Database,
            (None, Some(_), None) => Scope::Schema,
            (None, Some(_), Some(_)) => Scope::Table,
            _ => continue,
        };
        let Ok(canon) = canonical_privilege(&entry.privilege, scope) else {
            continue;
        };
        let privs = grouped
            .entry((
                entry.database.clone(),
                entry.schema.clone(),
                entry.table.clone(),
            ))
            .or_default();
        if !privs.contains(&canon) {
            privs.push(canon);
        }
        if entry.is_grantable && !privs.contains(&"GRANT OPTION".to_string()) {
            privs.push("GRANT OPTION".to_string());
        }
    }

    for ((database, schema, table), privileges) in grouped {
        if !privileges.is_empty() {
            sets.push(DbUserGrantSet {
                database,
                schema,
                table,
                privileges,
            });
        }
    }
    sets
}

// ---------- RPC handlers ----------

pub async fn get_db_privilege_catalog(id: Value, _params: &Value) -> Value {
    ok_response(id, json!(privilege_catalog()))
}

pub async fn get_db_users(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    match exec_get_db_users(&conn_params).await {
        Ok(users) => ok_response(id, json!(users)),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn get_db_user_grants(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    match exec_get_db_user_grants(&conn_params, user).await {
        Ok(lines) => ok_response(id, json!(lines)),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn get_db_user_privileges(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    match exec_get_db_user_privileges(&conn_params, user).await {
        Ok(sets) => ok_response(id, json!(sets)),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn create_db_user(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    let password = params.get("password").and_then(Value::as_str).unwrap_or("");
    let login = params.get("login").and_then(Value::as_bool);
    match exec_create_db_user(&conn_params, user, password, login).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn drop_db_user(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    match exec_drop_db_user(&conn_params, user).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

/// Sets or clears a role's password; an empty `password` clears the stored
/// password (`ALTER ROLE ... WITH PASSWORD NULL`).
pub async fn set_db_user_password(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    let password = params.get("password").and_then(Value::as_str).unwrap_or("");
    match exec_set_db_user_password(&conn_params, user, password).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn apply_db_user_privileges(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let user = params.get("user").and_then(Value::as_str).unwrap_or("");
    let database = params.get("database").and_then(Value::as_str);
    let schema = params.get("schema").and_then(Value::as_str);
    let table = params.get("table").and_then(Value::as_str);
    let privileges: Vec<String> = params
        .get("privileges")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let grant = params.get("grant").and_then(Value::as_bool).unwrap_or(true);
    match exec_apply_db_user_privileges(
        &conn_params,
        user,
        database,
        schema,
        table,
        &privileges,
        grant,
    )
    .await
    {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

// ---------- Live database executors ----------

async fn exec_get_db_users(conn_params: &ConnectionParams) -> Result<Vec<DbUserInfo>, String> {
    let sql = r#"
        SELECT rolname, rolcanlogin, rolsuper
        FROM pg_roles
        WHERE rolname !~ '^pg_'
        ORDER BY rolname
    "#;
    match client::query_rows(conn_params, sql, &[]).await {
        Ok(rows) => Ok(rows
            .iter()
            .map(|r| {
                let can_login: bool = r.try_get("rolcanlogin").unwrap_or(false);
                let is_super: bool = r.try_get("rolsuper").unwrap_or(false);
                let name: String = r.try_get("rolname").unwrap_or_default();
                DbUserInfo {
                    user: name,
                    host: String::new(),
                    locked: !can_login,
                    can_login: Some(can_login),
                    is_superuser: Some(is_super),
                }
            })
            .collect()),
        Err(err)
            if err.contains("42501") || err.to_ascii_lowercase().contains("permission denied") =>
        {
            // Unprivileged/restricted catalog fallback: expose only the connected role.
            let rows = client::query_rows(conn_params, "SELECT current_user::text AS rolname", &[])
                .await?;
            let name = rows
                .first()
                .and_then(|r| r.try_get::<_, String>("rolname").ok())
                .unwrap_or_default();
            Ok(vec![DbUserInfo {
                user: name,
                host: String::new(),
                locked: false,
                can_login: Some(true),
                is_superuser: None,
            }])
        }
        Err(err) => Err(err),
    }
}

async fn fetch_role_flags(conn_params: &ConnectionParams, user: &str) -> Result<RoleFlags, String> {
    let sql = r#"
        SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolinherit, rolreplication, rolbypassrls
        FROM pg_roles
        WHERE rolname = $1
    "#;
    let rows = client::query_rows(conn_params, sql, &[&user]).await?;
    let Some(r) = rows.first() else {
        return Err(format!("Role \"{user}\" does not exist"));
    };
    Ok(RoleFlags {
        can_login: r.try_get("rolcanlogin").unwrap_or(false),
        is_superuser: r.try_get("rolsuper").unwrap_or(false),
        can_create_db: r.try_get("rolcreatedb").unwrap_or(false),
        can_create_role: r.try_get("rolcreaterole").unwrap_or(false),
        inherit: r.try_get("rolinherit").unwrap_or(false),
        replication: r.try_get("rolreplication").unwrap_or(false),
        bypass_rls: r.try_get("rolbypassrls").unwrap_or(false),
    })
}

async fn fetch_object_acls(
    conn_params: &ConnectionParams,
    user: &str,
) -> Result<Vec<ObjectAclEntry>, String> {
    let mut entries = Vec::new();

    // Database grants
    let db_sql = r#"
        SELECT d.datname::text AS db_name, acl.privilege_type::text AS priv, acl.is_grantable
        FROM pg_database d
        CROSS JOIN LATERAL aclexplode(d.datacl) AS acl
        JOIN pg_roles r ON r.oid = acl.grantee
        WHERE r.rolname = $1
        ORDER BY d.datname, acl.privilege_type
    "#;
    for r in client::query_rows(conn_params, db_sql, &[&user]).await? {
        entries.push(ObjectAclEntry {
            database: r.try_get("db_name").ok(),
            schema: None,
            table: None,
            privilege: r.try_get("priv").unwrap_or_default(),
            is_grantable: r.try_get("is_grantable").unwrap_or(false),
        });
    }

    // Schema grants
    let schema_sql = r#"
        SELECT n.nspname::text AS schema_name, acl.privilege_type::text AS priv, acl.is_grantable
        FROM pg_namespace n
        CROSS JOIN LATERAL aclexplode(n.nspacl) AS acl
        JOIN pg_roles r ON r.oid = acl.grantee
        WHERE r.rolname = $1
        ORDER BY n.nspname, acl.privilege_type
    "#;
    for r in client::query_rows(conn_params, schema_sql, &[&user]).await? {
        entries.push(ObjectAclEntry {
            database: None,
            schema: r.try_get("schema_name").ok(),
            table: None,
            privilege: r.try_get("priv").unwrap_or_default(),
            is_grantable: r.try_get("is_grantable").unwrap_or(false),
        });
    }

    // Table / view / materialized view / foreign table grants
    let table_sql = r#"
        SELECT n.nspname::text AS schema_name, c.relname::text AS table_name,
               acl.privilege_type::text AS priv, acl.is_grantable
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        CROSS JOIN LATERAL aclexplode(c.relacl) AS acl
        JOIN pg_roles r ON r.oid = acl.grantee
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND r.rolname = $1
        ORDER BY n.nspname, c.relname, acl.privilege_type
    "#;
    for r in client::query_rows(conn_params, table_sql, &[&user]).await? {
        entries.push(ObjectAclEntry {
            database: None,
            schema: r.try_get("schema_name").ok(),
            table: r.try_get("table_name").ok(),
            privilege: r.try_get("priv").unwrap_or_default(),
            is_grantable: r.try_get("is_grantable").unwrap_or(false),
        });
    }

    Ok(entries)
}

async fn exec_get_db_user_privileges(
    conn_params: &ConnectionParams,
    user: &str,
) -> Result<Vec<DbUserGrantSet>, String> {
    validate_non_empty(user, "Role name")?;
    let flags = fetch_role_flags(conn_params, user).await?;
    let acls = fetch_object_acls(conn_params, user).await?;
    Ok(build_grant_sets(Some(&flags), &acls))
}

async fn exec_get_db_user_grants(
    conn_params: &ConnectionParams,
    user: &str,
) -> Result<Vec<String>, String> {
    validate_non_empty(user, "Role name")?;
    let mut lines = Vec::new();

    let flags = fetch_role_flags(conn_params, user).await?;
    lines.push(format_raw_role_attributes(user, &flags));

    // Role memberships (GROUP BY avoids duplicate lines on PG16+ multiple grantors)
    let member_sql = r#"
        SELECT r.rolname::text AS parent_role, bool_or(m.admin_option) AS admin_option
        FROM pg_auth_members m
        JOIN pg_roles member ON member.oid = m.member
        JOIN pg_roles r ON r.oid = m.roleid
        WHERE member.rolname = $1
        GROUP BY r.rolname
        ORDER BY r.rolname
    "#;
    for r in client::query_rows(conn_params, member_sql, &[&user]).await? {
        let parent: String = r.try_get("parent_role").unwrap_or_default();
        let admin: bool = r.try_get("admin_option").unwrap_or(false);
        lines.push(format_raw_role_membership(&parent, user, admin));
    }

    // Object grants grouped by (target_sql, is_grantable)
    let acls = fetch_object_acls(conn_params, user).await?;
    let mut grouped: BTreeMap<(String, bool), Vec<String>> = BTreeMap::new();
    for entry in acls {
        let target = match (&entry.database, &entry.schema, &entry.table) {
            (Some(db), None, None) => format!("DATABASE {}", quote_identifier(db)),
            (None, Some(sch), None) => format!("SCHEMA {}", quote_identifier(sch)),
            (None, Some(sch), Some(tbl)) => format!("TABLE {}", qualified(sch, tbl)),
            _ => continue,
        };
        let privs = grouped.entry((target, entry.is_grantable)).or_default();
        if !privs.contains(&entry.privilege) {
            privs.push(entry.privilege);
        }
    }
    for ((target, grant_opt), privs) in grouped {
        lines.push(format_raw_object_grant(user, &target, &privs, grant_opt));
    }

    // Column-level grants
    let col_sql = r#"
        SELECT n.nspname::text AS schema_name, c.relname::text AS table_name,
               a.attname::text AS col_name, acl.privilege_type::text AS priv, acl.is_grantable
        FROM pg_attribute a
        JOIN pg_class c ON c.oid = a.attrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        CROSS JOIN LATERAL aclexplode(a.attacl) AS acl
        JOIN pg_roles r ON r.oid = acl.grantee
        WHERE a.attnum > 0
          AND NOT a.attisdropped
          AND r.rolname = $1
        ORDER BY n.nspname, c.relname, acl.privilege_type, a.attnum
    "#;
    let mut col_grouped: BTreeMap<(String, String, String, bool), Vec<String>> = BTreeMap::new();
    for r in client::query_rows(conn_params, col_sql, &[&user]).await? {
        let schema: String = r.try_get("schema_name").unwrap_or_default();
        let table: String = r.try_get("table_name").unwrap_or_default();
        let col: String = r.try_get("col_name").unwrap_or_default();
        let priv_kw: String = r.try_get("priv").unwrap_or_default();
        let grant_opt: bool = r.try_get("is_grantable").unwrap_or(false);
        let cols = col_grouped
            .entry((schema, table, priv_kw, grant_opt))
            .or_default();
        if !cols.contains(&col) {
            cols.push(col);
        }
    }
    for ((schema, table, priv_kw, grant_opt), cols) in col_grouped {
        lines.push(format_raw_column_grant(
            user, &schema, &table, &priv_kw, &cols, grant_opt,
        ));
    }

    // Default privileges
    let def_sql = r#"
        SELECT owner.rolname::text AS owner_role,
               COALESCE(n.nspname::text, '') AS schema_name,
               d.defaclobjtype::text AS obj_type,
               acl.privilege_type::text AS priv,
               acl.is_grantable
        FROM pg_default_acl d
        JOIN pg_roles owner ON owner.oid = d.defaclrole
        LEFT JOIN pg_namespace n ON n.oid = d.defaclnamespace
        CROSS JOIN LATERAL aclexplode(d.defaclacl) AS acl
        JOIN pg_roles r ON r.oid = acl.grantee
        WHERE r.rolname = $1
        ORDER BY owner.rolname, schema_name, d.defaclobjtype, acl.privilege_type
    "#;
    let mut def_grouped: BTreeMap<(String, String, String, bool), Vec<String>> = BTreeMap::new();
    for r in client::query_rows(conn_params, def_sql, &[&user]).await? {
        let owner: String = r.try_get("owner_role").unwrap_or_default();
        let schema: String = r.try_get("schema_name").unwrap_or_default();
        let obj_type: String = r.try_get("obj_type").unwrap_or_default();
        let priv_kw: String = r.try_get("priv").unwrap_or_default();
        let grant_opt: bool = r.try_get("is_grantable").unwrap_or(false);
        let privs = def_grouped
            .entry((owner, schema, obj_type, grant_opt))
            .or_default();
        if !privs.contains(&priv_kw) {
            privs.push(priv_kw);
        }
    }
    for ((owner, schema, obj_type, grant_opt), privs) in def_grouped {
        let schema_opt = (!schema.is_empty()).then_some(schema.as_str());
        lines.push(format_raw_default_acl(
            &owner, schema_opt, &obj_type, &privs, user, grant_opt,
        ));
    }

    Ok(lines)
}

async fn exec_create_db_user(
    conn_params: &ConnectionParams,
    user: &str,
    password: &str,
    login: Option<bool>,
) -> Result<(), String> {
    check_writable(conn_params)?;
    let sql = create_role_sql(user, password, login)?;
    client::execute_typed(conn_params, &sql, &[])
        .await
        .map(|_| ())
}

async fn exec_drop_db_user(conn_params: &ConnectionParams, user: &str) -> Result<(), String> {
    check_writable(conn_params)?;
    let sql = drop_role_sql(user)?;
    client::execute_typed(conn_params, &sql, &[])
        .await
        .map(|_| ())
}

async fn exec_set_db_user_password(
    conn_params: &ConnectionParams,
    user: &str,
    password: &str,
) -> Result<(), String> {
    check_writable(conn_params)?;
    let sql = set_role_password_sql(user, password)?;
    client::execute_typed(conn_params, &sql, &[])
        .await
        .map(|_| ())
}

pub(crate) fn is_standalone_grant_option(
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    privileges: &[String],
    grant: bool,
) -> Result<Option<Scope>, String> {
    if !grant || privileges.is_empty() {
        return Ok(None);
    }
    let (_, scope) = resolve_target(database, schema, table)?;
    if scope == Scope::Global {
        return Ok(None);
    }
    let mut only_grant_option = false;
    for p in privileges {
        let canon = canonical_privilege(p, scope)?;
        if canon == "GRANT OPTION" {
            only_grant_option = true;
        } else {
            return Ok(None);
        }
    }
    Ok(only_grant_option.then_some(scope))
}

pub(crate) fn resolve_standalone_grant_option_privileges(
    scope: Scope,
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    entries: &[ObjectAclEntry],
) -> Result<Vec<String>, String> {
    let db = database.map(str::trim).filter(|s| !s.is_empty());
    let sch = schema.map(str::trim).filter(|s| !s.is_empty());
    let tbl = table.map(str::trim).filter(|s| !s.is_empty());
    let mut resolved = Vec::new();
    for entry in entries {
        if entry.database.as_deref() == db
            && entry.schema.as_deref() == sch
            && entry.table.as_deref() == tbl
        {
            if let Ok(canon) = canonical_privilege(&entry.privilege, scope) {
                if !resolved.contains(&canon) {
                    resolved.push(canon);
                }
            }
        }
    }
    if resolved.is_empty() {
        return Err("Select at least one privilege alongside GRANT OPTION".to_string());
    }
    resolved.push("GRANT OPTION".to_string());
    Ok(resolved)
}

async fn exec_apply_db_user_privileges(
    conn_params: &ConnectionParams,
    user: &str,
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    privileges: &[String],
    grant: bool,
) -> Result<(), String> {
    check_writable(conn_params)?;
    let expanded;
    let effective_privileges = if let Some(scope) =
        is_standalone_grant_option(database, schema, table, privileges, grant)?
    {
        let acls = fetch_object_acls(conn_params, user).await?;
        expanded =
            resolve_standalone_grant_option_privileges(scope, database, schema, table, &acls)?;
        expanded.as_slice()
    } else {
        privileges
    };
    let stmts = apply_privileges_sqls(user, database, schema, table, effective_privileges, grant)?;
    if stmts.len() == 1 {
        return client::execute_typed(conn_params, &stmts[0], &[])
            .await
            .map(|_| ());
    }
    let mut pg_client = client::get_pool_client(conn_params).await?;
    let tx = pg_client
        .transaction()
        .await
        .map_err(|e| client::format_pg_error(&e))?;
    tx.batch_execute(&stmts.join("; "))
        .await
        .map_err(|e| client::format_pg_error(&e))?;
    tx.commit().await.map_err(|e| client::format_pg_error(&e))
}

#[cfg(test)]
#[path = "users_tests.rs"]
mod tests;
