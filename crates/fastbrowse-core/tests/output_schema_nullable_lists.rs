//! Null placeholders in nested optional fields must round-trip through nullable lists.

use fastbrowse_core::output_schema::output_model;
use serde_json::json;

#[test]
fn test_nullable_list_cleans_unfilled_optional_item_fields() {
    let model = output_model(&json!({
        "type": "object",
        "properties": {
            "products": {
                "anyOf": [
                    {"type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "price": {"type": "number"}
                        },
                        "required": ["name"],
                        "additionalProperties": false
                    }},
                    {"type": "null"}
                ]
            }
        },
        "required": ["products"],
        "additionalProperties": false
    }))
    .unwrap();
    let filled = json!({"products": [{"name": "Kettle", "price": null}]});
    let expected = json!({"products": [{"name": "Kettle"}]});
    assert_eq!(model.validate_filled(&filled).unwrap(), expected);
}
