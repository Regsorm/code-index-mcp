//! Проверка аргументов вызова до выполнения инструмента (#210).
//!
//! Неверное значение не должно превращаться в «ничего не нашлось»: инструменты
//! расширений читают аргументы из JSON сами, а `limit: 0` и незакрытую маску
//! молча принимает SQL.

use serde_json::{Map, Value};

/// Как значение названо в тексте ошибки: не длиннее 60 знаков.
pub(super) fn shown(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

fn check_value(name: &str, spec: &Value, value: &Value) -> Result<(), String> {
    let expected = match spec["type"].as_str() {
        Some("string") if !value.is_string() => "строка",
        Some("integer") if !value.is_i64() && !value.is_u64() => "целое число",
        Some("boolean") if !value.is_boolean() => "true или false",
        Some("array") if !value.is_array() => "список",
        _ => "",
    };
    if !expected.is_empty() {
        return Err(format!(
            "параметр '{name}': ожидается {expected}, передано {}",
            shown(value)
        ));
    }
    if let Some(allowed) = spec["enum"].as_array() {
        if !allowed.contains(value) {
            let allowed: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
            return Err(format!(
                "параметр '{name}': неизвестное значение {}. Допустимые значения: {}",
                shown(value),
                allowed.join(", ")
            ));
        }
    }
    if let (Some(min), Some(number)) = (spec["minimum"].as_i64(), value.as_i64()) {
        if number < min {
            return Err(format!("{name} должен быть от {min}, передано {number}"));
        }
    }
    if let (Some(items), Some(spec)) = (value.as_array(), spec.get("items")) {
        for item in items {
            check_value(name, spec, item)?;
        }
    }
    Ok(())
}

/// Сверить аргументы инструмента расширения с его схемой: тип, перечень
/// значений, нижняя граница числа. `null` — параметр не передан, лишние ключи
/// называет `unknown_params`, число выше предела инструмент приводит к пределу.
pub(super) fn check_schema(schema: &Value, args: &Map<String, Value>) -> Result<(), String> {
    for (name, value) in args {
        if let (false, Some(spec)) = (value.is_null(), schema["properties"].get(name)) {
            check_value(name, spec, value)?;
        }
    }
    Ok(())
}

/// Первый аргумент, который не подходит схеме, и текст ошибки. В отличие от
/// [`check_schema`] понимает `"type": ["integer", "null"]` схем ядра. Вызов не
/// останавливает: по ней `run` называет поле в уже полученном отказе.
pub(super) fn first_mismatch(
    schema: &Map<String, Value>,
    args: &Map<String, Value>,
) -> Option<(String, String)> {
    args.iter().find_map(|(name, value)| {
        let mut spec = schema.get("properties")?.get(name)?.clone();
        if value.is_null() {
            return None;
        }
        if let Some(types) = spec["type"].as_array() {
            let mut types = types.iter().filter(|t| *t != "null");
            let only = types.next().cloned().unwrap_or_default();
            spec["type"] = if types.next().is_none() {
                only
            } else {
                Value::Null
            };
        }
        let error = check_value(name, &spec, value).err()?;
        Some((name.clone(), error))
    })
}

/// Отрицательных значений нет ни у одного параметра: это пределы, глубины, смещения
/// и номера. Без проверки такое число молча заменялось умолчанием или нижней
/// границей. Ключи не из схемы (`unknown`) называет `unknown_params`.
pub(super) fn check_negative(args: &Map<String, Value>, unknown: &[String]) -> Result<(), String> {
    for (name, value) in args {
        if value.as_i64().is_some_and(|number| number < 0) && !unknown.contains(name) {
            return Err(format!(
                "параметр '{name}' не может быть отрицательным, передано {value}. \
                 Укажите число от 0 или не передавайте параметр: действует значение по \
                 умолчанию.{}",
                match name.as_str() {
                    "limit" | "max_response_bytes" =>
                        " Нужен ответ побольше — передайте большое число, например 1000000: \
                         сервер применит свой потолок. Остаток забирается страницами, готовый \
                         вызов следующей — в page.next_call",
                    _ => "",
                }
            ));
        }
    }
    Ok(())
}

/// Привести аргументы к виду, в котором их сравнивает индекс: язык — в нижнем
/// регистре.
pub(super) fn normalize(args: &mut Map<String, Value>) {
    if let Some(Value::String(language)) = args.get_mut("language") {
        *language = language.trim().to_lowercase();
    }
}

/// Проверки, общие для инструментов ядра: `limit` от 1, маски путей разбираются,
/// направление дерева вызовов — из известных.
pub(super) fn check_core(tool: &str, args: &Map<String, Value>) -> Result<(), String> {
    // У инструментов git своя проверка числа с тем же смыслом.
    if !tool.starts_with("git_") && args.get("limit").and_then(Value::as_u64) == Some(0) {
        return Err("limit должен быть от 1, передано 0".to_string());
    }
    let mut masks = vec!["path_glob", "glob", "callee_path_glob"];
    if tool == "list_files" {
        masks.push("pattern");
    }
    for key in masks {
        if let Some(mask) = args.get(key).and_then(Value::as_str) {
            super::tools::build_path_matcher(mask).map_err(|e| format!("{key}: {e}"))?;
        }
    }
    if tool == "get_call_tree" {
        const DIRECTIONS: [&str; 4] = ["callees", "down", "callers", "up"];
        if let Some(value) = args.get("direction").and_then(Value::as_str) {
            if !value.is_empty() && !DIRECTIONS.contains(&value) {
                return Err(format!(
                    "параметр 'direction': неизвестное значение \"{value}\". Допустимые значения: {}",
                    DIRECTIONS.join(", ")
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn аргументы_сверяются_со_схемой() {
        let schema = json!({"type": "object", "properties": {
            "object": {"type": "string"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 10},
            "deep": {"type": "boolean"},
            "direction": {"type": "string", "enum": ["in", "out"]},
            "sections": {"type": "array", "items": {"type": "string", "enum": ["a", "b"]}},
            "params": {"type": "array", "items": {}},
        }});
        let check = |value| check_schema(&schema, &args(value));
        for ok in [
            json!({"object": "X", "limit": 1, "deep": false, "direction": "in", "sections": ["a"]}),
            // Сверх предела — приводится самим инструментом, `null` — не передан.
            json!({"limit": 1000, "object": null, "sections": [], "params": [1, "x", null]}),
            // Неизвестный ключ — забота `unknown_params`.
            json!({"чужой": {"x": 1}}),
        ] {
            assert_eq!(check(ok.clone()), Ok(()), "{ok}");
        }
        for (bad, text) in [
            (json!({"limit": "1"}), "параметр 'limit': ожидается целое число, передано \"1\""),
            (json!({"limit": 1.5}), "параметр 'limit': ожидается целое число, передано 1.5"),
            (json!({"limit": 0}), "limit должен быть от 1, передано 0"),
            (json!({"limit": -5}), "limit должен быть от 1, передано -5"),
            (json!({"deep": "true"}), "параметр 'deep': ожидается true или false, передано \"true\""),
            (json!({"object": ["X"]}), "параметр 'object': ожидается строка, передано [\"X\"]"),
            (json!({"sections": "a"}), "параметр 'sections': ожидается список, передано \"a\""),
            (
                json!({"sections": ["a", "c"]}),
                "параметр 'sections': неизвестное значение \"c\". Допустимые значения: a, b",
            ),
            (
                json!({"direction": "incoming"}),
                "параметр 'direction': неизвестное значение \"incoming\". Допустимые значения: in, out",
            ),
        ] {
            assert_eq!(check(bad), Err(text.to_string()));
        }
        assert!(
            check(json!({"limit": "ж".repeat(500)}))
                .unwrap_err()
                .chars()
                .count()
                < 130
        );
    }

    #[test]
    fn отрицательное_число_называется_если_ключ_есть_в_схеме() {
        let check = |value| check_negative(&args(value), &["чужой".to_string()]);
        assert_eq!(
            check(json!({"root": "f", "depth": -5})),
            Err(
                "параметр 'depth' не может быть отрицательным, передано -5. Укажите число \
                 от 0 или не передавайте параметр: действует значение по умолчанию."
                    .to_string()
            )
        );
        for ok in [
            json!({"depth": 0, "limit": 5, "file_id": null, "query": "-5"}),
            json!({"чужой": -5}),
            // Значения для `?1` в `bsl_sql` - данные, а не параметр инструмента.
            json!({"params": [-5]}),
        ] {
            assert_eq!(check(ok.clone()), Ok(()), "{ok}");
        }
    }

    #[test]
    fn ошибочные_аргументы_ядра_называются() {
        for (tool, bad) in [
            ("search_function", json!({"limit": 0})),
            ("grep_code", json!({"path_glob": "src/["})),
            ("grep_body", json!({"glob": "src/{a,b"})),
            ("list_files", json!({"pattern": "src/["})),
            ("get_callers", json!({"callee_path_glob": "["})),
            ("get_call_tree", json!({"direction": "sideways"})),
        ] {
            assert!(
                check_core(tool, &args(bad.clone())).is_err(),
                "{tool} {bad}"
            );
        }
        for (tool, ok) in [
            (
                "search_function",
                json!({"limit": 1, "path_glob": "**/*.{rs,toml}"}),
            ),
            // В поиске по коду `pattern` — выражение, а не маска.
            ("grep_code", json!({"pattern": "src/["})),
            ("get_call_tree", json!({"direction": "up"})),
            ("get_call_tree", json!({"direction": ""})),
        ] {
            assert_eq!(check_core(tool, &args(ok.clone())), Ok(()), "{tool} {ok}");
        }
    }
}
