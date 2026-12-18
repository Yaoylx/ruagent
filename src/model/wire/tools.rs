use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum ToolType {
    Function,
}

#[derive(Clone, Serialize)]
pub(crate) struct ToolDefinition {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: serde_json::Value,
}

#[derive(Serialize)]
pub(crate) struct ResponsesToolDefinition {
    #[serde(rename = "type")]
    tool_type: ToolType,
    name: String,
    description: String,
    parameters: serde_json::Value,
    strict: bool,
}

/// Recursively make optional properties nullable and required for Responses
/// strict mode, including objects nested in arrays and tagged unions.
fn strict_schema(schema: &serde_json::Value) -> serde_json::Value {
    use serde_json::{Value, json};
    let mut result = schema.clone();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        let required = schema.get("required").and_then(Value::as_array);
        let mut converted = serde_json::Map::new();
        for (name, property) in properties {
            let mut property = strict_schema(property);
            if !required.is_some_and(|r| r.iter().any(|v| v.as_str() == Some(name))) {
                // anyOf also handles enums and complex schemas without losing restrictions.
                property = json!({"anyOf":[property,{"type":"null"}]});
            }
            converted.insert(name.clone(), property);
        }
        result["required"] = json!(properties.keys().collect::<Vec<_>>());
        result["properties"] = Value::Object(converted);
        result["additionalProperties"] = json!(false);
    }
    if let Some(items) = schema.get("items") {
        result["items"] = strict_schema(items);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(variants) = schema.get(key).and_then(Value::as_array) {
            result[key] = json!(variants.iter().map(strict_schema).collect::<Vec<_>>());
        }
    }
    result
}

impl From<&ToolDefinition> for ResponsesToolDefinition {
    fn from(definition: &ToolDefinition) -> Self {
        Self {
            tool_type: ToolType::Function,
            name: definition.name.clone(),
            description: definition.description.clone(),
            parameters: strict_schema(&definition.parameters),
            strict: true,
        }
    }
}
