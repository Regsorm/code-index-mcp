// MCP-tool `get_dcs_schema` — макет «Схема компоновки данных» (СКД) 1С за один вызов.
//
// Отвечает на вопросы «что считает отчёт», «какие поля отдаёт набор», «что
// попадает в запрос и какие объекты он читает», «какие параметры/варианты есть
// у схемы». Источник — таблицы `dcs_schemas` / `dcs_datasets`, которые
// заполняет `index_extras::index_dcs_schemas`, разобрав файл содержимого макета
// (`Templates/<Имя>/Ext/Template.xml` формата Конфигуратора и
// `Templates/<Имя>/Template.dcs` выгрузки 1C:EDT).
//
// Зачем отдельный инструмент, а не `bsl_sql`: схему компоновки агент иначе
// читает по кускам (файл на десятки килобайт, десятки секций, вложенные
// коллекции), а именованный инструмент под конкретный вопрос модель берёт
// уверенно. Произвольный SQL при этом остаётся — `dcs_schemas`/`dcs_datasets`
// перечислены в описании `bsl_sql`.
//
// Вход — имя макета (`Report.Отчет.Template.Схема`), имя владельца
// (`Report.Отчет`) либо имя общего макета (`CommonTemplate.Схема`). По
// владельцу отдаются ВСЕ его схемы: «основную» инструмент не помечает —
// признака в паспортах макетов нет, и выдумывать его нельзя. Где основная схема
// отчёта известна точно, видно в графе: ребро `data_links` вида
// `metadata_property` (`from_path = MainDataCompositionSchema`) ведёт от отчёта
// к его макету СКД.

use code_index_core::mcp::page;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use code_index_core::mcp::cap;
use rusqlite::params;
use serde_json::{json, Value};

/// Repo-key оффлайн-индексации: каждый репозиторий — отдельная БД, поэтому во
/// всех BSL-таблицах `repo` равно 'default' (как у соседних инструментов).
const REPO: &str = "default";

pub struct GetDcsSchemaTool;

impl IndexTool for GetDcsSchemaTool {
    fn name(&self) -> &str {
        "get_dcs_schema"
    }

    fn description(&self) -> &str {
        "Макет «Схема компоновки данных» (СКД) за ОДИН вызов. Передай имя макета \
         ('Report.Отчет.Template.Схема'), имя владельца ('Report.Отчет') или имя \
         общего макета ('CommonTemplate.Схема') и получи разобранную схему: наборы \
         данных с полями (имя, представление, тип, роль, папка) и текстами запросов, \
         вложенные наборы объединения, связи наборов, вычисляемые поля, итоги, \
         параметры, варианты настроек и счётчики. Вложенные схемы (nestedSchema) идут \
         секцией 'nested_schemas' — у каждой имя, путь и свои наборы, связи, параметры \
         и варианты; счётчики верхнего уровня считают только корневую схему. \
         Секция 'reads' — объекты из перечня метаданных, которые \
         схема читает в текстах запросов (рёбра link_kind='dcs_query'); цели вне \
         перечня (внешний макет другой конфигурации, имя, похожее на поле) идут \
         отдельно в 'reads_unconfirmed' со статусом. Данные уже \
         разобраны в индексе (таблицы dcs_schemas/dcs_datasets) — читать \
         Template.xml по кускам НЕ нужно, это тот же ответ ценой десятков вызовов. \
         РАЗМЕР ОТВЕТА: опознание (template_full_name/owner/content_file) и счётчики \
         сохраняются всегда; при нехватке бюджета сначала опускаются тексты запросов \
         ('query_length' + 'query_truncated'), затем поля наборов ('fields_omitted' + \
         'fields_count'), затем секции целиком ('<секция>_omitted' + '<секция>_count'). \
         Нужен полный текст — повтори вызов с большим 'max_response_bytes'; \
         'include_query=false' отдаёт только длины запросов. For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "metadata",
            summary: "Схема компоновки данных отчёта: наборы, поля, запросы",
            example: json!({"full_name": "Report.SalesReport"}),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": {
                    "type": "string",
                    "description": "Алиас репозитория (из --path alias=dir или daemon.toml)"
                },
                "full_name": {
                    "type": "string",
                    "description": "Имя макета ('Report.Отчет.Template.Схема'), имя владельца ('Report.Отчет') или общий макет ('CommonTemplate.Схема'). Синонимы ключа: object, name, template."
                },
                "sections": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["data_sets", "fields", "links", "calculated_fields", "totals", "parameters", "variants", "nested_schemas"]
                    },
                    "description": "Узкая выборка секций (как sections у get_object_structure): вернуть ТОЛЬКО указанные ключи. Без параметра — все секции. 'fields' (поля лежат внутри наборов) трактуется как 'data_sets'. Рычаг экономии контекста: ['parameters'] — только параметры, ['links'] — только связи наборов. 'nested_schemas' — вложенные схемы; внутри них действует тот же отбор секций."
                },
                "include_query": {
                    "type": "boolean",
                    "description": "Отдавать ли тексты запросов наборов (по умолчанию true). false → у каждого набора только 'query_length' (число символов): дешёвый способ узнать объём запросов, не забирая их текст."
                },
                "list": crate::tools::list_schema(),
                "offset": crate::tools::offset_schema(),
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Бюджет размера ЭТОГО ответа в байтах — перекрывает серверный [cap].max_response_bytes на один вызов. Применяй, когда ответ пришёл ужатым и нужны полные тексты запросов/поля: повтори тот же вызов с большим значением. Запрос сверх серверного потолка не отклоняется, а зажимается; фактически применённое значение возвращается полем response_budget_applied. Ноль (снять ограничение) на вызов не разрешён."
                }
            },
            "required": ["repo"]
        })
    }

    fn adopt_object_name(&self, args: &mut serde_json::Map<String, Value>) {
        // Имя необязательно, поэтому берётся только из известных синонимов.
        let named = |args: &serde_json::Map<String, Value>, key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        };
        if !named(args, "full_name") {
            let alias = NAME_ALIASES.iter().find(|key| named(args, key));
            if let Some(name) = alias.and_then(|key| args.remove(*key)) {
                args.insert("full_name".to_string(), name);
            }
        }
    }

    fn applicable_languages(&self) -> Option<&'static [&'static str]> {
        Some(&["bsl"])
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
        Box::pin(async move {
            let Some(full_name) = full_name_arg(&args) else {
                return crate::tools::wrap_error(json!({
                    "error": "укажите 'full_name' — имя макета ('Report.Отчет.Template.Схема'), \
                              имя владельца ('Report.Отчет') или общего макета ('CommonTemplate.Схема')"
                }));
            };
            let sections: Option<Vec<String>> =
                args.get("sections").and_then(|v| v.as_array()).map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                });
            let include_query = args
                .get("include_query")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let budget = cap::resolve_request_budget(
                args.get("max_response_bytes")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
            );

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Имя приводим к записи индекса: SQLite не сворачивает регистр
            // кириллицы, иначе 'report.отчет' дал бы пустоту.
            let name = crate::tools::canonical_object_name(conn, &full_name);
            let namesakes = crate::tools::external_namesakes(conn, &full_name);
            let mut templates = resolve_templates(conn, &name);
            if !name.contains(".Template.") {
                // Схемы, которых у самой полной из тёзок нет, берутся у остальных.
                let short = |t: &str| t.split_once(".Template.").map(|(_, t)| t.to_string());
                for template in namesakes.iter().flat_map(|n| resolve_templates(conn, n)) {
                    if templates.iter().all(|t| short(t) != short(&template)) {
                        templates.push(template);
                    }
                }
            }
            if templates.is_empty() {
                return crate::tools::wrap_error(json!({
                    "error": format!("Схема компоновки не найдена: {}", full_name),
                    "hint": not_found_hint(conn, &name),
                }));
            }

            // Форма ответа одна и по макету, и по владельцу: список схем и их
            // число. Модель тогда не гадает, где лежат наборы, — всегда в
            // `schemas[i]`, даже когда схема одна.
            let schemas: Vec<Value> = templates
                .iter()
                .map(|t| schema_payload(conn, t, sections.as_deref(), include_query))
                .collect();
            let mut payload = json!({
                "requested": name,
                "schemas_count": templates.len(),
                "schemas": schemas,
            });
            crate::tools::note_namesakes(&mut payload, &namesakes);

            // Урезание по бюджету: сначала тексты запросов, затем поля наборов,
            // затем секции целиком. Опознание и счётчики не трогаются никогда.
            let offset = crate::tools::offset_arg(&args);
            if offset > 0 || args.get("list").and_then(Value::as_bool) == Some(true) {
                let schemas = payload["schemas"].take();
                if let Some(map) = payload.as_object_mut() {
                    map.remove("schemas");
                }
                let mut items = Vec::new();
                flatten_schemas(&schemas, &mut items);
                let answer = page::list_page(payload, items, offset, budget.applied);
                return crate::tools::wrap_with_meta_structural(answer, Vec::new(), false);
            }
            let full_bytes = payload_size(&payload);
            let (payload, shrink) = shrink(payload, budget.applied);
            let mut payload = payload;
            if shrink.any() {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("page".into(), page::first(None, json!({"list": true})));
                    obj.insert(
                        "hint".to_string(),
                        json!(shrink_hint(full_bytes, budget.applied)),
                    );
                }
            }
            let mut out =
                crate::tools::wrap_with_meta_structural(payload, Vec::new(), shrink.any());
            if let Some(obj) = out.as_object_mut() {
                if shrink.any() || budget.requested.is_some() {
                    obj.insert("response_budget_applied".to_string(), json!(budget.applied));
                }
            }
            out
        })
    }
}

/// Схемы плоским списком: запись на саму схему, каждый набор, поле, запрос, параметр и
/// вариант. `at` — место записи в полном ответе, по нему список собирается обратно.
fn flatten_schemas(schemas: &Value, out: &mut Vec<Value>) {
    for (i, schema) in schemas.as_array().into_iter().flatten().enumerate() {
        flatten_node(&format!("schemas[{i}]"), schema, out);
    }
}

/// Объект отдаётся записью из своих простых полей, а тексты запросов и вложенные
/// списки — следующими записями.
fn flatten_node(at: &str, node: &Value, out: &mut Vec<Value>) {
    let Some(map) = node.as_object() else {
        out.push(json!({"at": at, "value": node}));
        return;
    };
    let mut own = serde_json::Map::new();
    let mut nested = Vec::new();
    for (key, value) in map {
        match value {
            Value::Array(list) if list.iter().any(Value::is_object) => nested.push((key, value)),
            Value::String(_) if key == "query" => nested.push((key, value)),
            _ => {
                own.insert(key.clone(), value.clone());
            }
        }
    }
    own.insert("at".into(), json!(at));
    out.push(Value::Object(own));
    for (key, value) in nested {
        match value.as_array() {
            Some(list) => {
                for (i, item) in list.iter().enumerate() {
                    flatten_node(&format!("{at}.{key}[{i}]"), item, out);
                }
            }
            None => out.push(json!({"at": format!("{at}.{key}"), "value": value})),
        }
    }
}

/// Синонимы ключа `full_name`.
const NAME_ALIASES: [&str; 3] = ["object", "name", "template"];

/// Полное имя из синонимов ключа (имя ключа не значимо — параметр один).
fn full_name_arg(args: &Value) -> Option<String> {
    std::iter::once("full_name")
        .chain(NAME_ALIASES)
        .find_map(|k| args.get(k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Полные имена схем: сперва точное совпадение по имени макета, иначе — все
/// схемы владельца (сортировка по имени; «основная» НЕ помечается и порядок не
/// меняется — в паспортах макетов признака нет; основная схема отчёта видна
/// отдельно, ребром `data_links` вида `metadata_property`).
fn resolve_templates(conn: &rusqlite::Connection, full_name: &str) -> Vec<String> {
    let exact: Option<String> = conn
        .query_row(
            "SELECT template_full_name FROM dcs_schemas \
             WHERE repo = ?1 AND template_full_name = ?2",
            params![REPO, full_name],
            |r| r.get(0),
        )
        .ok();
    if let Some(v) = exact {
        return vec![v];
    }
    let mut stmt = match conn.prepare(
        "SELECT template_full_name FROM dcs_schemas \
         WHERE repo = ?1 AND owner_full_name = ?2 ORDER BY template_full_name",
    ) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("get_dcs_schema: {}", e);
            return Vec::new();
        }
    };
    // Выборка забирается отдельным оператором: `MappedRows` заимствует `stmt`,
    // и «хвостовым» выражением блока она бы пережила его.
    let mut out: Vec<String> = Vec::new();
    match stmt.query_map(params![REPO, full_name], |r| r.get::<_, String>(0)) {
        Ok(rows) => out.extend(rows.flatten()),
        Err(e) => tracing::warn!("get_dcs_schema: {}", e),
    }
    out
}

/// Разобранная схема одного макета вместе с её наборами и прочитанными
/// объектами.
fn schema_payload(
    conn: &rusqlite::Connection,
    template_full_name: &str,
    sections: Option<&[String]>,
    include_query: bool,
) -> Value {
    let row = conn.query_row(
        "SELECT owner_full_name, title, content_file, links_json, calculated_fields_json, \
                totals_json, parameters_json, variants_json, templates_count, data_sets_count, \
                fields_count, links_count, calculated_fields_count, totals_count, \
                parameters_count, variants_count \
         FROM dcs_schemas WHERE repo = ?1 AND template_full_name = ?2",
        params![REPO, template_full_name],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, i64>(14)?,
                r.get::<_, i64>(15)?,
            ))
        },
    );
    let (
        owner,
        title,
        content_file,
        links_json,
        calculated_json,
        totals_json,
        parameters_json,
        variants_json,
        templates_count,
        data_sets_count,
        fields_count,
        links_count,
        calculated_count,
        totals_count,
        parameters_count,
        variants_count,
    ) = match row {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "template_full_name": template_full_name,
                "error": format!("database error: {}", e)
            });
        }
    };

    let mut map = serde_json::Map::new();
    map.insert("template_full_name".into(), json!(template_full_name));
    map.insert("owner".into(), json!(owner));
    if let Some(t) = &title {
        map.insert("title".into(), json!(t));
    }
    if let Some(c) = &content_file {
        map.insert("content_file".into(), json!(c));
    }
    map.insert("templates_count".into(), json!(templates_count));
    map.insert("data_sets_count".into(), json!(data_sets_count));
    map.insert("fields_count".into(), json!(fields_count));
    map.insert("links_count".into(), json!(links_count));
    map.insert("calculated_fields_count".into(), json!(calculated_count));
    map.insert("totals_count".into(), json!(totals_count));
    map.insert("parameters_count".into(), json!(parameters_count));
    map.insert("variants_count".into(), json!(variants_count));

    // Вложенные схемы: у старого индекса колонки нет — их там и не было.
    let nested_json: Option<String> = conn
        .query_row(
            "SELECT nested_schemas_json FROM dcs_schemas \
             WHERE repo = ?1 AND template_full_name = ?2",
            params![REPO, template_full_name],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let nested = json_from_column(nested_json.as_deref());
    let nested_count = count_nested(&nested);
    if nested_count > 0 {
        map.insert("nested_schemas_count".into(), json!(nested_count));
    }

    // Объекты, которые схема читает в текстах запросов (рёбра dcs_query).
    let (_, template_name) = crate::index_extras::split_template_full_name(template_full_name);
    let (read_objects, unconfirmed) = split_reads(conn, reads(conn, &owner, &template_name));
    if !read_objects.is_empty() {
        map.insert("reads".into(), json!(read_objects));
    }
    if !unconfirmed.is_empty() {
        map.insert("reads_unconfirmed".into(), json!(unconfirmed));
    }

    let want_sets = want_data_sets(sections);
    let want_nested = nested_count > 0 && want_key(sections, "nested_schemas");
    let mut rows = if want_sets || want_nested {
        load_dataset_rows(conn, template_full_name)
    } else {
        Vec::new()
    };
    // `sections=['data_sets']` без 'fields' — наборы без полей (у каждого
    // остаётся `fields_count`); без параметра `sections` поля всегда есть.
    let view = SetsView {
        include_query,
        with_fields: want_key(sections, "fields"),
    };
    if want_sets {
        map.insert("data_sets".into(), json!(take_sets(&mut rows, "", view)));
    }
    if want_key(sections, "links") {
        map.insert("links".into(), json_from_column(links_json.as_deref()));
    }
    if want_key(sections, "calculated_fields") {
        map.insert(
            "calculated_fields".into(),
            json_from_column(calculated_json.as_deref()),
        );
    }
    if want_key(sections, "totals") {
        map.insert("totals".into(), json_from_column(totals_json.as_deref()));
    }
    if want_key(sections, "parameters") {
        map.insert(
            "parameters".into(),
            json_from_column(parameters_json.as_deref()),
        );
    }
    if want_key(sections, "variants") {
        map.insert(
            "variants".into(),
            json_from_column(variants_json.as_deref()),
        );
    }
    if want_nested {
        map.insert(
            "nested_schemas".into(),
            json!(nested_payload(&nested, "", &mut rows, sections, view)),
        );
    }

    Value::Object(map)
}

/// Сколько вложенных схем на всех уровнях.
fn count_nested(nested: &Value) -> usize {
    nested.as_array().map_or(0, |items| {
        items
            .iter()
            .map(|n| 1 + count_nested(&n["schema"]["nested_schemas"]))
            .sum()
    })
}

/// Вложенные схемы для ответа: секции — из JSON схемы, наборы с текстами
/// запросов — из строк `dcs_datasets` с путём этой схемы. Отбор `sections`
/// действует так же, как у корня.
fn nested_payload(
    nested: &Value,
    parent_path: &str,
    rows: &mut Vec<DsRow>,
    sections: Option<&[String]>,
    view: SetsView,
) -> Vec<Value> {
    let Some(items) = nested.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for n in items {
        let name = n["name"].as_str().unwrap_or_default();
        let path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{parent_path}.{name}")
        };
        let schema = &n["schema"];
        let mut m = serde_json::Map::new();
        m.insert("name".into(), json!(name));
        m.insert("path".into(), json!(path));
        if let Some(title) = n["title"].as_str() {
            m.insert("title".into(), json!(title));
        }
        let sets = take_sets(rows, &path, view);
        m.insert("data_sets_count".into(), json!(count_sets(&sets)));
        if want_data_sets(sections) {
            m.insert("data_sets".into(), json!(sets));
        }
        for section in [
            "links",
            "calculated_fields",
            "totals",
            "parameters",
            "variants",
        ] {
            if want_key(sections, section) {
                m.insert(
                    section.into(),
                    schema.get(section).cloned().unwrap_or_else(|| json!([])),
                );
            }
        }
        let inner = nested_payload(&schema["nested_schemas"], &path, rows, sections, view);
        if !inner.is_empty() {
            m.insert("nested_schemas".into(), json!(inner));
        }
        out.push(Value::Object(m));
    }
    out
}

/// Число наборов в дереве вместе с частями объединений.
fn count_sets(sets: &[Value]) -> usize {
    sets.iter()
        .map(|s| 1 + s["items"].as_array().map_or(0, |items| count_sets(items)))
        .sum()
}

/// Нужна ли секция при заданном `sections` (без параметра — нужны все).
fn want_key(sections: Option<&[String]>, key: &str) -> bool {
    match sections {
        None => true,
        Some(s) => s.iter().any(|x| x == key),
    }
}

/// Наборы данных нужны, если запрошены сами (`data_sets`) ИЛИ их поля
/// (`fields`): поля лежат ВНУТРИ наборов, отдельной секции у них нет.
fn want_data_sets(sections: Option<&[String]>) -> bool {
    match sections {
        None => true,
        Some(s) => s.iter().any(|x| x == "data_sets" || x == "fields"),
    }
}

/// JSON-секция из колонки `*_json`; пусто/битый JSON → пустой массив.
fn json_from_column(raw: Option<&str>) -> Value {
    match raw {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s).unwrap_or_else(|_| json!([])),
        _ => json!([]),
    }
}

/// Строка одного набора данных до сборки дерева.
struct DsRow {
    id: i64,
    name: String,
    kind: String,
    data_source: Option<String>,
    object_name: Option<String>,
    query: Option<String>,
    fields: Value,
    parent: String,
    parent_id: Option<i64>,
    /// Путь вложенной схемы (`''` — корневая).
    nested_schema: String,
}

/// Как отдавать наборы: с текстами запросов и с полями или без.
#[derive(Clone, Copy)]
struct SetsView {
    include_query: bool,
    with_fields: bool,
}

/// Забрать из строк наборы одной схемы (путь `nested_schema`) и собрать их в
/// дерево: верхний уровень (`parent_set = ''`) и вложенные наборы объединения
/// под своим родителем. Порядок — по rowid, т.е. по порядку в файле.
fn take_sets(rows: &mut Vec<DsRow>, nested_schema: &str, view: SetsView) -> Vec<Value> {
    let (own, rest): (Vec<DsRow>, Vec<DsRow>) = std::mem::take(rows)
        .into_iter()
        .partition(|r| r.nested_schema == nested_schema);
    *rows = rest;
    let mut used = vec![false; own.len()];
    build_sets(&own, None, &mut used, view.include_query, view.with_fields)
}

/// Строки наборов макета по порядку файла.
fn load_dataset_rows(conn: &rusqlite::Connection, template_full_name: &str) -> Vec<DsRow> {
    let mut stmt = match conn.prepare(
        "SELECT * FROM dcs_datasets WHERE repo = ?1 AND template_full_name = ?2 ORDER BY id",
    ) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("get_dcs_schema: {}", e);
            return Vec::new();
        }
    };
    // У старой базы, открытой read-only до миграции, колонок parent_id и
    // nested_schema нет: все её наборы — корневые.
    let parent_id_column = stmt.column_index("parent_id").ok();
    let nested_column = stmt.column_index("nested_schema").ok();
    // Результат — в переменную: хвостовое выражение продлило бы жизнь
    // `MappedRows` дольше `stmt`.
    let rows = match stmt.query_map(params![REPO, template_full_name], |r| {
        Ok(DsRow {
            id: r.get("id")?,
            name: r.get("data_set_name")?,
            kind: r.get("kind")?,
            data_source: r.get("data_source")?,
            object_name: r.get("object_name")?,
            query: r.get("query_text")?,
            fields: json_from_column(r.get::<_, Option<String>>("fields_json")?.as_deref()),
            parent: r.get("parent_set")?,
            parent_id: parent_id_column
                .map(|column| r.get::<_, Option<i64>>(column))
                .transpose()?
                .flatten(),
            nested_schema: nested_column
                .map(|column| r.get::<_, String>(column))
                .transpose()?
                .unwrap_or_default(),
        })
    }) {
        Ok(rows) => rows.flatten().collect(),
        Err(e) => {
            tracing::warn!("get_dcs_schema: {}", e);
            Vec::new()
        }
    };
    rows
}

/// Рекурсивно собрать наборы под родителем `parent` (индекс строки; `None` —
/// верхний уровень). Свежие строки ссылаются на id родителя. Для прежних
/// строк сохраняем поиск по имени после родителя, используя каждую строку
/// только один раз.
fn build_sets(
    rows: &[DsRow],
    parent: Option<usize>,
    used: &mut [bool],
    include_query: bool,
    with_fields: bool,
) -> Vec<Value> {
    let (parent_name, start) = match parent {
        Some(p) => (rows[p].name.as_str(), p + 1),
        None => ("", 0),
    };
    // Разобрать детей этого уровня целиком до спуска вглубь, чтобы одноимённый
    // вложенный набор не забрал себе соседей.
    let children: Vec<usize> = (start..rows.len())
        .filter(|&i| {
            !used[i]
                && match rows[i].parent_id {
                    Some(id) => parent.is_some_and(|p| rows[p].id == id),
                    None => rows[i].parent == parent_name,
                }
        })
        .collect();
    for &i in &children {
        used[i] = true;
    }
    let mut out = Vec::new();
    for i in children {
        let r = &rows[i];
        let mut m = serde_json::Map::new();
        m.insert("name".into(), json!(r.name.as_str()));
        m.insert("kind".into(), json!(r.kind.as_str()));
        if let Some(ds) = &r.data_source {
            m.insert("data_source".into(), json!(ds));
        }
        if let Some(o) = &r.object_name {
            m.insert("object_name".into(), json!(o));
        }
        match (&r.query, include_query) {
            (Some(q), true) => {
                m.insert("query".into(), json!(q));
            }
            // Без текста запроса — только его длина: объём видно, контекст не тратится.
            (Some(q), false) => {
                m.insert("query_length".into(), json!(q.chars().count()));
            }
            (None, _) => {}
        }
        if with_fields {
            m.insert("fields".into(), r.fields.clone());
        } else {
            let n = r.fields.as_array().map(|a| a.len()).unwrap_or(0);
            m.insert("fields_count".into(), json!(n));
        }
        let items = build_sets(rows, Some(i), used, include_query, with_fields);
        if !items.is_empty() {
            m.insert("items".into(), json!(items));
        }
        out.push(Value::Object(m));
    }
    out
}

/// Объекты, которые макет читает в текстах своих запросов: DISTINCT `to_object`
/// рёбер `link_kind='dcs_query'` владельца по путям этого макета
/// (`from_path` = `«<ИмяМакета>.<ИмяНабора>»`).
fn reads(conn: &rusqlite::Connection, owner: &str, template_name: &str) -> Vec<String> {
    let mut stmt = match conn.prepare(
        "SELECT from_path, to_object FROM data_links \
         WHERE repo = ?1 AND link_kind = 'dcs_query' AND from_object = ?2",
    ) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("get_dcs_schema: {}", e);
            return Vec::new();
        }
    };
    let prefix = format!("{}.", template_name);
    let mut out: BTreeSet<String> = BTreeSet::new();
    if let Ok(rows) = stmt.query_map(params![REPO, owner], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) {
        for (from_path, to_object) in rows.flatten() {
            if from_path == template_name || from_path.starts_with(&prefix) {
                out.insert(to_object);
            }
        }
    }
    out.into_iter().collect()
}

/// Разделить прочитанные цели на объекты из перечня метаданных и остальные.
/// Отсутствие в перечне не доказывает ошибку извлечения: внешний макет читает
/// объекты другой конфигурации, поэтому такие цели не выбрасываются, а идут
/// со статусом: `standard_attribute_name` — имя совпадает со стандартным
/// реквизитом (`ChartOfAccounts.DeletionMark`: скорее поле, чем объект),
/// `not_in_metadata` — прочие.
fn split_reads(conn: &rusqlite::Connection, targets: Vec<String>) -> (Vec<String>, Vec<Value>) {
    let mut confirmed = Vec::new();
    let mut unconfirmed = Vec::new();
    for target in targets {
        if crate::tools::resolve_object_name(conn, &target).is_some() {
            confirmed.push(target);
            continue;
        }
        let name = target.split_once('.').map_or("", |(_, name)| name);
        let status = if is_standard_attribute(name) {
            "standard_attribute_name"
        } else {
            "not_in_metadata"
        };
        unconfirmed.push(json!({ "object": target, "status": status }));
    }
    (confirmed, unconfirmed)
}

/// Имя стандартного реквизита объектов (рус./англ., без учёта регистра).
fn is_standard_attribute(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "ссылка",
        "ref",
        "пометкаудаления",
        "deletionmark",
        "код",
        "code",
        "наименование",
        "description",
        "дата",
        "date",
        "номер",
        "number",
        "проведен",
        "posted",
        "владелец",
        "owner",
        "родитель",
        "parent",
        "предопределенный",
        "predefined",
        "этогруппа",
        "isfolder",
        "регистратор",
        "recorder",
        "период",
        "period",
        "номерстроки",
        "linenumber",
        "активность",
        "active",
    ];
    NAMES.contains(&name.to_lowercase().as_str())
}

/// Подсказка к «не найдено». Три разных случая — три разных действия:
/// владелец без схем компоновки, общий макет и имя, которого нет вовсе.
fn not_found_hint(conn: &rusqlite::Connection, input: &str) -> String {
    let object_exists = conn
        .query_row(
            "SELECT 1 FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
            params![REPO, input],
            |_| Ok(()),
        )
        .is_ok();
    if object_exists {
        return format!(
            "Объект '{}' есть в перечне, но схем компоновки у него в индексе нет. \
             Перечислите его макеты запросом bsl_sql \
             \"SELECT full_name FROM metadata_objects WHERE meta_type='Template' \
             AND full_name LIKE '{}.Template.%'\" — схемой компоновки будет тот, у которого \
             в attributes_json template_type='DataCompositionSchema'.",
            input, input
        );
    }
    if input.starts_with("CommonTemplate.") {
        return format!(
            "Общий макет '{}' не найден среди схем компоновки. Проверьте имя либо \
             посмотрите, что вообще попало в индекс — bsl_sql \"SELECT template_full_name, \
             content_file FROM dcs_schemas\" (в таблицу идут только макеты вида \
             «Схема компоновки данных»; у общего макета владельцем записан он сам).",
            input
        );
    }
    format!(
        "Ни макета, ни объекта-владельца '{}' в индексе нет. Уточните имя: \
         'Report.Отчет.Template.Схема' — макет, 'Report.Отчет' — владелец. \
         Перечень владельцев отдаёт bsl_sql \"SELECT DISTINCT owner_full_name FROM dcs_schemas\".",
        input
    )
}

/// Что именно пришлось урезать, чтобы уложиться в бюджет.
#[derive(Default)]
struct ShrinkState {
    queries_truncated: bool,
    fields_omitted: bool,
    sections_omitted: bool,
}

impl ShrinkState {
    fn any(&self) -> bool {
        self.queries_truncated || self.fields_omitted || self.sections_omitted
    }
}

fn payload_size(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.len()).unwrap_or(0)
}

/// Ужать ответ под `budget` байт. Порядок ступеней задан: (1) тексты запросов
/// до `query_length` + `query_truncated`; (2) `fields` внутри наборов →
/// `fields_omitted` + `fields_count`; (3) секции `calculated_fields` / `totals`
/// / `parameters` / `variants` целиком → `<секция>_omitted` + `<секция>_count`.
/// Опознание (`template_full_name`, `owner`, `content_file`) и счётчики не
/// урезаются никогда. `budget == 0` → no-op.
fn shrink(mut value: Value, budget: usize) -> (Value, ShrinkState) {
    let mut state = ShrinkState::default();
    if budget == 0 || payload_size(&value) <= budget {
        return (value, state);
    }
    state.queries_truncated = truncate_queries(&mut value);
    if payload_size(&value) <= budget {
        return (value, state);
    }
    state.fields_omitted = omit_fields(&mut value);
    if payload_size(&value) <= budget {
        return (value, state);
    }
    state.sections_omitted = omit_sections(&mut value);
    (value, state)
}

/// Ступень 1: у каждого объекта ключ `query` (строка) заменяется парой
/// `query_length` + `query_truncated`.
fn truncate_queries(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            if let Some(Value::String(q)) = map.remove("query") {
                map.insert("query_length".into(), json!(q.chars().count()));
                map.insert("query_truncated".into(), json!(true));
                changed = true;
            }
            for child in map.values_mut() {
                changed |= truncate_queries(child);
            }
            changed
        }
        Value::Array(arr) => {
            let mut changed = false;
            for e in arr.iter_mut() {
                changed |= truncate_queries(e);
            }
            changed
        }
        _ => false,
    }
}

/// Ступень 2: `fields` набора заменяется парой `fields_omitted` + `fields_count`.
fn omit_fields(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            if map.contains_key("fields") {
                let n = map
                    .get("fields")
                    .and_then(|f| f.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                map.remove("fields");
                map.insert("fields_count".into(), json!(n));
                map.insert("fields_omitted".into(), json!(true));
                changed = true;
            }
            for child in map.values_mut() {
                changed |= omit_fields(child);
            }
            changed
        }
        Value::Array(arr) => {
            let mut changed = false;
            for e in arr.iter_mut() {
                changed |= omit_fields(e);
            }
            changed
        }
        _ => false,
    }
}

/// Ступень 3: целые секции — с их счётчиком рядом.
const OMIT_SECTIONS: &[&str] = &["calculated_fields", "totals", "parameters", "variants"];

fn omit_sections(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for section in OMIT_SECTIONS {
                if !map.contains_key(*section) {
                    continue;
                }
                let n = map
                    .get(*section)
                    .and_then(|x| x.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                map.remove(*section);
                map.insert(format!("{}_count", section), json!(n));
                map.insert(format!("{}_omitted", section), json!(true));
                changed = true;
            }
            for child in map.values_mut() {
                changed |= omit_sections(child);
            }
            changed
        }
        Value::Array(arr) => {
            let mut changed = false;
            for e in arr.iter_mut() {
                changed |= omit_sections(e);
            }
            changed
        }
        _ => false,
    }
}

/// Подсказка при ужатом ответе: называет ОБА числа (полный размер и бюджет) и
/// конкретную ручку `max_response_bytes=<с запасом>`. Общий совет без чисел
/// слабая модель не выполняет.
fn shrink_hint(full_bytes: usize, budget: usize) -> String {
    let kb = |b: usize| (b + 512) / 1024;
    let suggested = (full_bytes / 1000 + 2) * 1000;
    format!(
        "Ответ ужат под бюджет: полный ответ ≈{} КБ ({} байт) при бюджете {} КБ ({} байт). \
         Повторите тот же вызов с max_response_bytes={} — потолок сервера выше. Порядок \
         урезания: сначала тексты запросов (query_length + query_truncated), затем поля \
         наборов (fields_omitted + fields_count), затем секции целиком (<секция>_omitted + \
         <секция>_count). Опознание (template_full_name/owner/content_file) и счётчики не \
         урезаются никогда; узкую выборку даёт sections=['parameters'] и т.п.",
        kb(full_bytes),
        full_bytes,
        kb(budget),
        budget,
        suggested
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn имя_принимается_из_всех_синонимов_ключа() {
        for key in ["full_name", "object", "name", "template"] {
            let args = json!({ "repo": "ut", key: "Report.Отчет.Template.Схема" });
            assert_eq!(
                full_name_arg(&args).as_deref(),
                Some("Report.Отчет.Template.Схема"),
                "ключ {key}"
            );
        }
        assert_eq!(
            full_name_arg(&json!({ "repo": "ut", "object": "   " })),
            None
        );
        assert_eq!(full_name_arg(&json!({ "repo": "ut" })), None);
    }

    #[test]
    fn fields_трактуются_как_наборы() {
        assert!(want_data_sets(None));
        assert!(want_data_sets(Some(&["fields".to_string()])));
        assert!(want_data_sets(Some(&["data_sets".to_string()])));
        assert!(!want_data_sets(Some(&["parameters".to_string()])));
        assert!(want_key(Some(&["parameters".to_string()]), "parameters"));
        assert!(!want_key(Some(&["parameters".to_string()]), "links"));
    }

    #[test]
    fn урезание_идёт_по_порядку_и_бережёт_опознание() {
        let value = json!({
            "template_full_name": "Report.От.Template.С",
            "owner": "Report.От",
            "content_file": "Reports/От/Templates/С/Ext/Template.xml",
            "parameters_count": 1,
            "data_sets": [
                { "name": "Н", "query": "ОЧЕНЬ ДЛИННЫЙ ТЕКСТ ЗАПРОСА", "fields": [ {"name": "A"} ] }
            ],
            "parameters": [ { "name": "П" } ]
        });
        let (v, st) = shrink(value, 1);
        assert!(st.any());
        assert!(st.queries_truncated);
        assert!(st.fields_omitted);
        assert!(st.sections_omitted);
        // Опознание неприкосновенно.
        assert_eq!(
            v["template_full_name"].as_str(),
            Some("Report.От.Template.С")
        );
        assert_eq!(v["owner"].as_str(), Some("Report.От"));
        assert!(v["content_file"].is_string());
        // Ступени отработали:
        assert!(v["data_sets"][0]["query_length"].is_number());
        assert_eq!(v["data_sets"][0]["query_truncated"].as_bool(), Some(true));
        assert_eq!(v["data_sets"][0]["fields_omitted"].as_bool(), Some(true));
        assert_eq!(v["parameters_omitted"].as_bool(), Some(true));
        assert_eq!(v["parameters_count"].as_u64(), Some(1));
    }

    fn ds(name: &str, kind: &str, parent: &str) -> DsRow {
        DsRow {
            id: 0,
            name: name.into(),
            kind: kind.into(),
            data_source: None,
            object_name: None,
            query: None,
            fields: json!([]),
            parent: parent.into(),
            parent_id: None,
            nested_schema: String::new(),
        }
    }

    #[test]
    fn одноимённые_объединения_сохраняют_своих_детей() {
        let rows = [
            DsRow {
                id: 1,
                ..ds("Общий", "union", "")
            },
            DsRow {
                id: 2,
                parent_id: Some(1),
                ..ds("Первый", "query", "Общий")
            },
            DsRow {
                id: 3,
                ..ds("Общий", "union", "")
            },
            DsRow {
                id: 4,
                parent_id: Some(3),
                ..ds("Второй", "query", "Общий")
            },
        ];
        let mut used = [false; 4];
        let result = build_sets(&rows, None, &mut used, true, true);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["items"][0]["name"], "Первый");
        assert_eq!(result[1]["items"][0]["name"], "Второй");
        assert_eq!(result[0]["items"].as_array().unwrap().len(), 1);
        assert_eq!(result[1]["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn вложенный_набор_с_именем_объединения_не_зацикливает() {
        // Порядок строк как в индексе для типового Report.Запасы.
        let rows = vec![
            ds("НаборДанных3", "union", ""),
            ds("НаборДанных1", "query", "НаборДанных3"),
            ds("НаборДанных3", "query", "НаборДанных3"),
            ds("НаборДанных2", "query", ""),
        ];
        let mut used = vec![false; rows.len()];
        let v = json!(build_sets(&rows, None, &mut used, true, true));
        assert_eq!(v.as_array().map(|a| a.len()), Some(2), "{v}");
        assert_eq!(v[0]["kind"].as_str(), Some("union"));
        let items = v[0]["items"].as_array().expect("items у объединения");
        assert_eq!(items.len(), 2, "{v}");
        assert_eq!(items[0]["name"].as_str(), Some("НаборДанных1"));
        assert_eq!(items[1]["name"].as_str(), Some("НаборДанных3"));
        assert_eq!(items[1]["kind"].as_str(), Some("query"));
        assert!(items[1].get("items").is_none(), "{v}");
        assert_eq!(v[1]["name"].as_str(), Some("НаборДанных2"));
        assert!(used.iter().all(|&u| u));
    }

    #[test]
    fn вложенное_объединение_собирает_своих_детей() {
        let rows = vec![
            ds("О", "union", ""),
            ds("Вн", "union", "О"),
            ds("А", "query", "Вн"),
            ds("Б", "query", "О"),
        ];
        let mut used = vec![false; rows.len()];
        let v = json!(build_sets(&rows, None, &mut used, true, true));
        assert_eq!(v[0]["items"][0]["name"].as_str(), Some("Вн"));
        assert_eq!(v[0]["items"][0]["items"][0]["name"].as_str(), Some("А"));
        assert_eq!(v[0]["items"][1]["name"].as_str(), Some("Б"));
    }

    /// Наборы вложенных схем не попадают в корень, одноимённые наборы разных
    /// вложений остаются раздельными, отбор секций действует и внутри.
    #[test]
    fn вложенные_схемы_собирают_свои_наборы() {
        let nested = json!([
            {
                "name": "Первая",
                "title": "Первая схема",
                "schema": {
                    "templates_count": 0,
                    "parameters": [ { "name": "П1", "available_as_field": true } ],
                    "nested_schemas": [
                        { "name": "Глубокая", "schema": { "templates_count": 0 } }
                    ]
                }
            },
            { "name": "Вторая", "schema": { "templates_count": 0 } }
        ]);
        assert_eq!(count_nested(&nested), 3);
        let row = |id: i64, name: &str, nested: &str| DsRow {
            id,
            nested_schema: nested.into(),
            query: Some(format!("ВЫБРАТЬ {id}")),
            ..ds(name, "query", "")
        };
        let mut rows = vec![
            row(1, "Корень", ""),
            row(2, "НаборДанных1", "Первая"),
            row(3, "НаборДанных1", "Первая.Глубокая"),
            row(4, "НаборДанных1", "Вторая"),
        ];
        let view = SetsView {
            include_query: true,
            with_fields: true,
        };
        let root = take_sets(&mut rows, "", view);
        assert_eq!(root.len(), 1);
        assert_eq!(root[0]["name"], "Корень");
        let out = nested_payload(&nested, "", &mut rows, None, view);
        assert!(rows.is_empty(), "каждая строка досталась своей схеме");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["path"], "Первая");
        assert_eq!(out[0]["title"], "Первая схема");
        assert_eq!(out[0]["data_sets"][0]["query"], "ВЫБРАТЬ 2");
        assert_eq!(out[0]["parameters"][0]["name"], "П1");
        assert_eq!(out[0]["links"], json!([]));
        assert_eq!(out[0]["nested_schemas"][0]["path"], "Первая.Глубокая");
        assert_eq!(
            out[0]["nested_schemas"][0]["data_sets"][0]["query"],
            "ВЫБРАТЬ 3"
        );
        assert_eq!(out[1]["data_sets"][0]["query"], "ВЫБРАТЬ 4");
        assert_eq!(out[1]["data_sets_count"], 1);

        // Отбор секций: без data_sets — только счётчик, без parameters — без них.
        let mut rows = vec![row(2, "НаборДанных1", "Первая")];
        let only = ["variants".to_string()];
        let out = nested_payload(&nested, "", &mut rows, Some(&only), view);
        assert!(out[0].get("data_sets").is_none());
        assert!(out[0].get("parameters").is_none());
        assert_eq!(out[0]["data_sets_count"], 1);
        assert_eq!(out[0]["variants"], json!([]));
    }

    /// Старый индекс (без колонок parent_id и nested_schema): все наборы
    /// читаются корневыми, запрос не падает.
    #[test]
    fn строки_старого_индекса_читаются_корневыми() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dcs_datasets (
               id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL,
               template_full_name TEXT NOT NULL, data_set_name TEXT NOT NULL,
               kind TEXT NOT NULL DEFAULT 'query', data_source TEXT, object_name TEXT,
               query_text TEXT, fields_json TEXT, parent_set TEXT NOT NULL DEFAULT '');
             INSERT INTO dcs_datasets (repo, template_full_name, data_set_name, query_text)
             VALUES ('default', 'Report.Т.Template.С', 'Набор', 'ВЫБРАТЬ 1');",
        )
        .unwrap();
        let mut rows = load_dataset_rows(&conn, "Report.Т.Template.С");
        assert_eq!(rows.len(), 1);
        let view = SetsView {
            include_query: true,
            with_fields: true,
        };
        let sets = take_sets(&mut rows, "", view);
        assert_eq!(sets[0]["name"], "Набор");
        assert_eq!(sets[0]["query"], "ВЫБРАТЬ 1");
    }

    /// #127: цель вне перечня не теряется, а уходит в отдельный список со
    /// статусом; объект перечня в другом регистре подтверждается.
    #[test]
    fn reads_делятся_на_подтверждённые_и_прочие() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        for (full, kind, name) in [
            ("InformationRegister.Цены", "InformationRegister", "Цены"),
            ("Catalog.Номенклатура", "Catalog", "Номенклатура"),
        ] {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', ?1, ?2, ?3)",
                rusqlite::params![full, kind, name],
            )
            .unwrap();
        }
        crate::schema::backfill_metadata_object_keys(&conn).unwrap();
        let (confirmed, unconfirmed) = split_reads(
            &conn,
            vec![
                "Catalog.номенклатура".into(),
                "ChartOfAccounts.DeletionMark".into(),
                "Document.ВнешнийДокумент".into(),
                "InformationRegister.Цены".into(),
            ],
        );
        assert_eq!(
            confirmed,
            ["Catalog.номенклатура", "InformationRegister.Цены"]
        );
        assert_eq!(
            unconfirmed,
            [
                json!({ "object": "ChartOfAccounts.DeletionMark", "status": "standard_attribute_name" }),
                json!({ "object": "Document.ВнешнийДокумент", "status": "not_in_metadata" }),
            ]
        );
    }

    #[test]
    fn бюджет_ноль_ничего_не_трогает() {
        let value = json!({ "data_sets": [ { "query": "X" } ] });
        let (v, st) = shrink(value, 0);
        assert!(!st.any());
        assert_eq!(v["data_sets"][0]["query"].as_str(), Some("X"));
    }

    #[test]
    fn подсказка_называет_оба_числа_и_ручку() {
        let h = shrink_hint(123456, 16384);
        assert!(h.contains("123456"), "{h}");
        assert!(h.contains("16384"), "{h}");
        assert!(h.contains("max_response_bytes=125000"), "{h}");
    }
}
