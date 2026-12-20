use serde_json::{json, Value};

use super::{ParameterHeader, MAX_SCHEMA_DEPTH};

fn nest_properties(levels: usize, leaf: Value) -> Value {
    let mut current = leaf;
    for _ in 0..levels {
        current = json!({"type": "object", "properties": {"p": current}});
    }
    current
}

fn nest_keyword(levels: usize, key: &str, as_array: bool, as_map: bool) -> Value {
    let mut current = json!({"type": "string"});
    for _ in 0..levels {
        current = if as_array {
            json!({key: [current]})
        } else if as_map {
            json!({key: {"k": current}})
        } else {
            json!({key: current})
        };
    }
    current
}

#[test]
fn schema_depth_guard_accepts_max_depth_and_rejects_deeper_nesting() {
    let leaf = json!({"type": "string", "x-mcp-header": "leaf"});
    let at_limit = nest_properties(MAX_SCHEMA_DEPTH, leaf.clone());
    let headers = ParameterHeader::from_schema(&at_limit)
        .expect("schema nested exactly MAX_SCHEMA_DEPTH levels must be accepted");
    assert_eq!(headers.len(), 1);

    let over_limit = nest_properties(MAX_SCHEMA_DEPTH + 1, leaf);
    let err = ParameterHeader::from_schema(&over_limit)
        .err()
        .expect("schema exceeding MAX_SCHEMA_DEPTH must fail");
    assert!(err.contains("depth"), "unexpected error: {err}");

    for deep in [
        nest_keyword(MAX_SCHEMA_DEPTH + 1, "not", false, false),
        nest_keyword(MAX_SCHEMA_DEPTH + 1, "items", true, false),
        nest_keyword(MAX_SCHEMA_DEPTH + 1, "allOf", true, false),
        nest_keyword(MAX_SCHEMA_DEPTH + 1, "$defs", false, true),
    ] {
        let deep_err = ParameterHeader::from_schema(&deep)
            .err()
            .expect("deeply nested subschema must fail");
        assert!(deep_err.contains("depth"), "unexpected error: {deep_err}");
    }
}

#[test]
fn annotation_validation_covers_root_ref_empty_name_and_non_primitive_types() {
    for (schema, expected_substr) in [
        (
            json!({"type": "string", "x-mcp-header": "root"}),
            "statically reachable",
        ),
        (
            json!({"properties": {"a": {"$ref": "#/$defs/a", "type": "string", "x-mcp-header": "ref"}}}),
            "statically reachable",
        ),
        (
            json!({"properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
            "nonempty",
        ),
        (
            json!({"properties": {"a": {"type": "string", "x-mcp-header": 123}}}),
            "nonempty",
        ),
        (
            json!({"properties": {"a": {"type": "number", "x-mcp-header": "num"}}}),
            "string, integer or boolean",
        ),
    ] {
        let err = ParameterHeader::from_schema(&schema)
            .err()
            .expect("invalid annotation schema must fail");
        assert!(
            err.contains(expected_substr),
            "expected '{expected_substr}' in '{err}'"
        );
    }
}
