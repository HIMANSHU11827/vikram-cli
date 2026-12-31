//! JSON Schema validator used at the tool boundary.
//!
//! Supports the dependency-free subset tool schemas use: boolean schemas,
//! `type`, `enum`, `const`, `required`, `properties`, `additionalProperties`,
//! `minProperties`, `maxProperties`, `propertyNames`, `dependentRequired`,
//! `dependentSchemas`, draft-07 `dependencies`, `items`, `prefixItems`,
//! `additionalItems`, `minItems`, `maxItems`, `uniqueItems`, `contains`,
//! `minContains`, `maxContains`, numeric bounds (including boolean draft-04
//! `exclusiveMinimum`/`exclusiveMaximum`), `multipleOf`, string length bounds,
//! `allOf`/`anyOf`/`oneOf`/`not`, and `if`/`then`/`else`.
//!
//! Keywords requiring regex or reference resolution (`pattern`,
//! `patternProperties`, `format`, `$ref`/`$defs`, `unevaluated*`) are intentionally
//! unsupported and ignored.

use serde_json::Value;

/// Validates `instance` against `schema`. Returns a short reason on failure.
pub fn validate(schema: &Value, instance: &Value) -> Result<(), String> {
    validate_at(schema, instance, "$")
}

fn validate_at(schema: &Value, instance: &Value, path: &str) -> Result<(), String> {
    match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return Err(format!("{path}: value is not allowed by false schema")),
        Value::Object(_) => {}
        _ => return Ok(()),
    }
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(expected) = obj.get("type") {
        let ok = match expected {
            Value::String(kind) => type_matches(kind, instance),
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| type_matches(kind, instance)),
            _ => true,
        };
        if !ok {
            return Err(format!(
                "{path}: expected type {}, got {}",
                expected,
                json_type(instance)
            ));
        }
    }

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|v| json_equal(v, instance))
    {
        return Err(format!(
            "{path}: value is not one of the allowed enum values"
        ));
    }
    if let Some(const_val) = obj.get("const")
        && !json_equal(const_val, instance)
    {
        return Err(format!("{path}: value does not match const"));
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_at(sub, instance, path)?;
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let ok = any_of
            .iter()
            .any(|s| validate_at(s, instance, path).is_ok());
        if !ok {
            return Err(format!("{path}: value does not match anyOf"));
        }
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|s| validate_at(s, instance, path).is_ok())
            .count();
        if matches != 1 {
            return Err(format!("{path}: value must match exactly one of oneOf"));
        }
    }
    if let Some(not_schema) = obj.get("not")
        && validate_at(not_schema, instance, path).is_ok()
    {
        return Err(format!("{path}: value must not match `not` schema"));
    }
    if let Some(if_schema) = obj.get("if") {
        if validate_at(if_schema, instance, path).is_ok() {
            if let Some(then_schema) = obj.get("then") {
                validate_at(then_schema, instance, path)?;
            }
        } else if let Some(else_schema) = obj.get("else") {
            validate_at(else_schema, instance, path)?;
        }
    }

    match instance {
        Value::Object(map) => {
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        return Err(format!("{path}: missing required field `{key}`"));
                    }
                }
            }
            if let Some(min) = obj.get("minProperties").and_then(Value::as_u64)
                && (map.len() as u64) < min
            {
                return Err(format!("{path}: object needs at least {min} properties"));
            }
            if let Some(max) = obj.get("maxProperties").and_then(Value::as_u64)
                && (map.len() as u64) > max
            {
                return Err(format!("{path}: object allows at most {max} properties"));
            }
            if let Some(name_schema) = obj.get("propertyNames") {
                for key in map.keys() {
                    validate_at(
                        name_schema,
                        &Value::String(key.clone()),
                        &format!("{path}.{key}"),
                    )?;
                }
            }
            if let Some(dependent_required) =
                obj.get("dependentRequired").and_then(Value::as_object)
            {
                for (key, deps) in dependent_required {
                    if map.contains_key(key)
                        && let Some(deps) = deps.as_array()
                    {
                        for dep in deps.iter().filter_map(Value::as_str) {
                            if !map.contains_key(dep) {
                                return Err(format!(
                                    "{path}: field `{key}` requires field `{dep}`"
                                ));
                            }
                        }
                    }
                }
            }
            if let Some(dependent_schemas) = obj.get("dependentSchemas").and_then(Value::as_object)
            {
                for (key, subschema) in dependent_schemas {
                    if map.contains_key(key) {
                        validate_at(subschema, instance, path)?;
                    }
                }
            }
            if let Some(dependencies) = obj.get("dependencies").and_then(Value::as_object) {
                for (key, dep) in dependencies {
                    if !map.contains_key(key) {
                        continue;
                    }
                    match dep {
                        Value::Array(deps) => {
                            for required in deps.iter().filter_map(Value::as_str) {
                                if !map.contains_key(required) {
                                    return Err(format!(
                                        "{path}: field `{key}` requires field `{required}`"
                                    ));
                                }
                            }
                        }
                        Value::Bool(_) | Value::Object(_) => {
                            validate_at(dep, instance, path)?;
                        }
                        _ => {}
                    }
                }
            }
            let props = obj.get("properties").and_then(Value::as_object);
            let additional = obj.get("additionalProperties");
            for (key, value) in map {
                let child_path = format!("{path}.{key}");
                if let Some(subschema) = props.and_then(|p| p.get(key)) {
                    validate_at(subschema, value, &child_path)?;
                } else if let Some(extra) = additional {
                    match extra {
                        Value::Bool(false) => {
                            return Err(format!("{path}: additional field `{key}` is not allowed"));
                        }
                        Value::Bool(true) => {}
                        Value::Object(_) => {
                            validate_at(extra, value, &child_path)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                return Err(format!("{path}: array needs at least {min} items"));
            }
            if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                return Err(format!("{path}: array allows at most {max} items"));
            }
            if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                for (i, a) in items.iter().enumerate() {
                    for b in items.iter().skip(i + 1) {
                        if json_equal(a, b) {
                            return Err(format!("{path}: array items must be unique"));
                        }
                    }
                }
            }
            if let Some(prefix) = obj.get("prefixItems").and_then(Value::as_array) {
                for (idx, subschema) in prefix.iter().enumerate() {
                    if let Some(item) = items.get(idx) {
                        validate_at(subschema, item, &format!("{path}[{idx}]"))?;
                    }
                }
                if let Some(item_schema) = obj.get("items") {
                    for (idx, item) in items.iter().enumerate().skip(prefix.len()) {
                        validate_at(item_schema, item, &format!("{path}[{idx}]"))?;
                    }
                }
            } else if let Some(item_schema) = obj.get("items") {
                if let Some(tuple) = item_schema.as_array() {
                    for (idx, subschema) in tuple.iter().enumerate() {
                        if let Some(item) = items.get(idx) {
                            validate_at(subschema, item, &format!("{path}[{idx}]"))?;
                        }
                    }
                    if items.len() > tuple.len()
                        && let Some(additional_items) = obj.get("additionalItems")
                    {
                        for (idx, item) in items.iter().enumerate().skip(tuple.len()) {
                            validate_at(additional_items, item, &format!("{path}[{idx}]"))?;
                        }
                    }
                } else {
                    for (idx, item) in items.iter().enumerate() {
                        validate_at(item_schema, item, &format!("{path}[{idx}]"))?;
                    }
                }
            }
            if let Some(contains_schema) = obj.get("contains") {
                let matches = items
                    .iter()
                    .enumerate()
                    .filter(|(idx, item)| {
                        validate_at(contains_schema, item, &format!("{path}[{idx}]")).is_ok()
                    })
                    .count() as u64;
                let min_contains = obj.get("minContains").and_then(Value::as_u64).unwrap_or(1);
                if matches < min_contains {
                    return Err(format!(
                        "{path}: array must contain at least {min_contains} matching item(s)"
                    ));
                }
                if let Some(max_contains) = obj.get("maxContains").and_then(Value::as_u64)
                    && matches > max_contains
                {
                    return Err(format!(
                        "{path}: array must contain at most {max_contains} matching item(s)"
                    ));
                }
            }
        }
        Value::String(s) => {
            let len = s.chars().count() as u64;
            if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
                && len < min
            {
                return Err(format!("{path}: string is shorter than {min}"));
            }
            if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
                && len > max
            {
                return Err(format!("{path}: string is longer than {max}"));
            }
        }
        Value::Number(n) => {
            let Some(v) = n.as_f64() else {
                return Ok(());
            };
            if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
                && v < min
            {
                return Err(format!("{path}: number is below minimum {min}"));
            }
            if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
                && v > max
            {
                return Err(format!("{path}: number is above maximum {max}"));
            }
            match obj.get("exclusiveMinimum") {
                Some(Value::Number(limit)) => {
                    if let Some(limit) = limit.as_f64()
                        && v <= limit
                    {
                        return Err(format!("{path}: number must be greater than {limit}"));
                    }
                }
                Some(Value::Bool(true)) => {
                    if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
                        && v <= min
                    {
                        return Err(format!("{path}: number must be greater than {min}"));
                    }
                }
                _ => {}
            }
            match obj.get("exclusiveMaximum") {
                Some(Value::Number(limit)) => {
                    if let Some(limit) = limit.as_f64()
                        && v >= limit
                    {
                        return Err(format!("{path}: number must be less than {limit}"));
                    }
                }
                Some(Value::Bool(true)) => {
                    if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
                        && v >= max
                    {
                        return Err(format!("{path}: number must be less than {max}"));
                    }
                }
                _ => {}
            }
            if let Some(divisor) = obj.get("multipleOf").and_then(Value::as_f64)
                && divisor > 0.0
                && divisor.is_finite()
            {
                let quotient = v / divisor;
                let tolerance = 1e-9 * quotient.abs().max(1.0);
                if (quotient - quotient.round()).abs() > tolerance {
                    return Err(format!("{path}: number is not a multiple of {divisor}"));
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn json_equal(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
        (Value::Array(xa), Value::Array(yb)) => {
            xa.len() == yb.len() && xa.iter().zip(yb).all(|(x, y)| json_equal(x, y))
        }
        (Value::Object(xo), Value::Object(yo)) => {
            xo.len() == yo.len()
                && xo
                    .iter()
                    .all(|(k, v)| yo.get(k).is_some_and(|ov| json_equal(v, ov)))
        }
        _ => false,
    }
}

fn type_matches(kind: &str, instance: &Value) -> bool {
    match kind {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => {
            instance.is_i64()
                || instance.is_u64()
                || instance
                    .as_f64()
                    .is_some_and(|v| v.fract() == 0.0 && v.is_finite())
        }
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        _ => true,
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_objects_required_types_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": { "name": { "type": "string", "minLength": 1 }, "n": { "type": "integer", "minimum": 0 } },
            "required": ["name"],
            "additionalProperties": false
        });
        assert!(validate(&schema, &json!({"name": "a", "n": 2})).is_ok());
        assert!(validate(&schema, &json!({"n": 2})).is_err());
        assert!(validate(&schema, &json!({"name": ""})).is_err());
        assert!(validate(&schema, &json!({"name": "a", "n": 1.5})).is_err());
        assert!(validate(&schema, &json!({"name": "a", "extra": true})).is_err());
    }

    #[test]
    fn validates_arrays_enum_and_any_of() {
        let schema = json!({
            "type": "object",
            "properties": {
                "items": { "type": "array", "items": { "type": "string" } },
                "mode": { "enum": ["a", "b"] },
                "x": { "anyOf": [{ "type": "string" }, { "type": "integer" }] }
            }
        });
        assert!(validate(&schema, &json!({"items": ["a"], "mode": "b", "x": 3})).is_ok());
        assert!(validate(&schema, &json!({"items": [1]})).is_err());
        assert!(validate(&schema, &json!({"mode": "c"})).is_err());
        assert!(validate(&schema, &json!({"x": false})).is_err());
    }

    #[test]
    fn boolean_schemas_accept_or_reject_everything() {
        assert!(validate(&json!(true), &json!({"anything": 1})).is_ok());
        assert!(validate(&json!(false), &json!(null)).is_err());
        let schema = json!({
            "type": "object",
            "properties": {
                "allowed": true,
                "forbidden": false
            }
        });
        assert!(validate(&schema, &json!({"allowed": [1, 2]})).is_ok());
        assert!(validate(&schema, &json!({"forbidden": 1})).is_err());
    }

    #[test]
    fn combinator_and_conditional_keywords() {
        let all_of = json!({"allOf": [
            {"type": "integer", "minimum": 1},
            {"maximum": 10}
        ]});
        assert!(validate(&all_of, &json!(5)).is_ok());
        assert!(validate(&all_of, &json!(11)).is_err());
        assert!(validate(&all_of, &json!(0)).is_err());

        let one_of = json!({"oneOf": [
            {"type": "integer"},
            {"minimum": 0}
        ]});
        assert!(validate(&one_of, &json!(5)).is_err());
        assert!(validate(&one_of, &json!(-1)).is_ok());

        let not_schema = json!({"not": {"type": "string"}});
        assert!(validate(&not_schema, &json!(1)).is_ok());
        assert!(validate(&not_schema, &json!("x")).is_err());

        let conditional = json!({
            "type": "object",
            "if": {"properties": {"kind": {"const": "a"}}, "required": ["kind"]},
            "then": {"required": ["a_value"]},
            "else": {"required": ["b_value"]}
        });
        assert!(validate(&conditional, &json!({"kind": "a", "a_value": 1})).is_ok());
        assert!(validate(&conditional, &json!({"kind": "a"})).is_err());
        assert!(validate(&conditional, &json!({"kind": "b", "b_value": 1})).is_ok());
        assert!(validate(&conditional, &json!({"kind": "b"})).is_err());
        assert!(validate(&conditional, &json!({"kind": "a", "b_value": 1})).is_err());
    }

    #[test]
    fn object_dependency_size_and_property_names() {
        let size_schema = json!({"type": "object", "minProperties": 1, "maxProperties": 2});
        assert!(validate(&size_schema, &json!({"a": 1})).is_ok());
        assert!(validate(&size_schema, &json!({})).is_err());
        assert!(validate(&size_schema, &json!({"a": 1, "b": 2, "c": 3})).is_err());

        let names = json!({"type": "object", "propertyNames": {"minLength": 1, "maxLength": 3}});
        assert!(validate(&names, &json!({"abc": 1})).is_ok());
        assert!(validate(&names, &json!({"abcd": 1})).is_err());

        let dep_required = json!({"dependentRequired": {"credit_card": ["billing_address"]}});
        assert!(
            validate(
                &dep_required,
                &json!({"credit_card": "x", "billing_address": "y"})
            )
            .is_ok()
        );
        assert!(validate(&dep_required, &json!({"credit_card": "x"})).is_err());
        assert!(validate(&dep_required, &json!({"other": 1})).is_ok());

        let dep_schema = json!({"dependentSchemas": {"a": {"required": ["b"]}}});
        assert!(validate(&dep_schema, &json!({"a": 1, "b": 2})).is_ok());
        assert!(validate(&dep_schema, &json!({"a": 1})).is_err());

        let draft_dependencies = json!({"dependencies": {
            "arr": ["x", "y"],
            "obj": {"required": ["z"], "properties": {"z": {"type": "integer"}}}
        }});
        assert!(validate(&draft_dependencies, &json!({"arr": 1, "x": 1, "y": 1})).is_ok());
        assert!(validate(&draft_dependencies, &json!({"arr": 1, "x": 1})).is_err());
        assert!(validate(&draft_dependencies, &json!({"obj": 1, "z": 2})).is_ok());
        assert!(validate(&draft_dependencies, &json!({"obj": 1, "z": "no"})).is_err());
        assert!(validate(&draft_dependencies, &json!({"obj": 1})).is_err());
    }

    #[test]
    fn array_uniqueness_contains_and_tuple_shapes() {
        let unique = json!({"type": "array", "uniqueItems": true});
        assert!(validate(&unique, &json!([1, 2, 3])).is_ok());
        assert!(validate(&unique, &json!([1, 2, 1])).is_err());
        assert!(validate(&unique, &json!([1, 1.0])).is_err());
        assert!(validate(&unique, &json!([{"a": 1}, {"a": 1}])).is_err());
        assert!(validate(&unique, &json!([{"a": 1}, {"a": 2}])).is_ok());

        let contains = json!({"type": "array", "contains": {"type": "integer"}, "minContains": 2});
        assert!(validate(&contains, &json!([1, "a", 2])).is_ok());
        assert!(validate(&contains, &json!([1, "a"])).is_err());

        let contains_bounded = json!({
            "type": "array",
            "contains": {"type": "integer"},
            "minContains": 1,
            "maxContains": 2
        });
        assert!(validate(&contains_bounded, &json!([1, 2, "a"])).is_ok());
        assert!(validate(&contains_bounded, &json!([1, 2, 3])).is_err());
        assert!(validate(&contains_bounded, &json!(["a"])).is_err());

        let prefix = json!({
            "type": "array",
            "prefixItems": [{"type": "string"}, {"type": "integer"}],
            "items": false
        });
        assert!(validate(&prefix, &json!(["a", 1])).is_ok());
        assert!(validate(&prefix, &json!(["a", 1, "extra"])).is_err());
        assert!(validate(&prefix, &json!([1, 1])).is_err());

        let prefix_rest = json!({
            "type": "array",
            "prefixItems": [{"type": "string"}],
            "items": {"type": "integer"}
        });
        assert!(validate(&prefix_rest, &json!(["a", 1, 2])).is_ok());
        assert!(validate(&prefix_rest, &json!(["a", "b"])).is_err());

        let tuple = json!({
            "type": "array",
            "items": [{"type": "string"}, {"type": "integer"}],
            "additionalItems": false
        });
        assert!(validate(&tuple, &json!(["a", 1])).is_ok());
        assert!(validate(&tuple, &json!(["a", 1, true])).is_err());
        assert!(validate(&tuple, &json!(["a", "b"])).is_err());

        let tuple_rest = json!({
            "type": "array",
            "items": [{"type": "string"}],
            "additionalItems": {"type": "integer"}
        });
        assert!(validate(&tuple_rest, &json!(["a", 1, 2])).is_ok());
        assert!(validate(&tuple_rest, &json!(["a", "b"])).is_err());
    }

    #[test]
    fn numeric_exclusive_multiple_of_and_json_equality() {
        let exclusive = json!({"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 10});
        assert!(validate(&exclusive, &json!(5)).is_ok());
        assert!(validate(&exclusive, &json!(0)).is_err());
        assert!(validate(&exclusive, &json!(10)).is_err());

        let draft04 =
            json!({"minimum": 1, "exclusiveMinimum": true, "maximum": 5, "exclusiveMaximum": true});
        assert!(validate(&draft04, &json!(3)).is_ok());
        assert!(validate(&draft04, &json!(1)).is_err());
        assert!(validate(&draft04, &json!(5)).is_err());

        let step = json!({"type": "number", "multipleOf": 0.1});
        assert!(validate(&step, &json!(0.3)).is_ok());
        assert!(validate(&step, &json!(0.35)).is_err());
        let ints = json!({"type": "integer", "multipleOf": 5});
        assert!(validate(&ints, &json!(15)).is_ok());
        assert!(validate(&ints, &json!(7)).is_err());

        assert!(validate(&json!({"const": 1}), &json!(1.0)).is_ok());
        assert!(validate(&json!({"enum": [1]}), &json!(1.0)).is_ok());
        assert!(validate(&json!({"const": {"a": [1, 2]}}), &json!({"a": [1, 2]})).is_ok());
        assert!(validate(&json!({"const": {"a": [1, 2]}}), &json!({"a": [2, 1]})).is_err());
    }
}
