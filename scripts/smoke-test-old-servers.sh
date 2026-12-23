#!/usr/bin/env bash
# Call the plugin's version-dependent RPC methods against an older PostgreSQL
# server and fail on any error (#248). Each method below once named a catalog
# column or function an older server lacks: `current_setting(name, true)` (9.6),
# `pg_attribute.attidentity` (10), `pg_class.relispartition` (10),
# `pg_constraint.conparentid` (11) and `pg_attribute.attgenerated` (12).
# `list_server_sessions` picks its query by version too (#263): 9.5 has only
# `waiting`, 9.6 adds the wait events, 10 adds `backend_type`.
#
# The live test suites cannot run here as they are: their fixtures use syntax
# newer than these servers (procedures, `xid8`, `DROP DATABASE ... WITH
# (FORCE)`).
#
# Needs: psql, jq. Usage: $0 <plugin-binary>, with PGHOST/PGPORT/PGUSER/
# PGPASSWORD/PGDATABASE naming the server.
set -euo pipefail

BIN=$(realpath "$1")
SCRATCH_DB=old_server_compat

psql -v ON_ERROR_STOP=1 -q -d "$PGDATABASE" <<'SQL'
DROP SCHEMA IF EXISTS old_compat CASCADE;
CREATE SCHEMA old_compat;
CREATE TABLE old_compat.parent (id serial PRIMARY KEY, label text);
CREATE TABLE old_compat.child (id int PRIMARY KEY, parent_id int REFERENCES old_compat.parent);
CREATE VIEW old_compat.parent_view AS SELECT * FROM old_compat.parent;
CREATE MATERIALIZED VIEW old_compat.parent_mv AS SELECT * FROM old_compat.parent;
INSERT INTO old_compat.parent (label) VALUES ('a');
SQL
psql -q -d "$PGDATABASE" -c "DROP DATABASE IF EXISTS $SCRATCH_DB"
psql -q -d "$PGDATABASE" -c "CREATE DATABASE $SCRATCH_DB"
psql -v ON_ERROR_STOP=1 -q -d "$SCRATCH_DB" -c "CREATE TABLE t (id serial PRIMARY KEY); INSERT INTO t DEFAULT VALUES;"

conn() {
  jq -cn --arg db "$1" '{host: env.PGHOST, port: (env.PGPORT | tonumber), database: $db,
    username: env.PGUSER, password: env.PGPASSWORD, ssl_mode: "disable"}'
}
CONN=$(conn "$PGDATABASE")

failed=0
call() {
  local method=$1 extra=$2 check=${3:-true} response
  response=$(jq -cn --arg m "$method" --argjson c "$CONN" --argjson x "$extra" \
    '{jsonrpc: "2.0", method: $m, id: 1, params: ({params: $c} + $x)}' | "$BIN")
  if echo "$response" | jq -e "has(\"error\") or ((.result | $check) | not)" >/dev/null; then
    echo "FAIL $method: $response"
    failed=1
  else
    echo "ok   $method"
  fi
}

call get_columns '{"schema": "old_compat", "table": "parent"}' 'map(.name) == ["id", "label"]'
call get_columns '{"schema": "old_compat", "table": "parent_mv"}' 'map(.name) == ["id", "label"]'
call get_view_columns '{"schema": "old_compat", "view_name": "parent_view"}' 'length == 2'
call get_table_ddl '{"schema": "old_compat", "table": "parent"}' 'contains("PRIMARY KEY")'
call get_foreign_keys '{"schema": "old_compat", "table": "child"}' 'map(.ref_table) == ["parent"]'
call get_all_columns_batch '{"schema": "old_compat"}' 'has("child") and has("parent")'
call get_all_foreign_keys_batch '{"schema": "old_compat"}' '.child | length == 1'
call get_schema_snapshot '{"schema": "old_compat"}'
call get_routines '{"schema": "old_compat"}'
call execute_query '{"schema": "old_compat", "query": "SELECT label FROM parent", "limit": 10, "page": 1}' \
  '.rows == [["a"]]'
call execute_query '{"schema": "old_compat", "query": "SHOW search_path", "limit": 10, "page": 1}' \
  '.rows[0][0] | startswith("old_compat, ")'
call read_rows '{"schema": "old_compat", "query": "SELECT label FROM parent"}' '.rows == [["a"]]'

# A lock wait (#263): one session holds a row lock, a second blocks on it.
# Every version must report the waiter as waiting on a lock, and fill the
# Command column the same way, never with application_name.
psql -v ON_ERROR_STOP=1 -q -d "$PGDATABASE" -c \
  "CREATE TABLE old_compat.locked (id int PRIMARY KEY); INSERT INTO old_compat.locked VALUES (1)"
PGAPPNAME=lock-holder psql -q -d "$PGDATABASE" -c \
  "BEGIN; SELECT id FROM old_compat.locked WHERE id = 1 FOR UPDATE; SELECT pg_sleep(5); COMMIT" >/dev/null &
holder=$!
sleep 1
PGAPPNAME=lock-waiter psql -q -d "$PGDATABASE" -c "UPDATE old_compat.locked SET id = 1 WHERE id = 1" >/dev/null &
waiter=$!
sleep 1
call list_server_sessions '{}' \
  'map(select((.query // "") | startswith("UPDATE old_compat.locked")))
   | length == 1 and (.[0].state | startswith("active (Lock")) and .[0].command == "client backend"'
call list_server_sessions '{}' 'map(.command) | index("lock-holder") == null and index("lock-waiter") == null'
wait "$holder" "$waiter"

CONN=$(conn "$SCRATCH_DB")
call database_operation '{"operation": "truncate"}'
left=$(psql -tA -d "$SCRATCH_DB" -c "SELECT count(*) FROM t")
if [ "$left" != "0" ]; then
  echo "FAIL truncate left $left rows"
  failed=1
fi

psql -q -d "$PGDATABASE" -c "DROP DATABASE $SCRATCH_DB"
psql -q -d "$PGDATABASE" -c "DROP SCHEMA old_compat CASCADE"
exit "$failed"
