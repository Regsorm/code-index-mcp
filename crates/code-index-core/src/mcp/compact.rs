//! Профиль `compact` (`[tools].profile` в `daemon.toml`, #230).
//!
//! Клиент получает в `tools/list` три инструмента вместо всех схем: `catalog`
//! называет операции, `help` отдаёт схему одной операции, `run` её выполняет.
//! Своего исполнителя у `run` нет: вызов уходит в тот же `call_tool`, что и
//! прямой, поэтому проверки, кэш, отсев, федерация и лимиты у них общие.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rmcp::{
    model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Tool},
    service::RequestContext,
    ErrorData, RoleServer, ServerHandler,
};
use serde_json::{json, Map, Value};

use super::{args, mark_read_only, schema_declares_repo, CodeIndexServer, RepoEntry};
use crate::extension::CatalogEntry;

const CATALOG: &str = "catalog";
const HELP: &str = "help";
const RUN: &str = "run";

/// Группа операций без записи каталога (инструмент стороннего расширения).
const OTHER: &str = "other";

/// Группы в порядке выдачи `catalog`.
const GROUPS: &[(&str, &str)] = &[
    ("search", "поиск по коду и текстам"),
    ("code", "тела, структура и импорты"),
    ("calls", "граф вызовов"),
    ("files", "файлы индекса"),
    ("metadata", "метаданные 1С"),
    ("git", "история git"),
    ("service", "состояние сервера и индекса"),
    (OTHER, "прочее"),
];

/// Запись каталога для инструмента ядра. `None` — инструмента в таблице нет.
/// `repo` в примерах не пишется: его подставляет `help`.
fn core_entry(name: &str) -> Option<CatalogEntry> {
    let (group, summary, example) = match name {
        "search_function" => (
            "search",
            "Функции по словам из имени и описания, нечёткий поиск",
            json!({"query": "ProcessOrder", "limit": 10}),
        ),
        "search_class" => (
            "search",
            "Классы и структуры по словам из имени и описания",
            json!({"query": "Order", "limit": 10}),
        ),
        "search_text" => (
            "search",
            "Слова в текстовых файлах: md, txt, yaml, toml",
            json!({"query": "acceptance pipeline", "limit": 10}),
        ),
        "find_symbol" => (
            "search",
            "Где определён символ: места по точному имени, без тел",
            json!({"name": "ProcessOrder"}),
        ),
        "grep_code" => (
            "search",
            "Подстрока или regex по полному тексту файлов кода",
            json!({"pattern": "ProcessOrder", "limit": 10}),
        ),
        "grep_body" => (
            "search",
            "Подстрока или regex только в телах функций и классов",
            json!({"pattern": "CalculateTotal", "limit": 10}),
        ),
        "grep_text" => (
            "search",
            "Подстрока или regex по текстовым файлам",
            json!({"pattern": "pipeline", "path_glob": "**/*.md"}),
        ),
        "get_function" => (
            "code",
            "Тело функции по точному имени",
            json!({"name": "ProcessOrder"}),
        ),
        "get_class" => (
            "code",
            "Тело класса или структуры по точному имени",
            json!({"name": "Order"}),
        ),
        "get_file_summary" => (
            "code",
            "Оглавление файла: функции, классы и диапазоны строк, без тел",
            json!({"path": "CommonModules/OrderService/Ext/Module.bsl"}),
        ),
        "get_imports" => (
            "code",
            "Импорты файла или места, где импортируют модуль",
            json!({"module": "OrderService"}),
        ),
        "get_callers" => (
            "calls",
            "Кто вызывает функцию",
            json!({"function_name": "CalculateTotal"}),
        ),
        "get_callees" => (
            "calls",
            "Что вызывает функция",
            json!({"function_name": "ProcessOrder"}),
        ),
        "get_call_tree" => (
            "calls",
            "Дерево вызовов на несколько уровней вверх или вниз",
            json!({"root": "ProcessOrder", "direction": "callees", "max_depth": 3}),
        ),
        "find_path" => (
            "calls",
            "Цепочка вызовов между двумя функциями",
            json!({"from": "ProcessOrder", "to": "CalculateTotal"}),
        ),
        "list_files" => (
            "files",
            "Список файлов по маске, префиксу пути или языку",
            json!({"pattern": "**/*.bsl", "limit": 20}),
        ),
        "read_file" => (
            "files",
            "Содержимое файла целиком или по строкам",
            json!({"path": "CommonModules/OrderService/Ext/Module.bsl", "line_start": 1, "line_end": 40}),
        ),
        "stat_file" => (
            "files",
            "Размер, время изменения, число строк и язык файла",
            json!({"path": "CommonModules/OrderService/Ext/Module.bsl"}),
        ),
        "git_log" => ("git", "История коммитов", json!({"limit": 10})),
        "git_changed_files" => (
            "git",
            "Файлы, изменённые между двумя ревизиями или датами",
            json!({"from": "HEAD~1"}),
        ),
        "git_changed_functions" => (
            "git",
            "Функции, изменённые между двумя ревизиями или датами",
            json!({"from": "HEAD~1"}),
        ),
        "git_changes_by_object" => (
            "git",
            "Изменения git по объектам метаданных 1С",
            json!({"from": "HEAD~1"}),
        ),
        "git_diff" => (
            "git",
            "Diff одного файла между двумя ревизиями",
            json!({"path": "CommonModules/OrderService/Ext/Module.bsl", "from": "HEAD~1"}),
        ),
        "git_show_file" => (
            "git",
            "Содержимое файла в указанной ревизии",
            json!({"path": "CommonModules/OrderService/Ext/Module.bsl", "rev": "HEAD~1"}),
        ),
        "get_stats" => (
            "service",
            "Репозитории сервера и статистика их индексов",
            json!({}),
        ),
        "health" => (
            "service",
            "Состояние сервера и демона индексации",
            json!({"brief": true}),
        ),
        _ => return None,
    };
    Some(CatalogEntry {
        group,
        summary,
        example,
    })
}

/// Инструменты, которые профиль публикует вместо схем операций.
fn own_tools() -> Vec<Tool> {
    let groups: Vec<&str> = GROUPS.iter().map(|(name, _)| *name).collect();
    [
        (
            CATALOG,
            "Каталог операций индекса кода: имя, группа и строка описания. Начните с него, \
             затем help и run.",
            json!({
                "type": "object",
                "properties": {
                    "group": {
                        "type": "string",
                        "enum": groups,
                        "description": "Вернуть одну группу. Без параметра — все операции."
                    }
                }
            }),
        ),
        (
            HELP,
            "Справка по одной операции: описание, схема аргументов и пример вызова run.",
            json!({
                "type": "object",
                "properties": {
                    "tool": {"type": "string", "description": "Имя операции из catalog"}
                },
                "required": ["tool"]
            }),
        ),
        (
            RUN,
            "Выполнить операцию. Имя берите из catalog, аргументы — из help. Готовый вызов \
             из ответа (next_call и подсказки вида get_function(name='X', offset=5)) \
             передавайте так же: имя в tool, параметры в args.",
            json!({
                "type": "object",
                "properties": {
                    "tool": {"type": "string", "description": "Имя операции из catalog"},
                    "args": {
                        "type": "object",
                        "description": "Аргументы операции JSON-объектом",
                        "additionalProperties": true
                    }
                },
                "required": ["tool"]
            }),
        ),
    ]
    .into_iter()
    .map(|(name, description, schema)| {
        let mut tool = Tool::default();
        tool.name = name.into();
        tool.description = Some(description.into());
        if let Value::Object(schema) = schema {
            tool.input_schema = Arc::new(schema);
        }
        mark_read_only(&mut tool);
        tool
    })
    .collect()
}

fn refusal(error: String) -> CallToolResult {
    CallToolResult::structured_error(json!({ "error": error }))
}

/// Первое предложение описания — для операции без записи каталога.
fn first_sentence(description: &str) -> String {
    let end = description.find(". ").unwrap_or(description.len());
    description[..end].chars().take(120).collect()
}

/// Дополнить отказ именем операции и полем, которое не прошло проверку.
/// Удачный ответ не меняется, и `mismatch` для него не вызывается.
fn name_failure(
    tool: &str,
    mismatch: impl FnOnce() -> Option<(String, String)>,
    result: Result<CallToolResponse, ErrorData>,
) -> Result<CallToolResponse, ErrorData> {
    let unnamed = |text: &str| {
        mismatch()
            .filter(|(field, _)| !text.contains(&format!("'{field}'")))
            .map(|(_, problem)| problem)
    };
    match result {
        Err(mut error) => {
            let problem = unnamed(&error.message)
                .map(|problem| format!("; {problem}"))
                .unwrap_or_default();
            error.message = format!("{tool}: {}{problem}", error.message).into();
            Err(error)
        }
        Ok(CallToolResponse::Complete(mut result)) => {
            let text = result
                .content
                .first()
                .and_then(|block| block.as_text())
                .map(|text| text.text.clone())
                .unwrap_or_default();
            let payload = result
                .structured_content
                .clone()
                .or_else(|| serde_json::from_str(&text).ok());
            let Some(Value::Object(mut payload)) = payload else {
                // Отказ разбора параметров приходит простым текстом.
                if result.is_error == Some(true) && !result.content.is_empty() {
                    let problem = unnamed(&text)
                        .map(|problem| format!("; {problem}"))
                        .unwrap_or_default();
                    result.content[0] = ContentBlock::text(format!("{tool}: {text}{problem}"));
                }
                return Ok(CallToolResponse::Complete(result));
            };
            // Инструменты расширения кладут отказ внутрь `result`.
            // Неизвестный алиас инструменты ядра называют в `message`.
            let unknown_repo = payload.get("status").is_some_and(|s| s == "unknown_repo");
            let refused = if payload.contains_key("error") || unknown_repo {
                Some(&mut payload)
            } else {
                payload
                    .get_mut("result")
                    .and_then(Value::as_object_mut)
                    .filter(|body| body.contains_key("error"))
            };
            let Some((refused, error)) = refused.and_then(|body| {
                let error = body.get("error").or_else(|| body.get("message"));
                let error = error?.as_str()?.to_string();
                Some((body, error))
            }) else {
                return Ok(CallToolResponse::Complete(result));
            };
            if let Some(problem) = unnamed(&error) {
                refused.insert("argument".into(), json!(problem));
            }
            refused.entry("tool").or_insert_with(|| json!(tool));
            let payload = Value::Object(payload);
            if let Some(block) = result.content.first_mut() {
                *block = ContentBlock::text(payload.to_string());
            }
            if result.structured_content.is_some() {
                result.structured_content = Some(payload);
            }
            Ok(CallToolResponse::Complete(result))
        }
        other => other,
    }
}

impl CodeIndexServer {
    /// Инструмент профиля `compact` по имени; в обычном профиле — `None`.
    pub(super) fn compact_tool(&self, name: &str) -> Option<Tool> {
        if !self.compact {
            return None;
        }
        own_tools().into_iter().find(|tool| tool.name == name)
    }

    pub(super) fn compact_tools(&self) -> Vec<Tool> {
        own_tools()
    }

    /// Выполнить `catalog`, `help` или `run`.
    ///
    /// Обычная функция с `Box`, а не `async fn`: `run` возвращается в
    /// `call_tool`, и без неё тип будущего ссылался бы сам на себя.
    pub(super) fn call_compact<'a>(
        &'a self,
        own: Tool,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Pin<Box<dyn Future<Output = Result<CallToolResponse, ErrorData>> + Send + 'a>> {
        let mut own_args = request.arguments.take().unwrap_or_default();
        if let Err(error) = check_own(&own, &own_args) {
            return Box::pin(async move { Ok(refusal(error).into()) });
        }
        let tool = own_args
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let answer = match own.name.as_ref() {
            CATALOG => self.catalog(own_args.get("group").and_then(Value::as_str)),
            HELP => self.help(&tool),
            _ if !self.is_operation(&tool) => refusal(unknown_operation(&tool)),
            _ => {
                let inner = match own_args.remove("args") {
                    Some(Value::Object(inner)) => inner,
                    _ => Map::new(),
                };
                request.name = tool.clone().into();
                request.arguments = Some(inner.clone());
                return Box::pin(async move {
                    let result = self.call_tool(request, context).await;
                    // Схема нужна, только чтобы назвать поле в отказе.
                    let mismatch = || {
                        let tools = self.published_tools();
                        let schema = &tools.iter().find(|t| t.name == tool)?.input_schema;
                        args::first_mismatch(schema, &inner)
                    };
                    name_failure(&tool, mismatch, result)
                });
            }
        };
        Box::pin(async move { Ok(answer.into()) })
    }

    /// Есть ли на сервере такая операция, пусть и выключенная `[tools].enabled`:
    /// отказ по белому списку даёт `call_tool`.
    fn is_operation(&self, name: &str) -> bool {
        self.tool_router.has_route(name)
            || self.extension_tools.load().iter().any(|t| t.name() == name)
    }

    fn entry_of(&self, tool: &Tool) -> Option<CatalogEntry> {
        core_entry(&tool.name).or_else(|| {
            self.extension_tools
                .load()
                .iter()
                .find(|t| t.name() == tool.name)
                .and_then(|t| t.catalog_entry())
        })
    }

    fn catalog(&self, group: Option<&str>) -> CallToolResult {
        // Без git-слоя операции git только отказывают. Настройки удалённой ноды
        // отсюда не видны. Причину отказа по-прежнему называют `help` и `run`.
        let git = self
            .repos
            .load()
            .values()
            .any(|entry| !entry.is_local || entry.git_config.enabled);
        let mut rows = Vec::new();
        for tool in self.published_tools() {
            if !git && tool.name.starts_with("git_") {
                continue;
            }
            let (name, summary) = match self.entry_of(&tool) {
                Some(entry) => (entry.group, entry.summary.to_string()),
                None => (
                    OTHER,
                    first_sentence(tool.description.as_deref().unwrap_or_default()),
                ),
            };
            let order = GROUPS.iter().position(|(known, _)| *known == name);
            if group.is_none_or(|group| group == name) {
                rows.push((order.unwrap_or(GROUPS.len()), name, tool.name, summary));
            }
        }
        rows.sort_by(|a, b| (a.0, &a.2).cmp(&(b.0, &b.2)));
        let groups: Map<String, Value> = GROUPS
            .iter()
            .filter(|(name, _)| rows.iter().any(|row| row.1 == *name))
            .map(|(name, title)| (name.to_string(), json!(title)))
            .collect();
        let tools: Vec<Value> = rows
            .into_iter()
            .map(|(_, group, name, summary)| {
                json!({"name": name, "group": group, "summary": summary})
            })
            .collect();
        CallToolResult::structured(json!({"result": {"groups": groups, "tools": tools}}))
    }

    fn help(&self, name: &str) -> CallToolResult {
        let Some(tool) = self.published_tools().into_iter().find(|t| t.name == name) else {
            return refusal(if self.is_operation(name) {
                format!("операция '{name}' выключена: её нет в [tools].enabled (daemon.toml)")
            } else {
                unknown_operation(name)
            });
        };
        let mut result = json!({
            "tool": name,
            "description": tool.description,
            "input_schema": *tool.input_schema,
        });
        if let Some(entry) = self.entry_of(&tool) {
            let mut example = entry.example;
            if let Some(repo) = self.example_repo(&tool) {
                example["repo"] = json!(repo);
            }
            result["group"] = json!(entry.group);
            result["example"] = json!({"tool": name, "args": example});
            result["example_note"] =
                json!("Имена объектов, функций и файлов в примере условные: подставьте свои.");
        }
        CallToolResult::structured(json!({ "result": result }))
    }

    /// Алиас для примера: репозиторий, где операция применима. `None` — `repo`
    /// можно не передавать.
    fn example_repo(&self, tool: &Tool) -> Option<String> {
        let own_schema = self.get_tool_schema(&tool.name)?;
        if !schema_declares_repo(&own_schema) {
            return None;
        }
        let name = tool.name.as_ref();
        let languages = self
            .extension_tools
            .load()
            .iter()
            .find(|t| t.name() == name)
            .and_then(|t| t.applicable_languages())
            .or((name == "git_changes_by_object").then_some(&["bsl"][..]));
        let suits = |entry: &RepoEntry| {
            languages.is_none_or(|known| {
                entry
                    .language
                    .as_deref()
                    .is_some_and(|language| known.contains(&language))
            }) && (!name.starts_with("git_") || entry.git_config.enabled)
        };
        let repos = self.repos.load();
        let default = self.effective_default_repo();
        if default
            .as_ref()
            .and_then(|alias| repos.get(alias))
            .is_some_and(suits)
        {
            return None;
        }
        repos
            .iter()
            .find(|(_, entry)| suits(entry))
            .map(|(alias, _)| alias.clone())
            .or(default)
            .or_else(|| repos.keys().next().cloned())
    }

    /// Исходная схема операции: в опубликованной `repo` уже может не быть
    /// среди обязательных.
    fn get_tool_schema(&self, name: &str) -> Option<Map<String, Value>> {
        if let Some(tool) = self.tool_router.get(name) {
            return Some(tool.input_schema.as_ref().clone());
        }
        let extensions = self.extension_tools.load();
        let tool = extensions.iter().find(|t| t.name() == name)?;
        match tool.input_schema() {
            Value::Object(schema) => Some(schema),
            _ => None,
        }
    }
}

fn unknown_operation(name: &str) -> String {
    format!("параметр 'tool': операции '{name}' нет. Список операций — catalog")
}

/// Аргументы самих `catalog`, `help` и `run`: типы, обязательные и лишние ключи.
fn check_own(own: &Tool, own_args: &Map<String, Value>) -> Result<(), String> {
    let schema = Value::Object(own.input_schema.as_ref().clone());
    let known = |key: &String| schema["properties"].get(key).is_some();
    if let Some(key) = own_args.keys().find(|key| !known(key)) {
        let hint = if own.name == RUN {
            ". Аргументы операции передавайте внутри args"
        } else {
            ""
        };
        return Err(format!("{}: неизвестный параметр '{key}'{hint}", own.name));
    }
    let required = schema["required"].as_array().into_iter().flatten();
    if let Some(key) = required
        .filter_map(Value::as_str)
        .find(|key| own_args.get(*key).is_none_or(Value::is_null))
    {
        return Err(format!("{}: не передан параметр '{key}'", own.name));
    }
    if let Some(value) = own_args
        .get("args")
        .filter(|v| !v.is_object() && !v.is_null())
    {
        return Err(format!(
            "{}: параметр 'args': ожидается JSON-объект, передано {}",
            own.name,
            args::shown(value)
        ));
    }
    args::check_schema(&schema, own_args).map_err(|error| format!("{}: {error}", own.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn compact() -> CodeIndexServer {
        CodeIndexServer::with_repos(BTreeMap::new())
            .apply_tools_profile(crate::daemon_core::config::ToolsProfile::Compact)
    }

    fn payload(result: CallToolResult) -> Value {
        result.structured_content.unwrap()
    }

    #[test]
    fn у_каждой_операции_ядра_есть_запись_и_пример_по_схеме() {
        for tool in CodeIndexServer::read_only_tool_router().list_all() {
            let entry = core_entry(&tool.name)
                .unwrap_or_else(|| panic!("{}: добавьте операцию в core_entry", tool.name));
            assert!(
                GROUPS.iter().any(|(name, _)| *name == entry.group),
                "{}: группы '{}' нет",
                tool.name,
                entry.group
            );
            let example = entry.example.as_object().unwrap();
            let schema = &tool.input_schema;
            assert_eq!(args::first_mismatch(schema, example), None, "{}", tool.name);
            for key in example.keys() {
                assert!(
                    schema["properties"].get(key).is_some(),
                    "{}: {key}",
                    tool.name
                );
            }
            for key in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let key = key.as_str().unwrap();
                assert!(
                    key == "repo" || example.contains_key(key),
                    "{}: {key}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn каталог_и_справка_следуют_белому_списку() {
        let allowed = BTreeSet::from(["read_file".to_string(), "get_stats".to_string()]);
        let server = compact().with_allowed_tools(Some(allowed));
        let names = |group| -> Vec<String> {
            payload(server.catalog(group))["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names(None), ["read_file", "get_stats"]);
        assert_eq!(names(Some("service")), ["get_stats"]);
        assert_eq!(
            payload(server.help("read_file"))["result"]["group"],
            "files"
        );
        for (name, text) in [("grep_code", "[tools].enabled"), ("нет", "catalog")] {
            let answer = server.help(name);
            assert_eq!(answer.is_error, Some(true));
            assert!(payload(answer)["error"].as_str().unwrap().contains(text));
        }
    }

    #[test]
    fn справка_не_предлагает_выключенный_массовый_режим() {
        let schema = |server: CodeIndexServer| {
            payload(server.help("get_function"))["result"]["input_schema"]["properties"].take()
        };
        assert!(schema(compact()).get("names").is_none());
        let mass = compact().apply_mass_mode_tools(&["get_function".to_string()]);
        assert!(schema(mass).get("names").is_some());
    }

    #[test]
    fn свои_аргументы_проверяются() {
        let server = compact();
        let check = |name: &str, value: Value| {
            check_own(
                &server.compact_tool(name).unwrap(),
                value.as_object().unwrap(),
            )
        };
        assert_eq!(check(RUN, json!({"tool": "health"})), Ok(()));
        assert_eq!(check(RUN, json!({"tool": "health", "args": null})), Ok(()));
        for (name, value, text) in [
            (
                RUN,
                json!({"tool": "read_file", "path": "a"}),
                "внутри args",
            ),
            (RUN, json!({"args": {}}), "'tool'"),
            (
                RUN,
                json!({"tool": "read_file", "args": "{}"}),
                "JSON-объект",
            ),
            (HELP, json!({}), "'tool'"),
            (CATALOG, json!({"group": "нет"}), "metadata"),
        ] {
            let error = check(name, value).unwrap_err();
            assert!(error.contains(text) && error.starts_with(name), "{error}");
        }
    }

    #[test]
    fn обычный_профиль_не_знает_инструментов_compact() {
        let server = CodeIndexServer::with_repos(BTreeMap::new());
        assert!(server.compact_tool(RUN).is_none());
        assert!(server.get_tool(RUN).is_none());
        assert!(compact().get_tool(RUN).is_some());
    }
}
