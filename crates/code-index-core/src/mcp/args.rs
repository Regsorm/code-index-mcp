//! Проверка аргументов вызова до выполнения инструмента (#210).
//!
//! Неверное значение не должно превращаться в «ничего не нашлось»: инструменты
//! расширений читают аргументы из JSON сами, а `limit: 0` и незакрытую маску
//! молча принимает SQL.

use serde_json::{json, Map, Value};

/// Как значение названо в тексте ошибки: не длиннее 60 знаков.
fn shown(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// Неверный параметр вызова: текст для чтения и те же сведения полями.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Problem {
    param: String,
    text: String,
    expected: Option<String>,
    got: Option<String>,
}

impl Problem {
    fn new(param: &str, text: String) -> Self {
        Self {
            param: param.to_string(),
            text,
            expected: None,
            got: None,
        }
    }

    fn with(mut self, expected: String, got: &Value) -> Self {
        self.expected = Some(expected);
        self.got = Some(shown(got));
        self
    }
}

/// Один ответ на все неверные параметры вызова: `error` — текст, `invalid_params` —
/// имя параметра, что ожидалось и что пришло. Названы сразу все, чтобы вызов
/// исправлялся за один раз.
pub(super) fn refusal(problems: &[Problem]) -> Value {
    let text: Vec<&str> = problems.iter().map(|p| p.text.as_str()).collect();
    let params: Vec<Value> = problems
        .iter()
        .map(|p| {
            let mut item = json!({"param": p.param});
            if let Some(expected) = &p.expected {
                item["expected"] = json!(expected);
            }
            if let Some(got) = &p.got {
                item["got"] = json!(got);
            }
            item
        })
        .collect();
    json!({"error": text.join("; "), "invalid_params": params})
}

/// Параметры, у которых пустое значение — ответ, а не пропуск: так написано в их
/// описании. Остальные пустые необязательные параметры считаются не переданными.
const BLANK_HAS_MEANING: [(&str, &str); 1] = [
    // Пустая строка — обработчики самой формы.
    ("get_form_handlers", "element"),
];

/// Запасные имена обязательного параметра: пустое основное имя уступает им.
const ALIASES: [(&str, &[&str]); 2] = [
    ("name", &["symbol", "query"]),
    ("function_name", &["name", "symbol"]),
];

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// Что убрано из вызова как пустое.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Blanks {
    /// Пустые параметры, кроме `null`: их называет ответ.
    pub names: Vec<String>,
    /// Все убранные ключи вместе с `null`.
    dropped: Vec<String>,
}

/// Убрать пустые параметры (#258, #267). Модель заполняет необязательные поля пустой
/// строкой, списком или структурой, и это значит «не задан», а не отбор, под который
/// ничего не подходит. Пустой обязательный параметр тоже убирается, отказ о нём даёт
/// [`check_required`].
pub(super) fn drop_blank(tool: &str, schema: &Value, args: &mut Map<String, Value>) -> Blanks {
    let mut blanks = Blanks::default();
    let known = &schema["properties"];
    args.retain(|name, value| {
        // Пробелы в критерии поиска по тексту — сам критерий.
        let searched = tool.starts_with("grep_")
            && matches!(name.as_str(), "pattern" | "regex" | "query")
            && value.as_str().is_some_and(|text| !text.is_empty());
        if known.get(name).is_none()
            || !is_blank(value)
            || searched
            || value.is_string() && BLANK_HAS_MEANING.contains(&(tool, name.as_str()))
        {
            return true;
        }
        if !value.is_null() {
            blanks.names.push(name.clone());
        }
        blanks.dropped.push(name.clone());
        false
    });
    blanks.names.sort();
    blanks
}

/// Обязательный параметр пришёл пустым: отказ с описанием того, что нужно, иначе
/// пустое имя искалось бы как настоящее и ответ читался бы как «такого нет».
pub(super) fn check_required(
    schema: &Value,
    args: &Map<String, Value>,
    blanks: &Blanks,
) -> Vec<Problem> {
    let required = schema["required"].as_array().into_iter().flatten();
    required
        .filter_map(Value::as_str)
        .filter(|name| *name != "repo" && blanks.dropped.iter().any(|dropped| dropped == name))
        .filter(|name| {
            let aliases = ALIASES.iter().find(|(main, _)| main == name);
            !args.contains_key(*name)
                && !aliases.is_some_and(|(_, keys)| keys.iter().any(|key| args.contains_key(*key)))
        })
        .map(|name| {
            let about = schema["properties"][name]["description"]
                .as_str()
                .unwrap_or_default();
            let about = about.split(['\n', '.']).next().unwrap_or_default().trim();
            let mut text = format!("обязательный параметр '{name}' пуст");
            if !about.is_empty() {
                text += &format!(", нужно значение: {about}");
            }
            Problem::new(name, text)
        })
        .collect()
}

/// Типы параметра по схеме: `"string"` у инструментов 1С, `["string", "null"]` у ядра.
fn types(spec: &Value) -> Vec<&str> {
    let named = match &spec["type"] {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    named.into_iter().filter(|name| *name != "null").collect()
}

fn check_value(name: &str, spec: &Value, value: &Value) -> Result<(), Problem> {
    let types = types(spec);
    let fits = |kind: &&str| match *kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    };
    if !types.is_empty() && !types.iter().any(fits) {
        let expected: Vec<&str> = types
            .iter()
            .map(|kind| match *kind {
                "string" => "строка",
                "integer" => "целое число",
                "number" => "число",
                "boolean" => "true или false",
                "array" => "список",
                _ => "структура",
            })
            .collect();
        let expected = expected.join(" или ");
        return Err(Problem::new(
            name,
            format!(
                "параметр '{name}': ожидается {expected}, передано {} — неверный тип",
                shown(value)
            ),
        )
        .with(expected, value));
    }
    if value.as_str().is_some_and(|text| text.contains('\0')) {
        return Err(Problem::new(
            name,
            format!("параметр '{name}' содержит нулевой знак (\\u0000): такого в коде и именах не бывает, уберите его"),
        )
        .with("строка без нулевого знака".to_string(), value));
    }
    if let Some(allowed) = spec["enum"].as_array() {
        if !allowed.contains(value) {
            let allowed: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
            let allowed = allowed.join(", ");
            return Err(Problem::new(
                name,
                format!(
                    "параметр '{name}': неизвестное значение {}. Допустимые значения: {allowed}",
                    shown(value)
                ),
            )
            .with(allowed, value));
        }
    }
    if let (Some(min), Some(number)) = (spec["minimum"].as_i64(), value.as_i64()) {
        if number < min {
            return Err(Problem::new(
                name,
                format!("{name} должен быть от {min}, передано {number}"),
            )
            .with(format!("число от {min}"), value));
        }
    }
    if let (Some(items), Some(spec)) = (value.as_array(), spec.get("items")) {
        for item in items {
            check_value(name, spec, item)?;
        }
    }
    Ok(())
}

/// Сверить аргументы инструмента с его схемой: тип, перечень значений, нижняя граница
/// числа, содержимое списков. Лишние ключи называет `unknown_params`, число выше
/// предела инструмент приводит к пределу. Набор `repos` разбирает
/// `multi_repo::resolve_repo_selector`: его отказ перечисляет доступные алиасы.
pub(super) fn check_schema(schema: &Value, args: &Map<String, Value>) -> Vec<Problem> {
    args.iter()
        .filter(|(name, value)| !value.is_null() && name.as_str() != "repos")
        .filter_map(|(name, value)| {
            let spec = schema["properties"].get(name)?;
            check_value(name, spec, value).err()
        })
        .collect()
}

/// Равнозначные имена одного параметра, от главного к запасным: задано несколько —
/// действует первое, остальные раньше отбрасывались молча.
const SAME_MEANING: [(&str, &[&str]); 12] = [
    ("find_symbol", &["path_glob", "path"]),
    ("get_function", &["path_glob", "path"]),
    ("get_class", &["path_glob", "path"]),
    ("list_files", &["pattern", "glob", "path_glob"]),
    ("list_files", &["path_prefix", "path"]),
    ("grep_code", &["path_glob", "glob"]),
    ("grep_text", &["path_glob", "glob"]),
    ("grep_body", &["path_glob", "glob"]),
    ("read_file", &["line_start", "start_line"]),
    ("read_file", &["line_end", "end_line"]),
    (
        "get_object_structure",
        &["name_like", "full_names", "full_name"],
    ),
    (
        "get_role_rights",
        &["object", "object_name", "full_name", "name"],
    ),
];

/// Переданные, но не действующие параметры: (имя, почему).
pub(super) fn not_applied(tool: &str, args: &Map<String, Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (_, names) in SAME_MEANING.iter().filter(|(name, _)| *name == tool) {
        let mut given = names.iter().filter(|name| args.contains_key(**name));
        let Some(used) = given.next() else { continue };
        for name in given.filter(|name| args[**name] != args[*used]) {
            out.push((
                name.to_string(),
                format!("действует '{used}', передайте что-то одно"),
            ));
        }
    }
    if tool == "get_object_structure"
        && args.contains_key("meta_type")
        && !args.contains_key("name_like")
    {
        out.push((
            "meta_type".to_string(),
            "отбирает объекты только вместе с 'name_like'".to_string(),
        ));
    }
    if tool == "get_form_handlers"
        && args.contains_key("element")
        && !args.contains_key("form_name")
    {
        out.push((
            "element".to_string(),
            "отбирает обработчики только вместе с 'form_name'".to_string(),
        ));
    }
    out
}

/// Отрицательных значений нет ни у одного параметра: это пределы, глубины, смещения
/// и номера. Без проверки такое число молча заменялось умолчанием или нижней
/// границей. Ключи не из схемы (`unknown`) называет `unknown_params`.
pub(super) fn check_negative(args: &Map<String, Value>, unknown: &[String]) -> Vec<Problem> {
    let mut out = Vec::new();
    for (name, value) in args {
        if value.as_i64().is_some_and(|number| number < 0) && !unknown.contains(name) {
            let text = format!(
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
            );
            out.push(Problem::new(name, text).with("число от 0".to_string(), value));
        }
    }
    out
}

/// Все неверные параметры вызова. У одного параметра называется одна причина: отказ об
/// отрицательном числе подробнее нижней границы из схемы.
pub(super) fn check(
    tool: &str,
    extension: bool,
    schema: &Value,
    args: &Map<String, Value>,
    unknown: &[String],
    blanks: &Blanks,
) -> Vec<Problem> {
    let mut out = check_required(schema, args, blanks);
    let mut add = |found: Vec<Problem>| {
        for problem in found {
            if !out.iter().any(|known| known.param == problem.param) {
                out.push(problem);
            }
        }
    };
    add(check_negative(args, unknown));
    add(check_schema(schema, args));
    // Значения разбираются, только если типы верны.
    if !extension && out.is_empty() {
        out.extend(check_core(tool, args).err());
    }
    out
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
pub(super) fn check_core(tool: &str, args: &Map<String, Value>) -> Result<(), Problem> {
    // У инструментов git своя проверка числа с тем же смыслом.
    if !tool.starts_with("git_") && args.get("limit").and_then(Value::as_u64) == Some(0) {
        return Err(
            Problem::new("limit", "limit должен быть от 1, передано 0".to_string())
                .with("число от 1".to_string(), &args["limit"]),
        );
    }
    let mut masks = vec!["path_glob", "glob", "callee_path_glob"];
    if tool == "list_files" {
        masks.push("pattern");
    }
    for key in masks {
        if let Some(mask) = args.get(key).and_then(Value::as_str) {
            super::tools::build_path_matcher(mask).map_err(|e| {
                Problem::new(key, format!("{key}: {e}"))
                    .with("маска пути, например **/*.bsl".to_string(), &args[key])
            })?;
        }
    }
    if tool == "get_call_tree" {
        const DIRECTIONS: [&str; 4] = ["callees", "down", "callers", "up"];
        if let Some(value) = args.get("direction").and_then(Value::as_str) {
            if !value.is_empty() && !DIRECTIONS.contains(&value) {
                let allowed = DIRECTIONS.join(", ");
                return Err(Problem::new(
                    "direction",
                    format!(
                        "параметр 'direction': неизвестное значение \"{value}\". Допустимые значения: {allowed}"
                    ),
                )
                .with(allowed, &args["direction"]));
            }
        }
    }
    // Пояс нужен только датам, но неверный виден и без них: иначе он принят молча.
    if let Some(zone) = args.get("tz").and_then(Value::as_str) {
        if tool.starts_with("git_") && !super::git_tools::is_offset(zone) {
            let expected = "смещение вида +03:00 или UTC";
            return Err(Problem::new(
                "tz",
                format!("не удалось разобрать часовой пояс '{zone}': ожидается {expected}"),
            )
            .with(expected.to_string(), &args["tz"]));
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

    fn texts(problems: Vec<Problem>) -> String {
        let texts: Vec<String> = problems.into_iter().map(|p| p.text).collect();
        texts.join("; ")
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
        let check = |value| texts(check_schema(&schema, &args(value)));
        for ok in [
            json!({"object": "X", "limit": 1, "deep": false, "direction": "in", "sections": ["a"]}),
            // Сверх предела — приводится самим инструментом, `null` — не передан.
            json!({"limit": 1000, "object": null, "sections": [], "params": [1, "x", null]}),
            // Неизвестный ключ — забота `unknown_params`.
            json!({"чужой": {"x": 1}}),
        ] {
            assert_eq!(check(ok.clone()), "", "{ok}");
        }
        for (bad, text) in [
            (json!({"limit": "1"}), "параметр 'limit': ожидается целое число, передано \"1\" — неверный тип"),
            (json!({"limit": 1.5}), "параметр 'limit': ожидается целое число, передано 1.5 — неверный тип"),
            (json!({"limit": 0}), "limit должен быть от 1, передано 0"),
            (json!({"limit": -5}), "limit должен быть от 1, передано -5"),
            (json!({"deep": "true"}), "параметр 'deep': ожидается true или false, передано \"true\" — неверный тип"),
            (json!({"object": ["X"]}), "параметр 'object': ожидается строка, передано [\"X\"] — неверный тип"),
            (json!({"sections": "a"}), "параметр 'sections': ожидается список, передано \"a\" — неверный тип"),
            (
                json!({"sections": ["a", "c"]}),
                "параметр 'sections': неизвестное значение \"c\". Допустимые значения: a, b",
            ),
            (
                json!({"direction": "incoming"}),
                "параметр 'direction': неизвестное значение \"incoming\". Допустимые значения: in, out",
            ),
        ] {
            assert_eq!(check(bad), text);
        }
        assert!(check(json!({"limit": "ж".repeat(500)})).chars().count() < 150);
    }

    #[test]
    fn отрицательное_число_называется_если_ключ_есть_в_схеме() {
        let check = |value| texts(check_negative(&args(value), &["чужой".to_string()]));
        assert_eq!(
            check(json!({"root": "f", "depth": -5})),
            "параметр 'depth' не может быть отрицательным, передано -5. Укажите число \
             от 0 или не передавайте параметр: действует значение по умолчанию."
        );
        for ok in [
            json!({"depth": 0, "limit": 5, "file_id": null, "query": "-5"}),
            json!({"чужой": -5}),
            // Значения для `?1` в `bsl_sql` - данные, а не параметр инструмента.
            json!({"params": [-5]}),
        ] {
            assert_eq!(check(ok.clone()), "", "{ok}");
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
            ("git_log", json!({"tz": "Ташкент"})),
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
            ("git_log", json!({"tz": "+05:00"})),
        ] {
            assert_eq!(check_core(tool, &args(ok.clone())), Ok(()), "{tool} {ok}");
        }
    }

    /// Пустое значение необязательного параметра убирается, у обязательного — отказ с
    /// описанием; параметр, у которого пустота значима, остаётся.
    #[test]
    fn пустые_параметры_действуют_как_не_переданные() {
        let schema = json!({"properties": {
            "name": {"type": "string", "description": "Имя функции. Точное."},
            "path_glob": {"type": ["string", "null"]},
            "sections": {"type": "array"},
            "element": {"type": "string"},
            "pattern": {"type": ["string", "null"]},
            "limit": {"type": "integer"},
        }, "required": ["repo", "name"]});
        let run = |tool: &str, value: Value| {
            let mut given = args(value);
            let blanks = drop_blank(tool, &schema, &mut given);
            let refused = texts(check_required(&schema, &given, &blanks));
            (Value::Object(given), blanks.names, refused)
        };
        for blank in [json!(""), json!("  "), json!([]), json!({})] {
            let (left, names, refused) = run(
                "get_function",
                json!({"name": "f", "path_glob": blank, "sections": blank}),
            );
            assert_eq!(left, json!({"name": "f"}), "{blank}");
            assert_eq!(names, ["path_glob", "sections"], "{blank}");
            assert_eq!(refused, "", "{blank}");
            let (_, _, refused) = run("get_function", json!({"name": blank}));
            assert_eq!(
                refused, "обязательный параметр 'name' пуст, нужно значение: Имя функции",
                "{blank}"
            );
        }
        // `null` — не передан: называть нечего.
        let (left, names, _) = run("get_function", json!({"name": "f", "path_glob": null}));
        assert_eq!((left, names.len()), (json!({"name": "f"}), 0));
        // Не переданный вовсе обязательный параметр называет разбор аргументов.
        assert_eq!(run("get_function", json!({})).2, "");
        // Запасное имя заменяет пустое основное.
        assert_eq!(run("find_symbol", json!({"name": "", "symbol": "f"})).2, "");
        // Пустая строка — обработчики самой формы; пробелы — критерий поиска по тексту.
        for (tool, kept) in [
            ("get_form_handlers", json!({"name": "f", "element": ""})),
            ("grep_body", json!({"name": "f", "pattern": "  "})),
            (
                "get_function",
                json!({"name": "f", "limit": 0, "чужой": ""}),
            ),
        ] {
            assert_eq!(run(tool, kept.clone()).0, kept, "{tool}");
        }
        assert_eq!(
            run("grep_body", json!({"name": "f", "pattern": ""})).0,
            json!({"name": "f"})
        );
    }

    #[test]
    fn отказ_называет_все_неверные_параметры() {
        let schema = json!({"properties": {
            "name": {"type": "string"},
            "limit": {"type": ["integer", "null"], "minimum": 0},
            "list": {"type": ["boolean", "null"]},
            "sections": {"type": "array", "items": {"type": "string"}},
        }, "required": ["name"]});
        let given =
            args(json!({"name": "а\u{0}б", "limit": "net", "list": [1], "sections": ["a", 5]}));
        let answer = refusal(&check("x", false, &schema, &given, &[], &Blanks::default()));
        let named: Vec<&str> = answer["invalid_params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["param"].as_str().unwrap())
            .collect();
        assert_eq!(named, ["limit", "list", "name", "sections"], "{answer}");
        assert_eq!(answer["invalid_params"][0]["expected"], "целое число");
        assert_eq!(answer["invalid_params"][0]["got"], "\"net\"");
        let text = answer["error"].as_str().unwrap();
        assert!(text.contains("нулевой знак") && text.contains("ожидается строка, передано 5"));
        // У отрицательного числа одна причина, а не две.
        let schema = json!({"properties": {"limit": {"type": "integer", "minimum": 1}}});
        for extension in [false, true] {
            let given = args(json!({"limit": -5}));
            let found = check("x", extension, &schema, &given, &[], &Blanks::default());
            assert_eq!(found.len(), 1, "{found:?}");
        }
    }

    #[test]
    fn перебитый_параметр_называется() {
        let found = |tool: &str, value| {
            not_applied(tool, &args(value))
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found(
                "list_files",
                json!({"pattern": "a", "glob": "b", "path": "c"})
            ),
            ["glob"]
        );
        assert_eq!(
            found(
                "get_object_structure",
                json!({"full_name": "X", "meta_type": "Y"})
            ),
            ["meta_type"]
        );
        for (tool, quiet) in [
            ("list_files", json!({"pattern": "a", "glob": "a"})),
            (
                "get_object_structure",
                json!({"name_like": "X", "meta_type": "Y"}),
            ),
            ("find_symbol", json!({"name": "a", "path": "b"})),
            (
                "get_form_handlers",
                json!({"form_name": "a", "element": ""}),
            ),
        ] {
            assert!(found(tool, quiet.clone()).is_empty(), "{tool} {quiet}");
        }
    }
}
