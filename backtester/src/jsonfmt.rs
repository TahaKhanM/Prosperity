use anyhow::Result;
use serde_json::{Map, Value};

pub fn object(entries: Vec<(impl Into<String>, Value)>) -> Value {
    let mut out = Map::new();
    for (key, value) in entries {
        out.insert(key.into(), value);
    }
    Value::Object(out)
}

pub fn sorted_json_bytes(value: &Value) -> Result<Vec<u8>> {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    pretty_json_bytes(&sorted)
}

pub fn pretty_json_bytes(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn python_float_string(value: f64) -> String {
    if value.is_nan() || value.is_infinite() {
        return value.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    if value.fract() == 0.0 {
        return format!("{value:.1}");
    }
    let mut text = value.to_string();
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        text.push_str(".0");
    }
    text
}
