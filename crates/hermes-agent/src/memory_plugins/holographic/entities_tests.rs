use super::entities::{
    add_fact_tx, find_entity_id, increment_retrieval_counts, insert_or_fetch_entity,
    list_facts_query, record_feedback_tx, remove_fact_tx, resolve_entity, update_fact_tx,
    FactUpdate,
};
use super::{HolographicMemoryPlugin, FTS_SCHEMA, SCHEMA};
use crate::memory_manager::MemoryProviderPlugin;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn open_schema_conn() -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory sqlite db");
    conn.execute_batch(SCHEMA).expect("init holographic schema");
    conn.execute_batch(FTS_SCHEMA)
        .expect("init holographic fts schema");
    conn
}

fn init_test_plugin() -> (tempfile::TempDir, HolographicMemoryPlugin) {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let plugin = HolographicMemoryPlugin::new();
    let home = tmp.path().to_str().expect("temp dir utf-8 path");
    plugin.initialize("entities-test-session", home);
    (tmp, plugin)
}

fn table_count(conn: &Connection, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
        .expect("count rows")
}

fn plugin_table_count(plugin: &HolographicMemoryPlugin, table: &str) -> i64 {
    plugin
        .with_conn(|conn| table_count(conn, table))
        .expect("plugin connection initialized")
}

fn tool_json(plugin: &HolographicMemoryPlugin, tool: &str, args: Value) -> Value {
    let raw = plugin.handle_tool_call(tool, &args);
    serde_json::from_str(&raw).expect("valid tool json response")
}

fn linked_entity_names(plugin: &HolographicMemoryPlugin, fact_id: i64) -> Vec<String> {
    plugin
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT e.name FROM entities e \
                     JOIN fact_entities fe ON fe.entity_id = e.entity_id \
                     WHERE fe.fact_id = ?1 ORDER BY e.name ASC",
                )
                .expect("prepare linked entity query");
            stmt.query_map(params![fact_id], |row| row.get::<_, String>(0))
                .expect("run linked entity query")
                .map(|r| r.expect("read entity name"))
                .collect()
        })
        .expect("plugin connection initialized")
}

#[test]
fn resolve_entity_does_not_collide_on_like_wildcards() {
    let conn = open_schema_conn();
    let id_foo_x = resolve_entity(&conn, "fooXbar").expect("insert fooXbar");
    let id_foo_u = resolve_entity(&conn, "foo_bar").expect("insert foo_bar");
    assert_ne!(id_foo_x, id_foo_u);
    assert_eq!(
        resolve_entity(&conn, "FOO_BAR").expect("lookup FOO_BAR"),
        id_foo_u
    );
    assert_eq!(
        resolve_entity(&conn, "FOOXBAR").expect("lookup FOOXBAR"),
        id_foo_x
    );

    let id_1000 = resolve_entity(&conn, "1000").expect("insert 1000");
    let id_100_pct = resolve_entity(&conn, "100%").expect("insert 100%");
    let id_cov_x = resolve_entity(&conn, "100X_coverage").expect("insert 100X_coverage");
    let id_cov_pct = resolve_entity(&conn, "100%_coverage").expect("insert 100%_coverage");
    assert_ne!(id_1000, id_100_pct);
    assert_ne!(id_cov_x, id_cov_pct);
    assert_eq!(
        resolve_entity(&conn, "100%_COVERAGE").expect("lookup 100%_COVERAGE"),
        id_cov_pct
    );

    let id_path_x = resolve_entity(&conn, "c:\\temp\\100X_log").expect("insert path X");
    let id_path_pct = resolve_entity(&conn, "c:\\temp\\100%_log").expect("insert path %");
    assert_ne!(id_path_x, id_path_pct);
    assert_eq!(
        resolve_entity(&conn, "C:\\TEMP\\100%_LOG").expect("lookup path %"),
        id_path_pct
    );
    assert_eq!(table_count(&conn, "entities"), 8);
}

#[test]
fn resolve_entity_alias_matching_escapes_wildcards() {
    let conn = open_schema_conn();
    conn.execute(
        "INSERT INTO entities (name, aliases) VALUES (?1, ?2)",
        params!["Decoy Entity", "fooXbar,100X_coverage,userXid"],
    )
    .expect("insert decoy entity");
    let decoy_id = conn.last_insert_rowid();

    let id_foo = resolve_entity(&conn, "foo_bar").expect("resolve foo_bar");
    let id_cov = resolve_entity(&conn, "100%_coverage").expect("resolve 100%_coverage");
    let id_user = resolve_entity(&conn, "user_id").expect("resolve user_id");
    assert_ne!(id_foo, decoy_id);
    assert_ne!(id_cov, decoy_id);
    assert_ne!(id_user, decoy_id);

    conn.execute(
        "INSERT INTO entities (name, aliases) VALUES (?1, ?2)",
        params!["Target Entity", "100%_alias,user_alias,c:\\dir\\file"],
    )
    .expect("insert target entity");
    let target_id = conn.last_insert_rowid();

    assert_eq!(
        resolve_entity(&conn, "100%_ALIAS").expect("resolve escaped % alias"),
        target_id
    );
    assert_eq!(
        resolve_entity(&conn, "USER_ALIAS").expect("resolve escaped _ alias"),
        target_id
    );
    assert_eq!(
        resolve_entity(&conn, "C:\\DIR\\FILE").expect("resolve escaped backslash alias"),
        target_id
    );
}

#[test]
fn add_fact_keeps_wildcard_entities_distinct_end_to_end() {
    let (_tmp, plugin) = init_test_plugin();
    let f1 = plugin
        .add_fact(r#"Track "fooXbar" and "1000""#, "project", "metrics")
        .expect("add literal fact");
    let f2 = plugin
        .add_fact(r#"Track "foo_bar" and "100%""#, "project", "metrics")
        .expect("add wildcard fact");
    assert_ne!(f1, f2);
    assert_eq!(plugin_table_count(&plugin, "entities"), 4);
    assert_eq!(plugin_table_count(&plugin, "fact_entities"), 4);
    assert_eq!(linked_entity_names(&plugin, f1), vec!["1000", "fooXbar"]);
    assert_eq!(linked_entity_names(&plugin, f2), vec!["100%", "foo_bar"]);
}

#[test]
fn insert_or_fetch_entity_conflict_returns_canonical_id_not_stale_rowid() {
    let conn = open_schema_conn();
    conn.execute_batch("CREATE UNIQUE INDEX idx_entities_unique_lower ON entities(LOWER(name));")
        .expect("create unique entity index");

    let id_a = resolve_entity(&conn, "Entity Alpha").expect("insert entity A");
    let id_b = resolve_entity(&conn, "Entity Beta").expect("insert entity B");
    assert_ne!(id_a, id_b);
    assert_eq!(conn.last_insert_rowid(), id_b);

    let resolved_exact =
        insert_or_fetch_entity(&conn, "Entity Alpha").expect("conflict lookup exact A");
    let resolved_case =
        insert_or_fetch_entity(&conn, "entity alpha").expect("conflict lookup lowercase A");
    assert_eq!(resolved_exact, id_a);
    assert_eq!(resolved_case, id_a);
    assert_eq!(conn.last_insert_rowid(), id_b);
    assert_eq!(
        resolve_entity(&conn, "Entity Alpha").expect("resolve existing A"),
        id_a
    );
    assert_eq!(table_count(&conn, "entities"), 2);
}

#[test]
fn ignored_entity_insert_without_existing_row_errors_and_rolls_back() {
    let mut conn = open_schema_conn();
    let id_b = resolve_entity(&conn, "Anchor Beta").expect("insert anchor entity");
    assert_eq!(conn.last_insert_rowid(), id_b);

    conn.execute_batch(
        "CREATE TRIGGER ignore_ghost BEFORE INSERT ON entities \
         WHEN NEW.name = 'Ghost Entity' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .expect("create ignore trigger");

    let err = resolve_entity(&conn, "Ghost Entity").expect_err("ignored non-existent entity");
    assert!(matches!(err, rusqlite::Error::QueryReturnedNoRows));

    let fact_err = add_fact_tx(
        &mut conn,
        r#"Reference "Anchor Alpha" and "Ghost Entity""#,
        "general",
        "",
        0.5,
    )
    .expect_err("add_fact must fail when entity insert is ignored with no row");
    assert!(!fact_err.is_empty());
    assert_eq!(table_count(&conn, "facts"), 0);
    assert_eq!(table_count(&conn, "entities"), 1);
    assert_eq!(table_count(&conn, "fact_entities"), 0);
}

#[test]
fn add_fact_rolls_back_atomically_on_mid_write_failure() {
    let (_tmp, plugin) = init_test_plugin();
    plugin
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_fact_entity BEFORE INSERT ON fact_entities \
                 BEGIN SELECT RAISE(ABORT, 'link write failed'); END;",
            )
            .expect("create abort trigger");
        })
        .expect("plugin initialized");

    let err = plugin
        .add_fact("Alice Smith works at Acme Corp", "project", "team")
        .expect_err("mid-write trigger failure must abort add_fact");
    assert!(err.contains("link write failed"), "unexpected error: {err}");
    assert_eq!(plugin_table_count(&plugin, "facts"), 0);
    assert_eq!(plugin_table_count(&plugin, "facts_fts"), 0);
    assert_eq!(plugin_table_count(&plugin, "entities"), 0);
    assert_eq!(plugin_table_count(&plugin, "fact_entities"), 0);
    assert_eq!(plugin.with_conn(|c| c.is_autocommit()), Some(true));

    plugin
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_fact_entity;")
                .expect("drop trigger");
        })
        .expect("plugin initialized");
    let fact_id = plugin
        .add_fact("Alice Smith works at Acme Corp", "project", "team")
        .expect("add_fact succeeds after trigger removed");
    assert!(fact_id > 0);
    assert_eq!(plugin_table_count(&plugin, "facts"), 1);
    assert_eq!(plugin_table_count(&plugin, "entities"), 2);
    assert_eq!(plugin_table_count(&plugin, "fact_entities"), 2);
}

#[test]
fn add_fact_rolls_back_atomically_on_commit_hook_refusal() {
    let mut conn = open_schema_conn();
    conn.commit_hook(Some(|| true))
        .expect("install refusing commit hook");

    let err = add_fact_tx(
        &mut conn,
        "Grace Hopper led Compilers Team",
        "project",
        "",
        0.5,
    )
    .expect_err("commit refusal must fail add_fact_tx");
    assert!(!err.is_empty());
    assert_eq!(table_count(&conn, "facts"), 0);
    assert_eq!(table_count(&conn, "entities"), 0);
    assert_eq!(table_count(&conn, "fact_entities"), 0);
    assert!(conn.is_autocommit());
}

#[test]
fn remove_fact_rolls_back_atomically_on_facts_delete_failure() {
    let (_tmp, plugin) = init_test_plugin();
    let fact_id = plugin
        .add_fact("Alice Smith owns Project Aurora", "project", "")
        .expect("add fact");
    plugin
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER block_fact_delete BEFORE DELETE ON facts \
                 BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
            )
            .expect("create delete blocker");
        })
        .expect("plugin initialized");

    let failed = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "remove", "fact_id": fact_id}),
    );
    let msg = failed["error"]
        .as_str()
        .expect("error string on failed remove");
    assert!(msg.contains("delete blocked"), "unexpected error: {msg}");
    assert_eq!(plugin_table_count(&plugin, "facts"), 1);
    assert_eq!(plugin_table_count(&plugin, "fact_entities"), 2);

    plugin
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER block_fact_delete;")
                .expect("drop delete blocker");
        })
        .expect("plugin initialized");
    let removed = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "remove", "fact_id": fact_id}),
    );
    assert_eq!(removed["removed"].as_bool(), Some(true));
    assert_eq!(plugin_table_count(&plugin, "facts"), 0);
    assert_eq!(plugin_table_count(&plugin, "fact_entities"), 0);
}

#[test]
fn update_fact_relinks_entities_on_content_change() {
    let (_tmp, plugin) = init_test_plugin();

    let fact_id = plugin
        .add_fact("Alice Smith builds Rust", "project", "v1")
        .expect("add initial fact");
    assert_eq!(linked_entity_names(&plugin, fact_id), vec!["Alice Smith"]);

    let ok = tool_json(
        &plugin,
        "fact_store",
        json!({
            "action": "update",
            "fact_id": fact_id,
            "content": "Bob Jones builds Rust",
            "tags": "v2",
            "category": "tool",
            "trust_delta": 0.2
        }),
    );
    assert_eq!(ok["updated"].as_bool(), Some(true));
    assert_eq!(linked_entity_names(&plugin, fact_id), vec!["Bob Jones"]);
    let hits = plugin.search_facts("Bob Jones", Some("tool"), 0.0, 5);
    assert_eq!(hits.len(), 1);

    let missing = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "update", "fact_id": 9999, "trust_delta": 0.1}),
    );
    assert_eq!(missing["updated"].as_bool(), Some(false));
}

#[test]
fn update_fact_rolls_back_atomically_on_relink_error() {
    let (_tmp, plugin) = init_test_plugin();

    let fact_id = plugin
        .add_fact("Bob Jones builds Rust", "project", "v1")
        .expect("add fact");
    plugin
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_relink BEFORE INSERT ON fact_entities \
                 BEGIN SELECT RAISE(ABORT, 'relink failed'); END;",
            )
            .expect("create relink blocker");
        })
        .expect("plugin initialized");

    let rolled = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "update", "fact_id": fact_id, "content": "Carol King builds Go"}),
    );
    let err_msg = rolled["error"].as_str().expect("error on failed update");
    assert!(err_msg.contains("relink failed"), "unexpected: {err_msg}");
    assert_eq!(linked_entity_names(&plugin, fact_id), vec!["Bob Jones"]);
}

#[test]
fn feedback_list_and_search_cover_transactional_and_error_paths() {
    let mut conn = open_schema_conn();
    let f1 = add_fact_tx(&mut conn, "Alpha note one", "project", "t", 0.5).expect("add f1");
    let f1_dup = add_fact_tx(&mut conn, "  Alpha note one  ", "project", "t", 0.5).expect("dup f1");
    assert_eq!(f1, f1_dup);
    let f2 = add_fact_tx(&mut conn, "Alpha note two", "project", "t", 0.5).expect("add f2");
    assert!(add_fact_tx(&mut conn, "   ", "general", "", 0.5).is_err());

    let pos = record_feedback_tx(&mut conn, f1, true).expect("helpful feedback");
    assert_eq!(pos["helpful_count"].as_i64(), Some(1));
    let neg = record_feedback_tx(&mut conn, f1, false).expect("unhelpful feedback");
    assert_eq!(neg["helpful_count"].as_i64(), Some(1));
    let nf = record_feedback_tx(&mut conn, 9999, true).expect_err("missing fact feedback");
    assert!(nf.contains("9999"), "unexpected: {nf}");

    let mut update_conn = open_schema_conn();
    let uid = add_fact_tx(&mut update_conn, "Solo fact", "general", "", 0.5).expect("add solo");
    let no_content = FactUpdate {
        content: None,
        tags: Some("tag1"),
        category: None,
        trust_delta: None,
    };
    assert!(update_fact_tx(&mut update_conn, uid, &no_content).expect("update tags only"));
    assert!(remove_fact_tx(&mut update_conn, uid).expect("remove solo"));
    update_conn
        .execute_batch("DROP TABLE facts;")
        .expect("drop facts");
    assert!(record_feedback_tx(&mut update_conn, f2, true).is_err());
    assert!(list_facts_query(&update_conn, None, 0.0, 10).is_err());
}

#[test]
fn update_missing_fact_with_content_returns_false_and_links_no_entities() {
    let mut conn = open_schema_conn();
    let update = FactUpdate {
        content: Some("\"Alice Smith\" met \"Bob Jones\""),
        tags: None,
        category: None,
        trust_delta: None,
    };
    assert!(!update_fact_tx(&mut conn, 9999, &update).expect("update missing fact"));
    assert_eq!(table_count(&conn, "fact_entities"), 0);
    assert_eq!(table_count(&conn, "entities"), 0);
}

#[test]
fn fact_store_add_search_list_and_tiebreak_paths() {
    let (_tmp, plugin) = init_test_plugin();
    let added = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "add", "content": "Equal tie alpha", "category": "project", "tags": "tie"}),
    );
    assert_eq!(added["status"].as_str(), Some("added"));
    let _ = plugin
        .add_fact("Equal tie beta", "project", "tie")
        .expect("f2");
    let tied = tool_json(
        &plugin,
        "fact_store",
        json!({
            "action": "search",
            "query": "equal tie",
            "category": "project",
            "min_trust": 0.1,
            "limit": 5
        }),
    );
    assert_eq!(tied["count"].as_u64(), Some(2));
    assert!(plugin
        .search_facts("nomatchtermxyz", None, 0.0, 10)
        .is_empty());

    let listed_cat = tool_json(
        &plugin,
        "fact_store",
        json!({"action": "list", "category": "project", "limit": 5}),
    );
    assert_eq!(listed_cat["count"].as_u64(), Some(2));
    let listed_all = tool_json(&plugin, "fact_store", json!({"action": "list"}));
    assert_eq!(listed_all["count"].as_u64(), Some(2));
}

#[test]
fn fact_store_uninitialized_and_missing_arg_errors() {
    let uninit = HolographicMemoryPlugin::new();
    let not_init = tool_json(&uninit, "fact_store", json!({"action": "list"}));
    assert_eq!(not_init["error"].as_str(), Some("Not initialized"));
    assert!(uninit.search_facts("alpha", None, 0.0, 5).is_empty());

    let (_tmp, plugin) = init_test_plugin();
    for (args, expected) in [
        (json!({"action": "nope"}), "Unknown action: nope"),
        (json!({}), "Missing required argument: action"),
        (
            json!({"action": "add"}),
            "Missing required argument: content",
        ),
        (
            json!({"action": "search"}),
            "Missing required argument: query",
        ),
        (
            json!({"action": "remove"}),
            "Missing required argument: fact_id",
        ),
    ] {
        let out = tool_json(&plugin, "fact_store", args);
        assert_eq!(out["error"].as_str(), Some(expected));
    }
}

fn retrieval_counts(conn: &Connection) -> Vec<i64> {
    let mut stmt = conn
        .prepare("SELECT retrieval_count FROM facts ORDER BY fact_id")
        .expect("prepare counts");
    let rows = stmt.query_map([], |row| row.get::<_, i64>(0));
    rows.expect("query counts")
        .map(|r| r.expect("count"))
        .collect()
}

#[test]
fn retrieval_count_batch_is_all_or_nothing() {
    let mut conn = open_schema_conn();
    let ids: Vec<i64> = ["Fact one", "Fact two", "Fact three"]
        .iter()
        .map(|c| add_fact_tx(&mut conn, c, "general", "", 0.5).expect("add fact"))
        .collect();
    increment_retrieval_counts(&mut conn, &ids);
    assert_eq!(retrieval_counts(&conn), vec![1, 1, 1]);

    conn.execute_batch(&format!(
        "CREATE TRIGGER block_count BEFORE UPDATE OF retrieval_count ON facts \
         WHEN NEW.fact_id = {} BEGIN SELECT RAISE(ABORT, 'count blocked'); END;",
        ids[1]
    ))
    .expect("create count blocker");
    increment_retrieval_counts(&mut conn, &ids);
    assert_eq!(retrieval_counts(&conn), vec![1, 1, 1]);
    assert!(conn.is_autocommit());
}

#[test]
fn sql_error_branches_propagate_and_nested_retrieval_noop() {
    let mut conn = open_schema_conn();
    conn.execute_batch("BEGIN;").expect("open outer tx");
    increment_retrieval_counts(&mut conn, &[1]);
    conn.execute_batch("ROLLBACK;").expect("rollback outer tx");

    conn.execute_batch("DROP TABLE entities; DROP TABLE facts;")
        .expect("drop tables");
    assert!(find_entity_id(&conn, "missing").is_err());
    assert!(insert_or_fetch_entity(&conn, "missing").is_err());
    let delta_only = FactUpdate {
        content: None,
        tags: None,
        category: None,
        trust_delta: Some(0.1),
    };
    assert!(update_fact_tx(&mut conn, 1, &delta_only).is_err());
}
