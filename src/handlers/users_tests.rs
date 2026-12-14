use super::*;

#[test]
fn privilege_catalog_exposes_postgres_scopes_and_no_host() {
    let cat = privilege_catalog();
    assert!(!cat.supports_host);
    assert!(cat.global.contains(&"LOGIN".to_string()));
    assert!(cat.global.contains(&"SUPERUSER".to_string()));
    assert!(cat.database.contains(&"CONNECT".to_string()));
    assert!(cat.schema.contains(&"USAGE".to_string()));
    assert!(cat.table.contains(&"SELECT".to_string()));
}

#[test]
fn role_and_password_sql_escapes_identifiers_and_quotes() {
    assert_eq!(
        create_role_sql("ai\"reader", "p'wd\\1", Some(true)).unwrap(),
        "CREATE ROLE \"ai\"\"reader\" LOGIN PASSWORD E'p''wd\\\\1'"
    );
    assert_eq!(
        create_role_sql("group role", "", Some(false)).unwrap(),
        "CREATE ROLE \"group role\" NOLOGIN"
    );
    assert_eq!(
        drop_role_sql("My \"Role\"").unwrap(),
        "DROP ROLE \"My \"\"Role\"\"\""
    );
    assert_eq!(
        set_role_password_sql("bob", "s'3cret").unwrap(),
        "ALTER ROLE \"bob\" WITH PASSWORD 's''3cret'"
    );
    assert_eq!(
        set_role_password_sql("bob", "").unwrap(),
        "ALTER ROLE \"bob\" WITH PASSWORD NULL"
    );
}

#[test]
fn rejects_empty_and_nul_inputs() {
    assert!(create_role_sql("", "pwd", Some(true)).is_err());
    assert!(create_role_sql("   ", "pwd", Some(true)).is_err());
    assert!(create_role_sql("bob\0evil", "pwd", Some(true)).is_err());
    assert!(create_role_sql("bob", "pwd\0evil", Some(true)).is_err());
    assert!(drop_role_sql("").is_err());
    assert!(set_role_password_sql("bob", "x\0y").is_err());
}

#[test]
fn global_role_attributes_map_to_alter_role() {
    let grant_sql = apply_privileges_sqls(
        "bob",
        None,
        None,
        None,
        &["login".into(), "CreateDB".into()],
        true,
    )
    .unwrap();
    assert_eq!(grant_sql, vec!["ALTER ROLE \"bob\" WITH LOGIN CREATEDB"]);

    let revoke_sql = apply_privileges_sqls(
        "bob",
        None,
        None,
        None,
        &["SUPERUSER".into(), "LOGIN".into()],
        false,
    )
    .unwrap();
    assert_eq!(
        revoke_sql,
        vec!["ALTER ROLE \"bob\" WITH NOSUPERUSER NOLOGIN"]
    );
}

#[test]
fn database_schema_and_table_grants_quote_and_validate() {
    let db_sql = apply_privileges_sqls(
        "reader",
        Some("app\"db"),
        None,
        None,
        &["connect".into(), "temp".into()],
        true,
    )
    .unwrap();
    assert_eq!(
        db_sql,
        vec!["GRANT CONNECT, TEMPORARY ON DATABASE \"app\"\"db\" TO \"reader\""]
    );

    let schema_sql = apply_privileges_sqls(
        "reader",
        None,
        Some("analytics"),
        None,
        &["USAGE".into(), "GRANT OPTION".into()],
        true,
    )
    .unwrap();
    assert_eq!(
        schema_sql,
        vec!["GRANT USAGE ON SCHEMA \"analytics\" TO \"reader\" WITH GRANT OPTION"]
    );

    let tbl_sql = apply_privileges_sqls(
        "reader",
        None,
        Some("public"),
        Some("orders"),
        &["select".into(), "update".into()],
        true,
    )
    .unwrap();
    assert_eq!(
        tbl_sql,
        vec!["GRANT SELECT, UPDATE ON TABLE \"public\".\"orders\" TO \"reader\""]
    );
}

#[test]
fn revoke_grant_option_and_privileges_generates_valid_postgres_sql() {
    let only_grant_opt = apply_privileges_sqls(
        "bob",
        None,
        Some("public"),
        Some("items"),
        &["GRANT OPTION".into()],
        false,
    )
    .unwrap();
    assert_eq!(
        only_grant_opt,
        vec!["REVOKE GRANT OPTION FOR ALL PRIVILEGES ON TABLE \"public\".\"items\" FROM \"bob\""]
    );

    let both = apply_privileges_sqls(
        "bob",
        None,
        Some("public"),
        Some("items"),
        &["SELECT".into(), "GRANT OPTION".into()],
        false,
    )
    .unwrap();
    assert_eq!(
        both,
        vec![
            "REVOKE GRANT OPTION FOR ALL PRIVILEGES ON TABLE \"public\".\"items\" FROM \"bob\"",
            "REVOKE SELECT ON TABLE \"public\".\"items\" FROM \"bob\"",
        ]
    );
}

#[test]
fn rejects_injection_out_of_scope_and_missing_schema_for_table() {
    // Injection attempt via privilege name
    assert!(apply_privileges_sqls(
        "bob",
        None,
        Some("public"),
        Some("users"),
        &["SELECT ON TABLE x TO bob; DROP TABLE users".into()],
        true,
    )
    .is_err());

    // Table privilege on schema scope
    assert!(
        apply_privileges_sqls("bob", None, Some("public"), None, &["SELECT".into()], true,)
            .is_err()
    );

    // Schema privilege on table scope
    assert!(apply_privileges_sqls(
        "bob",
        None,
        Some("public"),
        Some("users"),
        &["USAGE".into()],
        true,
    )
    .is_err());

    // Table without schema
    assert!(apply_privileges_sqls(
        "bob",
        Some("app"),
        None,
        Some("users"),
        &["SELECT".into()],
        true,
    )
    .is_err());

    // Conflicting database and schema scopes
    assert!(apply_privileges_sqls(
        "bob",
        Some("app"),
        Some("public"),
        None,
        &["USAGE".into()],
        true,
    )
    .is_err());

    // ALL PRIVILEGES subsumes other privileges on grant and revoke
    assert_eq!(
        apply_privileges_sqls(
            "bob",
            None,
            Some("public"),
            Some("users"),
            &["SELECT".into(), "ALL PRIVILEGES".into(), "INSERT".into()],
            true,
        )
        .unwrap(),
        vec!["GRANT ALL PRIVILEGES ON TABLE \"public\".\"users\" TO \"bob\""]
    );
    assert_eq!(
        apply_privileges_sqls(
            "bob",
            None,
            Some("public"),
            Some("users"),
            &["SELECT".into(), "ALL PRIVILEGES".into()],
            false,
        )
        .unwrap(),
        vec!["REVOKE ALL PRIVILEGES ON TABLE \"public\".\"users\" FROM \"bob\""]
    );

    // GRANT OPTION alone resolves against held privileges or fails when none held
    let held = vec![ObjectAclEntry {
        database: None,
        schema: Some("public".into()),
        table: Some("users".into()),
        privilege: "SELECT".into(),
        is_grantable: false,
    }];
    let scope = is_standalone_grant_option(
        None,
        Some("public"),
        Some("users"),
        &["GRANT OPTION".into()],
        true,
    )
    .unwrap()
    .unwrap();
    let expanded = resolve_standalone_grant_option_privileges(
        scope,
        None,
        Some("public"),
        Some("users"),
        &held,
    )
    .unwrap();
    assert_eq!(
        expanded,
        vec!["SELECT".to_string(), "GRANT OPTION".to_string()]
    );
    assert!(resolve_standalone_grant_option_privileges(
        scope,
        None,
        Some("public"),
        Some("other"),
        &held,
    )
    .is_err());

    // GRANT OPTION alone on grant
    assert!(apply_privileges_sqls(
        "bob",
        None,
        Some("public"),
        Some("users"),
        &["GRANT OPTION".into()],
        true,
    )
    .is_err());
}

#[test]
fn builds_grant_sets_and_raw_grants_cleanly() {
    let flags = RoleFlags {
        can_login: true,
        is_superuser: false,
        can_create_db: true,
        can_create_role: false,
        inherit: true,
        replication: false,
        bypass_rls: false,
    };
    let entries = vec![
        ObjectAclEntry {
            database: Some("app".into()),
            schema: None,
            table: None,
            privilege: "CONNECT".into(),
            is_grantable: false,
        },
        ObjectAclEntry {
            database: None,
            schema: Some("public".into()),
            table: None,
            privilege: "USAGE".into(),
            is_grantable: true,
        },
        ObjectAclEntry {
            database: None,
            schema: Some("public".into()),
            table: Some("orders".into()),
            privilege: "SELECT".into(),
            is_grantable: false,
        },
        ObjectAclEntry {
            database: None,
            schema: Some("public".into()),
            table: Some("orders".into()),
            privilege: "INSERT".into(),
            is_grantable: false,
        },
    ];
    let sets = build_grant_sets(Some(&flags), &entries);
    assert_eq!(sets.len(), 4);
    assert_eq!(sets[0].database, None);
    assert_eq!(sets[0].privileges, vec!["LOGIN", "CREATEDB", "INHERIT"]);
    assert_eq!(
        sets[1],
        DbUserGrantSet {
            database: None,
            schema: Some("public".into()),
            table: None,
            privileges: vec!["USAGE".into(), "GRANT OPTION".into()],
        }
    );
    assert_eq!(
        sets[2],
        DbUserGrantSet {
            database: None,
            schema: Some("public".into()),
            table: Some("orders".into()),
            privileges: vec!["SELECT".into(), "INSERT".into()],
        }
    );
    assert_eq!(
        sets[3],
        DbUserGrantSet {
            database: Some("app".into()),
            schema: None,
            table: None,
            privileges: vec!["CONNECT".into()],
        }
    );

    assert_eq!(
        format_raw_role_membership("pg_read_all_data", "bob", false),
        "GRANT \"pg_read_all_data\" TO \"bob\""
    );
    assert_eq!(
        format_raw_column_grant(
            "bob",
            "public",
            "users",
            "SELECT",
            &["id".into(), "email".into()],
            true
        ),
        "GRANT SELECT (\"id\", \"email\") ON TABLE \"public\".\"users\" TO \"bob\" WITH GRANT OPTION"
    );
    assert_eq!(
        format_raw_default_acl(
            "postgres",
            Some("public"),
            "r",
            &["SELECT".into()],
            "bob",
            false
        ),
        "ALTER DEFAULT PRIVILEGES FOR ROLE \"postgres\" IN SCHEMA \"public\" GRANT SELECT ON TABLES TO \"bob\""
    );
}

#[test]
fn read_only_connection_blocks_mutations() {
    let ro = ConnectionParams {
        driver: Some("postgresql".into()),
        host: Some("localhost".into()),
        port: Some(5432),
        database: Some("postgres".into()),
        username: Some("postgres".into()),
        password: None,
        ssl_mode: None,
        ssl_ca: None,
        ssl_cert: None,
        ssl_key: None,
        connection_string: None,
        startup_script: None,
        unix_socket_path: None,
        pooler_mode: None,
        read_only: true,
    };
    assert!(check_writable(&ro).unwrap_err().contains("read-only"));
}

#[tokio::test]
#[ignore]
async fn live_postgres_user_management_lifecycle() {
    let Ok(host) = std::env::var("PG_PLUGIN_TEST_HOST") else {
        return;
    };
    let port: u16 = std::env::var("PG_PLUGIN_TEST_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(54320);
    let user = std::env::var("PG_PLUGIN_TEST_USER").unwrap_or_else(|_| "postgres".into());
    let password = std::env::var("PG_PLUGIN_TEST_PASSWORD").unwrap_or_else(|_| "password".into());
    let database = std::env::var("PG_PLUGIN_TEST_DB").unwrap_or_else(|_| "postgres".into());

    let admin_params = ConnectionParams {
        driver: Some("postgresql".into()),
        host: Some(host.clone()),
        port: Some(port),
        database: Some(database.clone()),
        username: Some(user),
        password: Some(password),
        ssl_mode: None,
        ssl_ca: None,
        ssl_cert: None,
        ssl_key: None,
        connection_string: None,
        startup_script: None,
        unix_socket_path: None,
        pooler_mode: None,
        read_only: false,
    };

    let test_role = "tabularis \"test_role\"";
    let _ = exec_drop_db_user(&admin_params, test_role).await;

    // Setup a table in public for grant roundtrip
    client::execute_typed(
        &admin_params,
        "CREATE TABLE IF NOT EXISTS public.tabularis_user_test_tbl (id int, secret text)",
        &[],
    )
    .await
    .unwrap();

    exec_create_db_user(&admin_params, test_role, "p'ass123", Some(true))
        .await
        .unwrap();

    let users = exec_get_db_users(&admin_params).await.unwrap();
    assert!(!users.iter().any(|u| u.user.starts_with("pg_")));
    let created = users.iter().find(|u| u.user == test_role).unwrap();
    assert_eq!(created.can_login, Some(true));
    assert!(!created.locked);

    exec_set_db_user_password(&admin_params, test_role, "new'pass456")
        .await
        .unwrap();

    // Grant database, schema, table privileges
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        Some(&database),
        None,
        None,
        &["CONNECT".into()],
        true,
    )
    .await
    .unwrap();
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        None,
        Some("public"),
        None,
        &["USAGE".into()],
        true,
    )
    .await
    .unwrap();
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        None,
        Some("public"),
        Some("tabularis_user_test_tbl"),
        &["SELECT".into()],
        true,
    )
    .await
    .unwrap();

    // Also add a column-level grant & role membership to verify raw grants show them
    let quoted_role = quote_identifier(test_role);
    client::execute_typed(
        &admin_params,
        &format!("GRANT UPDATE (secret) ON TABLE public.tabularis_user_test_tbl TO {quoted_role}"),
        &[],
    )
    .await
    .unwrap();

    let sets = exec_get_db_user_privileges(&admin_params, test_role)
        .await
        .unwrap();
    assert!(sets
        .iter()
        .any(|s| s.database.as_deref() == Some(database.as_str())
            && s.privileges.contains(&"CONNECT".to_string())));
    assert!(sets.iter().any(|s| s.schema.as_deref() == Some("public")
        && s.table.is_none()
        && s.privileges.contains(&"USAGE".to_string())));
    assert!(sets.iter().any(|s| s.schema.as_deref() == Some("public")
        && s.table.as_deref() == Some("tabularis_user_test_tbl")
        && s.privileges.contains(&"SELECT".to_string())));

    let raw = exec_get_db_user_grants(&admin_params, test_role)
        .await
        .unwrap();
    assert!(raw.iter().any(|l| l.contains("UPDATE (\"secret\")")));

    // Non-superuser role can inspect itself without errors
    let unpriv_params = ConnectionParams {
        username: Some(test_role.to_string()),
        password: Some("new'pass456".to_string()),
        ..admin_params.clone()
    };
    let self_users = exec_get_db_users(&unpriv_params).await.unwrap();
    assert!(self_users.iter().any(|u| u.user == test_role));
    let self_grants = exec_get_db_user_grants(&unpriv_params, test_role)
        .await
        .unwrap();
    assert!(!self_grants.is_empty());

    // Revoke table, schema & database grants before dropping the role
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        None,
        Some("public"),
        Some("tabularis_user_test_tbl"),
        &["SELECT".into()],
        false,
    )
    .await
    .unwrap();
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        None,
        Some("public"),
        None,
        &["USAGE".into()],
        false,
    )
    .await
    .unwrap();
    exec_apply_db_user_privileges(
        &admin_params,
        test_role,
        Some(&database),
        None,
        None,
        &["CONNECT".into()],
        false,
    )
    .await
    .unwrap();
    client::execute_typed(
        &admin_params,
        "DROP TABLE IF EXISTS public.tabularis_user_test_tbl",
        &[],
    )
    .await
    .unwrap();
    exec_drop_db_user(&admin_params, test_role).await.unwrap();
}
