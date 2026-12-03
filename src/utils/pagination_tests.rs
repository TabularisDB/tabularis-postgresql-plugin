//! Unit tests for `pagination.rs`. Sibling test file per repo convention
//! (`.rules/rust.md` #4/#5) — loaded via `#[cfg(test)] mod pagination_tests;`.

use crate::utils::pagination::{
    build_paginated_query, can_page_cte, limit_offset, trim_statement_end,
};

#[test]
fn cte_pagination_distinguishes_into_labels_from_select_into() {
    assert!(can_page_cte(
        "WITH q AS (SELECT 1 AS /* label */ into) SELECT q.into FROM q"
    ));
    for sql in [
        "WITH q AS (SELECT 1) SELECT 1 AS into INTO TEMP t",
        "WITH q AS (SELECT 1 AS as) SELECT q.as INTO TEMP t FROM q",
        "WITH q AS (SELECT 1) SELECT 1 AS as INTO TEMP t",
        "WITH q AS (SELECT 1) SELECT 1. INTO TEMP t",
    ] {
        assert!(!can_page_cte(sql), "{sql}");
    }
}

#[test]
fn cte_pagination_reads_unicode_delimited_names() {
    assert!(can_page_cte(
        r#"WITH U&"s\0072c"(u&"i!0064" UESCAPE '!') AS (VALUES (1)) TABLE src"#
    ));
    assert!(!can_page_cte(
        r#"WITH U&"s\0072c" AS (DELETE FROM t RETURNING id) TABLE src"#
    ));
}

#[test]
fn limit_offset_computes_zero_based_offset_from_one_indexed_page() {
    assert_eq!(limit_offset(1, 10), (10, 0));
    assert_eq!(limit_offset(2, 10), (10, 10));
    assert_eq!(limit_offset(3, 5), (5, 10));
}

#[test]
fn build_paginated_query_appends_limit_offset_when_none_present() {
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id", 10, 1);
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 11 OFFSET 0");
}

#[test]
fn build_paginated_query_page_two_uses_correct_offset() {
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id", 10, 2);
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 11 OFFSET 10");
}

#[test]
fn build_paginated_query_strips_existing_trailing_limit() {
    // Without stripping, this would produce two LIMIT clauses (a syntax
    // error) — this is the regression this module exists to prevent.
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id LIMIT 5", 100, 1);
    assert_eq!(
        sql.matches("LIMIT").count(),
        1,
        "must not contain two LIMIT clauses: {sql}"
    );
}

#[test]
fn build_paginated_query_honors_user_limit_as_a_cap_across_pages() {
    // User asked for at most 5 rows total. Page 1 with page_size=100 should
    // fetch min(5, 101) = 5, not 101.
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id LIMIT 5", 100, 1);
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 5 OFFSET 0");
}

#[test]
fn build_paginated_query_user_limit_cap_shrinks_on_later_pages() {
    // User LIMIT 5, page_size 2, page 3 -> offset 4, remaining = 5-4 = 1.
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id LIMIT 5", 2, 3);
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 1 OFFSET 4");
}

#[test]
fn build_paginated_query_strips_existing_limit_and_offset() {
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id LIMIT 5 OFFSET 3", 100, 1);
    // User OFFSET 3 is preserved and added to the page offset (0 on page 1).
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 5 OFFSET 3");
}

#[test]
fn build_paginated_query_adds_user_offset_to_page_offset() {
    let sql = build_paginated_query("SELECT * FROM t ORDER BY id OFFSET 3", 10, 2);
    // page 2 offset = 10, plus user offset 3 = 13.
    assert_eq!(sql, "SELECT * FROM t ORDER BY id LIMIT 11 OFFSET 13");
}

#[test]
fn build_paginated_query_ignores_trailing_semicolon() {
    let sql = build_paginated_query("SELECT * FROM t;", 10, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 11 OFFSET 0");
}

// The caller clamps `limit` and `page` to `u32::MAX`, so the arithmetic has to
// hold there (#202): a wrapped `page_size + 1` became `LIMIT 0` and an
// overflowing offset panicked the worker.
#[test]
fn the_largest_page_size_does_not_overflow() {
    let sql = build_paginated_query("SELECT * FROM t", u32::MAX, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 4294967296 OFFSET 0");
}

#[test]
fn a_page_offset_beyond_u32_does_not_overflow() {
    let sql = build_paginated_query("SELECT * FROM t", 100_000, 100_000);
    assert_eq!(sql, "SELECT * FROM t LIMIT 100001 OFFSET 9999900000");
    let sql = build_paginated_query("SELECT * FROM t", 2, 3_000_000_000);
    assert_eq!(sql, "SELECT * FROM t LIMIT 3 OFFSET 5999999998");
}

#[test]
fn the_largest_page_and_page_size_stay_within_a_bigint() {
    let sql = build_paginated_query("SELECT * FROM t", u32::MAX, u32::MAX);
    assert_eq!(
        sql,
        "SELECT * FROM t LIMIT 4294967296 OFFSET 9223372036854775807"
    );
}

#[test]
fn limit_offset_does_not_overflow_at_the_extremes() {
    assert_eq!(limit_offset(u32::MAX, u32::MAX).0, u64::from(u32::MAX));
    assert_eq!(limit_offset(u32::MAX, u32::MAX).1, i64::MAX as u64);
    assert_eq!(limit_offset(0, 10), (10, 0));
}

#[test]
fn a_user_limit_beyond_u32_is_kept_not_silently_dropped() {
    // 5_000_000_000 does not fit in a u32; dropping it would return more rows than asked for.
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5000000000", 10, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 11 OFFSET 0");
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5 OFFSET 5000000000", 10, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 5000000000");
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5000000000 OFFSET 5000000000", 10, 2);
    assert_eq!(sql, "SELECT * FROM t LIMIT 11 OFFSET 5000000010");
}

#[test]
fn a_user_limit_beyond_u32_still_caps_a_deep_page() {
    // Page 1_000_000_000 of 5 starts at row 4_999_999_995; a user LIMIT of
    // 5_000_000_000 leaves five rows. Reading the limit as a u32 would drop it
    // and ask for six.
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5000000000", 5, 1_000_000_000);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 4999999995");
}

#[test]
fn a_user_offset_added_to_a_page_offset_stays_within_a_bigint() {
    let sql = build_paginated_query("SELECT * FROM t OFFSET 9223372036854775807", 10, 2);
    assert_eq!(sql, "SELECT * FROM t LIMIT 11 OFFSET 9223372036854775807");
}

// Issue #204: the clause used to be appended inside a trailing `--` comment,
// where PostgreSQL ignores it and every page returns the same rows.

#[test]
fn a_trailing_line_comment_does_not_swallow_the_page_clause() {
    let sql = build_paginated_query("SELECT g FROM t ORDER BY g -- export", 1000, 2);
    assert_eq!(
        sql,
        "SELECT g FROM t ORDER BY g LIMIT 1001 OFFSET 1000 -- export"
    );
}

#[test]
fn a_comment_on_its_own_trailing_line_is_kept_after_the_clause() {
    let sql = build_paginated_query("SELECT g FROM t ORDER BY g\n-- export", 1000, 2);
    assert_eq!(
        sql,
        "SELECT g FROM t ORDER BY g LIMIT 1001 OFFSET 1000 -- export"
    );
}

#[test]
fn a_trailing_block_comment_is_kept_after_the_clause() {
    let sql = build_paginated_query(
        "SELECT g FROM t ORDER BY g /* export /* nested */ */",
        10,
        1,
    );
    assert_eq!(
        sql,
        "SELECT g FROM t ORDER BY g LIMIT 11 OFFSET 0 /* export /* nested */ */"
    );
}

#[test]
fn a_comment_marker_inside_a_string_or_identifier_is_not_a_comment() {
    for (query, expected) in [
        (
            "SELECT '--' AS a FROM t",
            "SELECT '--' AS a FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT '/*' AS a FROM t",
            "SELECT '/*' AS a FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT \"a--b\" FROM t",
            "SELECT \"a--b\" FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT $$ -- x $$ FROM t",
            "SELECT $$ -- x $$ FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT $q$ ' -- $q$ FROM t",
            "SELECT $q$ ' -- $q$ FROM t LIMIT 11 OFFSET 0",
        ),
        // A backslash escapes the quote only in an `E'..'` string.
        (
            "SELECT E'it\\'s -- x' FROM t",
            "SELECT E'it\\'s -- x' FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT 'a\\' FROM t -- c",
            "SELECT 'a\\' FROM t LIMIT 11 OFFSET 0 -- c",
        ),
    ] {
        assert_eq!(build_paginated_query(query, 10, 1), expected, "{query}");
    }
}

#[test]
fn a_user_limit_and_offset_are_found_through_trailing_comments() {
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5 OFFSET 3 -- keep it small", 100, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 3 -- keep it small");
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5 /* a */ -- b", 100, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 0 /* a */\n-- b");
    // The user's limit still caps the rows across pages.
    let sql = build_paginated_query("SELECT * FROM t LIMIT 15 -- cap", 10, 2);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 10 -- cap");
}

#[test]
fn a_comment_before_a_stripped_clause_does_not_swallow_the_page_clause() {
    let sql = build_paginated_query("SELECT * FROM t -- note\nLIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT * FROM t -- note\nLIMIT 5 OFFSET 0");
    let sql = build_paginated_query("SELECT * FROM t -- a\nLIMIT 5 OFFSET 2 -- b", 10, 1);
    assert_eq!(sql, "SELECT * FROM t -- a\nLIMIT 5 OFFSET 2 -- b");
}

#[test]
fn a_carriage_return_ends_a_line_comment() {
    let sql = build_paginated_query("SELECT 1 -- a\rLIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT 1 -- a\nLIMIT 5 OFFSET 0");
}

#[test]
fn limit_and_offset_inside_a_comment_or_string_are_not_the_users() {
    let sql = build_paginated_query("SELECT 1 -- LIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT 1 LIMIT 11 OFFSET 0 -- LIMIT 5");
    let sql = build_paginated_query("SELECT 'x LIMIT 5'", 10, 1);
    assert_eq!(sql, "SELECT 'x LIMIT 5' LIMIT 11 OFFSET 0");
    let sql = build_paginated_query("SELECT \"limit\" FROM t", 10, 1);
    assert_eq!(sql, "SELECT \"limit\" FROM t LIMIT 11 OFFSET 0");
}

#[test]
fn trailing_semicolons_and_unterminated_constructs_are_handled() {
    assert_eq!(
        build_paginated_query("SELECT 1; -- done", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0 -- done"
    );
    assert_eq!(
        build_paginated_query("SELECT 1;;", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0"
    );
    // An unterminated block comment stays unterminated, so the server reports it.
    assert_eq!(
        build_paginated_query("SELECT 1 /* oops", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0 /* oops"
    );
}

#[test]
fn limit_and_offset_are_matched_in_any_case() {
    let sql = build_paginated_query("select * from t limit 5 offset 3", 100, 1);
    assert_eq!(sql, "select * from t LIMIT 5 OFFSET 3");
    let sql = build_paginated_query("SELECT * FROM t Limit 15", 10, 2);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 OFFSET 10");
}

#[test]
fn a_dollar_tag_cannot_start_with_a_digit() {
    // `$1$` is not a dollar quote, so the `--` after it is a real comment.
    let sql = build_paginated_query("SELECT $1$ -- x $1$ y", 10, 1);
    assert_eq!(sql, "SELECT $1$ LIMIT 11 OFFSET 0 -- x $1$ y");
}

// PR #208 review round: findings found by the ensemble, each pinned here.

#[test]
fn trailing_whitespace_after_a_comment_does_not_hide_the_newline_before_the_clause() {
    for (query, expected) in [
        (
            "SELECT 1 -- note \nLIMIT 5",
            "SELECT 1 -- note\nLIMIT 5 OFFSET 0",
        ),
        (
            "SELECT 1 -- note\t\nOFFSET 3",
            "SELECT 1 -- note\nLIMIT 12 OFFSET 3",
        ),
        (
            "SELECT 1 -- note   \r\nLIMIT 5 OFFSET 2",
            "SELECT 1 -- note\nLIMIT 5 OFFSET 2",
        ),
        (
            "SELECT 1 -- a \n-- b  \nLIMIT 5",
            "SELECT 1 -- a \n-- b\nLIMIT 5 OFFSET 0",
        ),
    ] {
        let sql = build_paginated_query(query, 11, 1);
        assert_eq!(sql, expected, "{query:?}");
    }
}

#[test]
fn a_plus_sign_before_the_user_limit_or_offset_number_is_still_recognised() {
    assert_eq!(
        build_paginated_query("SELECT * FROM t LIMIT +5", 10, 1),
        "SELECT * FROM t LIMIT 5 OFFSET 0"
    );
    assert_eq!(
        build_paginated_query("SELECT * FROM t LIMIT + 5 OFFSET +2", 10, 2),
        "SELECT * FROM t LIMIT 0 OFFSET 12"
    );
    assert_eq!(
        build_paginated_query("SELECT * FROM t LIMIT +5 -- cap", 10, 1),
        "SELECT * FROM t LIMIT 5 OFFSET 0 -- cap"
    );
}

#[test]
fn a_plus_that_is_part_of_an_expression_is_not_a_signed_number() {
    // `LIMIT 5 + 1` is an expression, not `LIMIT <n>`; it is left alone.
    let sql = build_paginated_query("SELECT * FROM t LIMIT 5 + 1", 10, 1);
    assert_eq!(sql, "SELECT * FROM t LIMIT 5 + 1 LIMIT 11 OFFSET 0");
    let sql = build_paginated_query("SELECT a + 5 FROM t", 10, 1);
    assert_eq!(sql, "SELECT a + 5 FROM t LIMIT 11 OFFSET 0");
}

#[test]
fn non_ascii_characters_are_identifier_characters_as_in_postgresql() {
    // PostgreSQL treats every non-ASCII character as part of an identifier, so
    // `a€$$` is one name and the `--` after it is a real comment.
    let sql = build_paginated_query("SELECT g AS a€$$ FROM t ORDER BY g -- note", 10, 1);
    assert_eq!(
        sql,
        "SELECT g AS a€$$ FROM t ORDER BY g LIMIT 11 OFFSET 0 -- note"
    );
    // ...and a non-ASCII dollar-quote tag is a tag.
    let sql = build_paginated_query("SELECT $€$ it's -- $€$ AS x", 10, 1);
    assert_eq!(sql, "SELECT $€$ it's -- $€$ AS x LIMIT 11 OFFSET 0");
    // A non-ASCII keyword neighbour is not the keyword.
    let sql = build_paginated_query("SELECT 1 éLIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT 1 éLIMIT 5 LIMIT 11 OFFSET 0");
}

#[test]
fn multibyte_text_around_comments_and_clauses_is_sliced_on_character_boundaries() {
    for (query, expected) in [
        (
            "SELECT é FROM t -- ü",
            "SELECT é FROM t LIMIT 11 OFFSET 0 -- ü",
        ),
        (
            "SELECT 'é' FROM t LIMIT 3 -- ü",
            "SELECT 'é' FROM t LIMIT 3 OFFSET 0 -- ü",
        ),
        (
            "SELECT '😀' FROM \"ñ\" /* ü */ OFFSET 2 -- 😀",
            "SELECT '😀' FROM \"ñ\" /* ü */ LIMIT 11 OFFSET 2 -- 😀",
        ),
    ] {
        assert_eq!(build_paginated_query(query, 10, 1), expected, "{query}");
    }
}

#[test]
fn a_lone_minus_or_slash_is_an_operator_not_a_comment() {
    for (query, expected) in [
        (
            "SELECT a - 1 FROM t",
            "SELECT a - 1 FROM t LIMIT 11 OFFSET 0",
        ),
        ("SELECT 6 / 2", "SELECT 6 / 2 LIMIT 11 OFFSET 0"),
        (
            "SELECT x/2, -y FROM t",
            "SELECT x/2, -y FROM t LIMIT 11 OFFSET 0",
        ),
        (
            "SELECT 1 - -- c\n 2",
            "SELECT 1 - -- c\n 2 LIMIT 11 OFFSET 0",
        ),
    ] {
        assert_eq!(build_paginated_query(query, 10, 1), expected, "{query}");
    }
}

#[test]
fn a_comment_that_starts_right_after_the_code_is_kept() {
    assert_eq!(
        build_paginated_query("SELECT 1--c", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0 --c"
    );
    assert_eq!(
        build_paginated_query("SELECT 1/*c*/", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0 /*c*/"
    );
    assert_eq!(
        build_paginated_query("SELECT 1;--c", 10, 1),
        "SELECT 1 LIMIT 11 OFFSET 0 --c"
    );
}

#[test]
fn degenerate_queries_do_not_panic() {
    for query in [
        "x", "VALUES", "LIMIT", "OFFSET 5", "LIMIT 5", "+", "'", "\"", "$", "$$", "",
    ] {
        let _ = build_paginated_query(query, 10, 1);
    }
    // A single token is not a keyword + number pair.
    assert_eq!(build_paginated_query("x", 10, 1), "x LIMIT 11 OFFSET 0");
    // A query that is only a comment keeps it after the clause.
    assert_eq!(
        build_paginated_query("-- only", 10, 1),
        " LIMIT 11 OFFSET 0 -- only"
    );
}

#[test]
fn a_user_offset_near_the_maximum_does_not_wrap() {
    let sql = build_paginated_query("SELECT 1 OFFSET 18446744073709551615", 10, 3);
    assert_eq!(sql, "SELECT 1 LIMIT 11 OFFSET 9223372036854775807");
}

#[test]
fn a_dollar_sign_inside_a_name_does_not_open_a_dollar_quote() {
    // `a$$` is a name in PostgreSQL, so the comment after it is real.
    let sql = build_paginated_query("SELECT a$$ FROM t -- x", 10, 1);
    assert_eq!(sql, "SELECT a$$ FROM t LIMIT 11 OFFSET 0 -- x");
    // `$name` is not a dollar-quote tag unless it is closed by `$`.
    let sql = build_paginated_query("SELECT $name FROM t -- x", 10, 1);
    assert_eq!(sql, "SELECT $name FROM t LIMIT 11 OFFSET 0 -- x");
}

#[test]
fn a_query_that_starts_with_a_quote_does_not_panic_the_string_prefix_check() {
    let sql = build_paginated_query("'a' -- x", 10, 1);
    assert_eq!(sql, "'a' LIMIT 11 OFFSET 0 -- x");
}

#[test]
fn a_non_ascii_space_is_part_of_a_name_not_a_separator() {
    // PostgreSQL's lexer skips only ASCII whitespace: `a<NBSP>` is one name, so
    // the `LIMIT` after it is not the user's.
    let sql = build_paginated_query("SELECT 1 AS a\u{a0}LIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT 1 AS a\u{a0}LIMIT 5 LIMIT 11 OFFSET 0");
}

#[test]
fn a_lone_non_ascii_space_is_not_skipped_as_whitespace() {
    // `<NBSP>LIMIT` is one name to PostgreSQL, so there is no user LIMIT here.
    let sql = build_paginated_query("SELECT 1 \u{a0}LIMIT 5", 10, 1);
    assert_eq!(sql, "SELECT 1 \u{a0}LIMIT 5 LIMIT 11 OFFSET 0");
}

#[test]
fn a_run_of_dollar_signs_inside_a_name_never_opens_a_dollar_quote() {
    // `a$$$` is one name; the comment after it is real.
    let sql = build_paginated_query("SELECT a$$$ -- x", 10, 1);
    assert_eq!(sql, "SELECT a$$$ LIMIT 11 OFFSET 0 -- x");
}

// --- trim_statement_end (#222, #225) ---

#[test]
fn trim_statement_end_drops_trailing_comments_semicolons_and_whitespace() {
    for (sql, want) in [
        ("select 1", "select 1"),
        ("select 1 -- c", "select 1"),
        // #225: a pasted statement ends with a newline after the comment.
        ("select 1 -- c\n", "select 1"),
        ("select 1;\n-- trailing\n", "select 1"),
        ("select 1; -- c", "select 1"),
        ("select 1 /* c */ ;  ", "select 1"),
        ("select 1 -- a\n/* b */ -- c\r\n", "select 1"),
        // A comment before the end is kept: only the tail is trimmed.
        (
            "select 1 -- first\nfrom t -- last",
            "select 1 -- first\nfrom t",
        ),
    ] {
        assert_eq!(trim_statement_end(sql), want, "{sql:?}");
    }
}

#[test]
fn trim_statement_end_leaves_dashes_inside_literals_alone() {
    for sql in [
        "select 'a--b'",
        "select 'it''s -- here'",
        "select E'\\'--'",
        "select $$ -- $$",
        "select $t$ ; -- $t$",
        r#"select 1 as "a--b""#,
    ] {
        assert_eq!(trim_statement_end(sql), sql, "{sql:?}");
    }
    assert_eq!(
        trim_statement_end("select 'it''s' -- c\n"),
        "select 'it''s'"
    );
}

#[test]
fn trim_statement_end_of_only_comments_is_empty() {
    assert_eq!(trim_statement_end("-- nothing\n;"), "");
}
