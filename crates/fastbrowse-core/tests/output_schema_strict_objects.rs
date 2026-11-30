//! A record offered to a strict decoder must close every object, including objects the caller left open.

use fastbrowse_core::output_schema::output_model;
use fastbrowse_core::schema::strict_schema;
use serde_json::{Value, json};

fn assert_closed_objects(schema: &Value) {
    match schema {
        Value::Object(object) => {
            if object.get("type") == Some(&json!("object")) {
                assert_eq!(
                    object.get("additionalProperties"),
                    Some(&json!(false)),
                    "OpenAI strict structured output requires additionalProperties: false on every object: {schema}"
                );
            }
            for child in object.values() {
                assert_closed_objects(child);
            }
        }
        Value::Array(items) => items.iter().for_each(assert_closed_objects),
        _ => {}
    }
}

#[test]
fn test_a_caller_object_with_default_extra_handling_can_be_filled_in_strict_mode() {
    let model = output_model(&json!({
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"]
    }))
    .unwrap();
    // The caller's object can remain open; only the record the decoder writes needs closing.
    assert!(model.json_schema().get("additionalProperties").is_none());
    assert_closed_objects(&strict_schema(&model.fill_schema()).unwrap());
}

#[test]
fn test_open_objects_inside_record_arrays_can_be_filled_in_strict_mode() {
    let model = output_model(&json!({
        "type": "object",
        "properties": {"products": {"type": "array", "items": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        }}},
        "required": ["products"],
        "additionalProperties": false
    }))
    .unwrap();
    assert_closed_objects(&strict_schema(&model.fill_schema()).unwrap());
}

#[test]
fn test_open_objects_nested_and_in_definitions_are_closed() {
    let model = output_model(&json!({
        "type": "object",
        "properties": {
            "seller": {"type": "object", "properties": {"address": {"$ref": "#/$defs/Address"}}, "required": ["address"]}
        },
        "required": ["seller"],
        "$defs": {"Address": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}
    }))
    .unwrap();
    assert_closed_objects(&strict_schema(&model.fill_schema()).unwrap());
}

#[test]
fn test_an_object_that_allows_extra_properties_is_closed_for_the_decoder() {
    let model = output_model(&json!({
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"],
        "additionalProperties": true
    }))
    .unwrap();
    // The converter reads extras as ignored, as for an omitted keyword, so the record the decoder writes is closed.
    assert_closed_objects(&strict_schema(&model.fill_schema()).unwrap());
}
