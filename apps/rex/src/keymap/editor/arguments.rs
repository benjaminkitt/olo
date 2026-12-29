//! Check the shape a server action advertised before the editor saves
//! a shortcut or runs it. The server still validates its own command.

use serde_json::Value;

fn matches_type(name: &str, input: &Value) -> bool {
    match name {
        "object" => input.is_object(),
        "array" => input.is_array(),
        "string" => input.is_string(),
        "integer" => input.is_i64() || input.is_u64(),
        "number" => input.is_number(),
        "boolean" => input.is_boolean(),
        "null" => input.is_null(),
        _ => true,
    }
}

fn outside(schema: &Value, n: usize, low: &str, high: &str) -> bool {
    schema[low].as_u64().is_some_and(|l| (n as u64) < l) || schema[high].as_u64().is_some_and(|h| (n as u64) > h)
}

pub(super) fn check(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if schema == false {
        return Err(format!("{path} is not an accepted argument."));
    }
    let valid = match &schema["type"] {
        Value::String(name) => matches_type(name, value),
        Value::Array(names) => names.iter().filter_map(Value::as_str).any(|name| matches_type(name, value)),
        _ => true,
    };
    if !valid || schema["enum"].as_array().is_some_and(|allowed| !allowed.contains(value)) || schema.get("const").is_some_and(|expected| expected != value) {
        return Err(format!("Check the value of {path}."));
    }
    if let Some(entries) = value.as_object() {
        if let Some(required) = schema["required"].as_array() {
            for key in required.iter().filter_map(Value::as_str) {
                if !entries.contains_key(key) {
                    return Err(format!("{path} requires {key}."));
                }
            }
        }
        if outside(schema, entries.len(), "minProperties", "maxProperties") {
            return Err(format!("Check the number of arguments for {path}."));
        }
        for (key, item) in entries {
            if let Some(field) = schema["properties"].get(key).or_else(|| schema.get("additionalProperties")) {
                check(field, item, &format!("{path}.{key}"))?;
            }
        }
    }
    if let Some(items) = value.as_array() {
        if outside(schema, items.len(), "minItems", "maxItems") {
            return Err(format!("Check how many items {path} contains."));
        }
        if let Some(each) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                check(each, item, &format!("{path}[{index}]"))?;
            }
        }
    }
    if let Some(text) = value.as_str()
        && outside(schema, text.chars().count(), "minLength", "maxLength")
    {
        return Err(format!("Check the length of {path}."));
    }
    if let Some(n) = value.as_f64()
        && (schema["minimum"].as_f64().is_some_and(|low| n < low)
            || schema["maximum"].as_f64().is_some_and(|high| n > high)
            || schema["exclusiveMinimum"].as_f64().is_some_and(|low| n <= low)
            || schema["exclusiveMaximum"].as_f64().is_some_and(|high| n >= high))
    {
        return Err(format!("{path} is outside its allowed range."));
    }
    for rule in ["allOf", "anyOf", "oneOf"] {
        if let Some(alternatives) = schema[rule].as_array() {
            let count = alternatives.iter().filter(|s| check(s, value, path).is_ok()).count();
            if !match rule {
                "allOf" => count == alternatives.len(),
                "oneOf" => count == 1,
                _ => count != 0,
            } {
                return Err(format!("Check which arguments can be combined for {path}."));
            }
        }
    }
    Ok(())
}
