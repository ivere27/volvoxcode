//! JSON Schema generation (from `schemars`), LLM-safe normalization,
//! field-level argument validation diagnostics, and compact prompt signature rendering.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde_json::{Map, Value};

/// Generate a clean, self-contained JSON Schema from a Rust `Args` struct.
///
/// Post-processing guarantees compatibility across OpenAI, Anthropic, Gemini,
/// `crate::schema::validate()`, and compact prompt signatures:
/// - Inlines local `$ref` definitions and drops `$defs` / `definitions`
/// - Strips `$schema`, `title`, and integer `format` tags (e.g. `"uint64"`)
/// - Simplifies nullable optional properties (`["T", "null"]` / `anyOf: [T, null]`) to `T`
pub fn schema_for_args<T: JsonSchema>() -> Value {
    let root = schemars::schema_for!(T);
    let raw =
        serde_json::to_value(root).unwrap_or_else(|_| serde_json::json!({ "type": "object" }));
    normalize_schema(&raw)
}

/// Normalize a `schemars`-generated JSON Schema into a clean flat object schema.
pub fn normalize_schema(raw: &Value) -> Value {
    let defs = raw
        .get("$defs")
        .or_else(|| raw.get("definitions"))
        .and_then(Value::as_object);
    let mut visited = BTreeSet::new();
    let mut out = normalize_node(raw, defs, &mut visited);
    if let Some(obj) = out.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
        obj.remove("$defs");
        obj.remove("definitions");
        obj.entry("type".to_owned())
            .or_insert_with(|| Value::String("object".to_owned()));
        obj.entry("properties".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    out
}

fn normalize_node(
    node: &Value,
    defs: Option<&Map<String, Value>>,
    visited: &mut BTreeSet<String>,
) -> Value {
    let Some(map) = node.as_object() else {
        return node.clone();
    };

    // Resolve local `$ref` into `#/$defs/<Name>` or `#/definitions/<Name>`
    if let Some(ref_str) = map.get("$ref").and_then(Value::as_str) {
        if let Some(def_name) = ref_str
            .strip_prefix("#/$defs/")
            .or_else(|| ref_str.strip_prefix("#/definitions/"))
        {
            if let Some(target) = defs.and_then(|d| d.get(def_name)) {
                if visited.insert(def_name.to_owned()) {
                    let mut inlined = normalize_node(target, defs, visited);
                    visited.remove(def_name);
                    // Preserve sibling description (e.g. doc comment on struct field referencing an enum)
                    if let (Some(desc), Some(inlined_obj)) =
                        (map.get("description"), inlined.as_object_mut())
                    {
                        inlined_obj.insert("description".to_owned(), desc.clone());
                    }
                    return inlined;
                }
            }
        }
    }

    // Simplify `anyOf` / `oneOf` representing `Option<T>` (`[T, {"type": "null"}]`)
    for comb in ["anyOf", "oneOf"] {
        if let Some(arr) = map.get(comb).and_then(Value::as_array) {
            let non_null: Vec<&Value> = arr.iter().filter(|v| !is_null_schema(v)).collect();
            if non_null.len() == 1 && arr.len() == 2 {
                let mut inner = normalize_node(non_null[0], defs, visited);
                if let Some(inner_obj) = inner.as_object_mut() {
                    for (k, v) in map {
                        if k != comb && k != "title" && k != "$schema" {
                            inner_obj.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                }
                return inner;
            }
        }
    }

    let mut out = Map::new();
    for (k, v) in map {
        if matches!(k.as_str(), "$schema" | "title" | "$defs" | "definitions") {
            continue;
        }
        // Strip numeric `format` hints like "uint64"/"int64" that strict providers reject.
        if k == "format"
            && v.as_str().is_some_and(|f| {
                matches!(
                    f,
                    "uint"
                        | "uint8"
                        | "uint16"
                        | "uint32"
                        | "uint64"
                        | "int8"
                        | "int16"
                        | "int32"
                        | "int64"
                        | "float"
                        | "double"
                )
            })
        {
            continue;
        }
        if k == "type" {
            if let Some(arr) = v.as_array() {
                let non_null: Vec<&Value> =
                    arr.iter().filter(|t| t.as_str() != Some("null")).collect();
                if non_null.len() == 1 {
                    out.insert(k.clone(), non_null[0].clone());
                    continue;
                }
            }
        }
        let normalized_val = match k.as_str() {
            "properties" => {
                if let Some(props) = v.as_object() {
                    let mut new_props = Map::new();
                    for (pk, pv) in props {
                        new_props.insert(pk.clone(), normalize_node(pv, defs, visited));
                    }
                    Value::Object(new_props)
                } else {
                    v.clone()
                }
            }
            "items" | "additionalProperties" | "not" | "if" | "then" | "else" => {
                normalize_node(v, defs, visited)
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Some(arr) = v.as_array() {
                    Value::Array(
                        arr.iter()
                            .map(|item| normalize_node(item, defs, visited))
                            .collect(),
                    )
                } else {
                    v.clone()
                }
            }
            _ => v.clone(),
        };
        out.insert(k.clone(), normalized_val);
    }

    // Schemars sometimes emits `"minimum": 0` for unsigned integers even when no explicit range was
    // intended; keep explicit minimums, and normalize `enum`-only string schemas to include `"type": "string"`.
    if !out.contains_key("type") {
        if let Some(vals) = out.get("enum").and_then(Value::as_array) {
            if !vals.is_empty() && vals.iter().all(Value::is_string) {
                out.insert("type".to_owned(), Value::String("string".to_owned()));
            }
        }
    }

    Value::Object(out)
}

fn is_null_schema(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.get("type").and_then(Value::as_str) == Some("null"))
}

/// Validate `args` against `schema` and return an actionable, field-level error message on failure.
///
/// Optional properties explicitly passed as `null` are tolerated when not listed in `required`
/// (matching `serde_json` `Option<T>` behavior across LLM providers).
pub fn validate_args_detailed(schema: &Value, args: &Value) -> Result<(), String> {
    crate::schema::validate(schema).map_err(|e| format!("invalid tool schema: {e}"))?;

    // Build a view stripping explicit `null` values on optional top-level fields so models
    // that emit `{"path": "a.rs", "start_line": null}` succeed cleanly.
    let effective_args = strip_optional_nulls(schema, args);
    let candidate = effective_args.as_ref().unwrap_or(args);

    match crate::schema::is_valid(schema, candidate) {
        Ok(true) => Ok(()),
        Ok(false) => Err(describe_mismatch(schema, candidate, "")),
        Err(err) => Err(format!("schema evaluation error: {err}")),
    }
}

/// Return a cloned `args` with `null` values removed for non-required top-level properties,
/// or `None` if no stripping was needed.
pub(crate) fn strip_optional_nulls(schema: &Value, args: &Value) -> Option<Value> {
    let obj = args.as_object()?;
    let props = schema.get("properties").and_then(Value::as_object)?;
    let required: BTreeSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let has_optional_null = obj
        .iter()
        .any(|(k, v)| v.is_null() && props.contains_key(k) && !required.contains(k.as_str()));
    if !has_optional_null {
        return None;
    }

    let mut cleaned = obj.clone();
    cleaned
        .retain(|k, v| !(v.is_null() && props.contains_key(k) && !required.contains(k.as_str())));
    Some(Value::Object(cleaned))
}

fn describe_mismatch(schema: &Value, instance: &Value, path: &str) -> String {
    let loc = if path.is_empty() {
        "arguments".to_owned()
    } else {
        format!("field '{path}'")
    };
    let Some(map) = schema.as_object() else {
        return format!("{loc} do not match the declared tool schema");
    };

    if let Some(expected_ty) = map.get("type").and_then(Value::as_str) {
        if !matches_type(expected_ty, instance) {
            return format!(
                "{loc}: expected {expected_ty}, got {} (schema mismatch)",
                json_type_name(instance)
            );
        }
    }

    if let Some(const_val) = map.get("const") {
        if instance != const_val {
            return format!("{loc}: expected {const_val}, got {instance} (schema mismatch)");
        }
    }

    if let Some(enum_vals) = map.get("enum").and_then(Value::as_array) {
        if !enum_vals.iter().any(|v| v == instance) {
            let allowed: Vec<String> = enum_vals.iter().map(Value::to_string).collect();
            return format!(
                "{loc}: expected one of [{}], got {instance} (schema mismatch)",
                allowed.join(", ")
            );
        }
    }

    if let Some(s) = instance.as_str() {
        let len = s.chars().count();
        if let Some(min) = map.get("minLength").and_then(Value::as_u64) {
            if (len as u64) < min {
                return format!(
                    "{loc}: string length {len} is shorter than minimum {min} (schema mismatch)"
                );
            }
        }
        if let Some(max) = map.get("maxLength").and_then(Value::as_u64) {
            if (len as u64) > max {
                return format!(
                    "{loc}: string length {len} exceeds maximum {max} (schema mismatch)"
                );
            }
        }
    }

    if let Some(n) = instance.as_f64() {
        if let Some(min) = map.get("minimum").and_then(Value::as_f64) {
            if n < min {
                return format!("{loc}: value {instance} is below minimum {min} (schema mismatch)");
            }
        }
        if let Some(max) = map.get("maximum").and_then(Value::as_f64) {
            if n > max {
                return format!("{loc}: value {instance} exceeds maximum {max} (schema mismatch)");
            }
        }
    }

    if let Some(obj) = instance.as_object() {
        if let Some(req) = map.get("required").and_then(Value::as_array) {
            for r in req {
                if let Some(key) = r.as_str() {
                    if !obj.contains_key(key) {
                        let full = join_path(path, key);
                        return format!("missing required field '{full}' (schema mismatch)");
                    }
                }
            }
        }
        let props = map.get("properties").and_then(Value::as_object);
        let deny_extra = map.get("additionalProperties") == Some(&Value::Bool(false));
        for (k, v) in obj {
            let child_path = join_path(path, k);
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                if matches!(crate::schema::is_valid(prop_schema, v), Ok(false)) {
                    return describe_mismatch(prop_schema, v, &child_path);
                }
            } else if deny_extra {
                let allowed: Vec<&str> = props
                    .map(|p| p.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                return format!(
                    "unknown field '{child_path}' (allowed: [{}]; schema mismatch)",
                    allowed.join(", ")
                );
            }
        }
    }

    if let Some(arr) = instance.as_array() {
        if let Some(item_schema) = map.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                if matches!(crate::schema::is_valid(item_schema, item), Ok(false)) {
                    let elem_path = format!("{path}[{idx}]");
                    return describe_mismatch(item_schema, item, &elem_path);
                }
            }
        }
    }

    format!("{loc} do not match the declared tool schema")
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn matches_type(expected: &str, v: &Value) -> bool {
    match expected {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => {
            v.as_i64().is_some()
                || v.as_u64().is_some()
                || v.as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => true,
    }
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Render a compact one-line tool signature for non-native text prompts:
/// `- name(required: str, optional?: int) — Description`
pub fn format_tool_signature(name: &str, description: &str, schema: &Value) -> String {
    let mut params_str = String::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        let mut ordered_params: Vec<(&str, &Value, bool)> = Vec::new();
        let mut seen = BTreeSet::new();

        if let Some(req_arr) = schema.get("required").and_then(Value::as_array) {
            for req_val in req_arr {
                if let Some(req_name) = req_val.as_str() {
                    if let Some(prop_schema) = props.get(req_name) {
                        ordered_params.push((req_name, prop_schema, true));
                        seen.insert(req_name);
                    }
                }
            }
        }

        let mut optional_params: Vec<(&str, &Value)> = Vec::new();
        for (prop_name, prop_schema) in props {
            if !seen.contains(prop_name.as_str()) {
                optional_params.push((prop_name.as_str(), prop_schema));
            }
        }
        optional_params.sort_by_key(|&(k, _)| {
            let priority = match k {
                "pattern" | "query" => 0,
                "path" => 1,
                "start_line" => 2,
                "end_line" => 3,
                _ => 10,
            };
            (priority, k)
        });

        for (opt_name, opt_schema) in optional_params {
            ordered_params.push((opt_name, opt_schema, false));
        }

        let formatted_args: Vec<String> = ordered_params
            .into_iter()
            .map(|(p_name, p_schema, is_req)| {
                let type_str = format_param_type(p_schema);
                if is_req {
                    format!("{p_name}: {type_str}")
                } else {
                    format!("{p_name}?: {type_str}")
                }
            })
            .collect();

        params_str = formatted_args.join(", ");
    }

    let clean_desc = description.split_whitespace().collect::<Vec<_>>().join(" ");

    if clean_desc.is_empty() {
        format!("- {name}({params_str})")
    } else {
        format!("- {name}({params_str}) \u{2014} {clean_desc}")
    }
}

fn format_param_type(schema: &Value) -> String {
    if let Some(const_val) = schema.get("const") {
        if let Some(s) = const_val.as_str() {
            return format!("\"{s}\"");
        }
        return const_val.to_string();
    }

    if let Some(enum_vals) = schema.get("enum").and_then(Value::as_array) {
        if !enum_vals.is_empty() {
            return enum_vals
                .iter()
                .map(|v| {
                    if let Some(s) = v.as_str() {
                        format!("\"{s}\"")
                    } else {
                        v.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("|");
        }
    }

    // Handle nullable type arrays (e.g. from external MCP schemas)
    if let Some(type_arr) = schema.get("type").and_then(Value::as_array) {
        let non_null: Vec<&str> = type_arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|&t| t != "null")
            .collect();
        if non_null.len() == 1 {
            return format_primitive_type(non_null[0], schema);
        }
    }

    match schema.get("type").and_then(Value::as_str) {
        Some(ty) => format_primitive_type(ty, schema),
        None => {
            if let Some(subs) = schema
                .get("anyOf")
                .or_else(|| schema.get("oneOf"))
                .and_then(Value::as_array)
            {
                let non_null: Vec<&Value> = subs.iter().filter(|s| !is_null_schema(s)).collect();
                if non_null.len() == 1 {
                    return format_param_type(non_null[0]);
                }
            }
            "any".to_owned()
        }
    }
}

fn format_primitive_type(ty: &str, schema: &Value) -> String {
    match ty {
        "string" => "str".to_owned(),
        "integer" => "int".to_owned(),
        "number" => "num".to_owned(),
        "boolean" => "bool".to_owned(),
        "object" => "obj".to_owned(),
        "array" => {
            if let Some(items) = schema.get("items") {
                format!("list[{}]", format_param_type(items))
            } else {
                "list".to_owned()
            }
        }
        _ => "any".to_owned(),
    }
}
