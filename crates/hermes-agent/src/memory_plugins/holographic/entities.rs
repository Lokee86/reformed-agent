//! Transactional fact persistence and wildcard-safe entity resolution
//! for the holographic memory provider plugin.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};

const HELPFUL_DELTA: f64 = 0.05;
const UNHELPFUL_DELTA: f64 = -0.10;

static RE_CAPITALIZED: OnceLock<Option<Regex>> = OnceLock::new();
static RE_DOUBLE_QUOTED: OnceLock<Option<Regex>> = OnceLock::new();
static RE_SINGLE_QUOTED: OnceLock<Option<Regex>> = OnceLock::new();

pub(super) struct FactUpdate<'a> {
    pub(super) content: Option<&'a str>,
    pub(super) tags: Option<&'a str>,
    pub(super) category: Option<&'a str>,
    pub(super) trust_delta: Option<f64>,
}

fn clamp_trust(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

pub(super) fn escape_like(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn cached_regex(slot: &'static OnceLock<Option<Regex>>, pattern: &str) -> Option<&'static Regex> {
    slot.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

pub(super) fn extract_entities(text: &str) -> Vec<String> {
    let patterns = [
        (&RE_CAPITALIZED, r"\b([A-Z][a-z]+(?:\s+[A-Z][a-z]+)+)\b"),
        (&RE_DOUBLE_QUOTED, r#""([^"]+)""#),
        (&RE_SINGLE_QUOTED, r"'([^']+)'"),
    ];
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (slot, pattern) in patterns {
        for matched in cached_regex(slot, pattern)
            .into_iter()
            .flat_map(|re| re.captures_iter(text))
            .filter_map(|cap| cap.get(1))
        {
            let trimmed = matched.as_str().trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
                result.push(trimmed.to_string());
            }
        }
    }
    result
}

pub(super) fn find_entity_id(conn: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    if let Some(id) = conn
        .query_row(
            "SELECT entity_id FROM entities \
             WHERE LOWER(name) = LOWER(?1) \
             ORDER BY entity_id ASC LIMIT 1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some(id));
    }

    let alias_pattern = format!("%,{},%", escape_like(&name.to_ascii_lowercase()));
    conn.query_row(
        "SELECT entity_id FROM entities \
         WHERE aliases != '' AND ',' || LOWER(aliases) || ',' LIKE ?1 ESCAPE '\\' \
         ORDER BY entity_id ASC LIMIT 1",
        params![alias_pattern],
        |row| row.get::<_, i64>(0),
    )
    .optional()
}

pub(super) fn insert_or_fetch_entity(conn: &Connection, name: &str) -> rusqlite::Result<i64> {
    if let Some(id) = conn
        .query_row(
            "INSERT OR IGNORE INTO entities (name) VALUES (?1) RETURNING entity_id",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(id);
    }

    find_entity_id(conn, name)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub(super) fn resolve_entity(conn: &Connection, name: &str) -> rusqlite::Result<i64> {
    if let Some(id) = find_entity_id(conn, name)? {
        return Ok(id);
    }
    insert_or_fetch_entity(conn, name)
}

fn link_extracted_entities(conn: &Connection, fact_id: i64, content: &str) -> rusqlite::Result<()> {
    for name in extract_entities(content) {
        let entity_id = resolve_entity(conn, &name)?;
        conn.execute(
            "INSERT OR IGNORE INTO fact_entities (fact_id, entity_id) VALUES (?1, ?2)",
            params![fact_id, entity_id],
        )?;
    }
    Ok(())
}

fn insert_or_lookup_fact(
    tx: &Transaction<'_>,
    content: &str,
    category: &str,
    tags: &str,
    default_trust: f64,
) -> rusqlite::Result<i64> {
    let inserted = tx
        .query_row(
            "INSERT INTO facts (content, category, tags, trust_score) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(content) DO NOTHING \
             RETURNING fact_id",
            params![content, category, tags, default_trust],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;

    match inserted {
        Some(fact_id) => {
            link_extracted_entities(tx, fact_id, content)?;
            Ok(fact_id)
        }
        None => tx.query_row(
            "SELECT fact_id FROM facts WHERE content = ?1",
            params![content],
            |row| row.get::<_, i64>(0),
        ),
    }
}

fn add_fact_tx_inner(
    conn: &mut Connection,
    content: &str,
    category: &str,
    tags: &str,
    default_trust: f64,
) -> rusqlite::Result<i64> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let fact_id = insert_or_lookup_fact(&tx, content, category, tags, default_trust)?;
    tx.commit()?;
    Ok(fact_id)
}

pub(super) fn add_fact_tx(
    conn: &mut Connection,
    content: &str,
    category: &str,
    tags: &str,
    default_trust: f64,
) -> Result<i64, String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("content must not be empty".into());
    }
    add_fact_tx_inner(conn, content, category, tags, default_trust).map_err(|e| e.to_string())
}

fn push_update_param(
    assignments: &mut Vec<String>,
    sql_params: &mut Vec<SqlValue>,
    column: &str,
    value: SqlValue,
) {
    sql_params.push(value);
    assignments.push(format!("{column} = ?{}", sql_params.len()));
}

fn build_fact_update_sql(
    tx: &Transaction<'_>,
    fact_id: i64,
    update: &FactUpdate<'_>,
) -> rusqlite::Result<(String, Vec<SqlValue>)> {
    let mut assignments = vec!["updated_at = CURRENT_TIMESTAMP".to_string()];
    let mut sql_params = Vec::new();
    for (col, value) in [
        ("content", update.content),
        ("tags", update.tags),
        ("category", update.category),
    ] {
        if let Some(text) = value {
            push_update_param(
                &mut assignments,
                &mut sql_params,
                col,
                SqlValue::Text(text.to_string()),
            );
        }
    }
    if let Some(delta) = update.trust_delta {
        let old_trust = tx
            .query_row(
                "SELECT trust_score FROM facts WHERE fact_id = ?1",
                params![fact_id],
                |row| row.get::<_, f64>(0),
            )
            .optional()?
            .unwrap_or(0.5);
        push_update_param(
            &mut assignments,
            &mut sql_params,
            "trust_score",
            SqlValue::Real(clamp_trust(old_trust + delta)),
        );
    }
    sql_params.push(SqlValue::Integer(fact_id));
    let sql = format!(
        "UPDATE facts SET {} WHERE fact_id = ?{}",
        assignments.join(", "),
        sql_params.len()
    );
    Ok((sql, sql_params))
}

fn update_fact_tx_inner(
    conn: &mut Connection,
    fact_id: i64,
    update: &FactUpdate<'_>,
) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (sql, sql_params) = build_fact_update_sql(&tx, fact_id, update)?;
    let updated = tx.execute(&sql, params_from_iter(sql_params.iter()))?;
    if let (true, Some(content)) = (updated > 0, update.content) {
        tx.execute(
            "DELETE FROM fact_entities WHERE fact_id = ?1",
            params![fact_id],
        )?;
        link_extracted_entities(&tx, fact_id, content)?;
    }
    tx.commit()?;
    Ok(updated > 0)
}

pub(super) fn update_fact_tx(
    conn: &mut Connection,
    fact_id: i64,
    update: &FactUpdate<'_>,
) -> Result<bool, String> {
    update_fact_tx_inner(conn, fact_id, update).map_err(|e| e.to_string())
}

fn remove_fact_tx_inner(conn: &mut Connection, fact_id: i64) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM fact_entities WHERE fact_id = ?1",
        params![fact_id],
    )?;
    let deleted = tx.execute("DELETE FROM facts WHERE fact_id = ?1", params![fact_id])?;
    tx.commit()?;
    Ok(deleted > 0)
}

pub(super) fn remove_fact_tx(conn: &mut Connection, fact_id: i64) -> Result<bool, String> {
    remove_fact_tx_inner(conn, fact_id).map_err(|e| e.to_string())
}

fn fetch_fact_trust(conn: &Connection, fact_id: i64) -> rusqlite::Result<Option<(f64, i64)>> {
    conn.query_row(
        "SELECT trust_score, helpful_count FROM facts WHERE fact_id = ?1",
        params![fact_id],
        |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)),
    )
    .optional()
}

fn record_feedback_tx_inner(
    conn: &mut Connection,
    fact_id: i64,
    helpful: bool,
) -> rusqlite::Result<Option<Value>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some((old_trust, old_helpful)) = fetch_fact_trust(&tx, fact_id)? else {
        return Ok(None);
    };
    let (delta, helpful_inc) = if helpful {
        (HELPFUL_DELTA, 1_i64)
    } else {
        (UNHELPFUL_DELTA, 0_i64)
    };
    let new_trust = clamp_trust(old_trust + delta);
    tx.execute(
        "UPDATE facts SET trust_score = ?1, helpful_count = helpful_count + ?2, \
         updated_at = CURRENT_TIMESTAMP WHERE fact_id = ?3",
        params![new_trust, helpful_inc, fact_id],
    )?;
    tx.commit()?;
    Ok(Some(json!({
        "fact_id": fact_id,
        "old_trust": old_trust,
        "new_trust": new_trust,
        "helpful_count": old_helpful + helpful_inc,
    })))
}

pub(super) fn record_feedback_tx(
    conn: &mut Connection,
    fact_id: i64,
    helpful: bool,
) -> Result<Value, String> {
    record_feedback_tx_inner(conn, fact_id, helpful)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("fact_id {fact_id} not found"))
}

fn increment_retrieval_counts_inner(
    conn: &mut Connection,
    fact_ids: &[i64],
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for id in fact_ids {
        tx.execute(
            "UPDATE facts SET retrieval_count = retrieval_count + 1 WHERE fact_id = ?1",
            params![id],
        )?;
    }
    tx.commit()
}

pub(super) fn increment_retrieval_counts(conn: &mut Connection, fact_ids: &[i64]) {
    if fact_ids.is_empty() {
        return;
    }
    if let Err(e) = increment_retrieval_counts_inner(conn, fact_ids) {
        tracing::warn!("Holographic memory retrieval count update skipped: {}", e);
    }
}

fn row_to_fact_summary(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "fact_id": row.get::<_, i64>(0)?,
        "content": row.get::<_, String>(1)?,
        "category": row.get::<_, String>(2)?,
        "tags": row.get::<_, String>(3)?,
        "trust_score": row.get::<_, f64>(4)?,
        "retrieval_count": row.get::<_, i64>(5)?,
        "helpful_count": row.get::<_, i64>(6)?,
    }))
}

fn list_facts_query_inner(
    conn: &Connection,
    category: Option<&str>,
    min_trust: f64,
    limit: i64,
) -> rusqlite::Result<Vec<Value>> {
    let mut sql_params = vec![SqlValue::Real(min_trust)];
    let category_clause = if let Some(cat) = category {
        sql_params.push(SqlValue::Text(cat.to_string()));
        " AND category = ?2"
    } else {
        ""
    };
    sql_params.push(SqlValue::Integer(limit));
    let sql = format!(
        "SELECT fact_id, content, category, tags, trust_score, retrieval_count, helpful_count \
         FROM facts WHERE trust_score >= ?1{category_clause} \
         ORDER BY trust_score DESC LIMIT ?{}",
        sql_params.len()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(sql_params.iter()), row_to_fact_summary)?;
    Ok(rows.flatten().collect())
}

pub(super) fn list_facts_query(
    conn: &Connection,
    category: Option<&str>,
    min_trust: f64,
    limit: i64,
) -> Result<Vec<Value>, String> {
    list_facts_query_inner(conn, category, min_trust, limit).map_err(|e| e.to_string())
}
