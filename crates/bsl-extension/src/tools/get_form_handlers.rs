// MCP-tool `get_form_handlers` — возвращает обработчики событий формы 1С по
// (owner_full_name, form_name) либо все формы объекта сразу, если form_name
// не задан.
//
// Источник: таблица `metadata_forms`, заполняется
// `index_extras::index_metadata_forms` (этап 4c) из Form.xml-файлов
// в выгрузке конфигурации.
//
// Размер ответа: у крупной формы сотни обработчиков (замер по восьми
// конфигурациям — до 42 КБ на одну форму при бюджете 48 КБ, то есть запас
// всего 12 %), а у объекта с 255 формами полный список — 242 КБ. Поэтому обе
// ветки ужимаются одинаково: не влезли — отдаём перечень с числами и готовый
// вызов за нужным куском.

use code_index_core::mcp::page;
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::mcp::cap::{fold_to_budget, next_call_hint, resolve_request_budget};
use rusqlite::params;
use serde_json::{json, Value};

pub struct GetFormHandlersTool;

impl IndexTool for GetFormHandlersTool {
    fn name(&self) -> &str {
        "get_form_handlers"
    }

    fn description(&self) -> &str {
        "Возвращает обработчики событий управляемой формы 1С — тройки \
         (event, handler, element), где element — элемент формы, которому \
         принадлежит обработчик (нет поля — обработчик самой формы). \
         form_name НЕобязателен: без него возвращаются обработчики ВСЕХ форм \
         объекта одним вызовом (на объекте с 255 формами — сотни килобайт, \
         поэтому при нехватке бюджета вернётся перечень форм с числом \
         обработчиков и готовый вызов за нужной формой). \
         Крупные формы отдают сотни записей: сузить выдачу параметром element. \
         Если Form.xml не разобран, возвращает form_xml_errors с путём и диагностикой. \
         For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": {
                    "type": "string",
                    "description": "Алиас репозитория"
                },
                "owner_full_name": {
                    "type": "string",
                    "description": "Полное имя владельца формы — 'Document.РеализацияТоваровУслуг' или в формате папки выгрузки 'Documents.РеализацияТоваровУслуг' (принимаются оба)"
                },
                "form_name": {
                    "type": "string",
                    "description": "Имя формы — то, что было каталогом внутри Forms/, например 'ФормаДокумента'. Без параметра возвращаются все формы объекта."
                },
                "element": {
                    "type": "string",
                    "description": "Необязательный фильтр по элементу формы: имя элемента ('СуммаДокумента') — только его обработчики; пустая строка — только обработчики самой формы. Без параметра возвращаются все. Работает вместе с form_name."
                },
                "include_event_xml": {"type":"boolean","description":"Добавить исходное имя события из индексированного Form.xml"},
                "list": crate::tools::list_schema(),
                "offset": crate::tools::offset_schema(),
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Бюджет размера ЭТОГО ответа в байтах — перекрывает серверный на один вызов. Применяй, когда пришёл перечень вместо обработчиков: повтори тот же вызов с большим значением. Запрос сверх серверного потолка зажимается до потолка."
                }
            },
            "required": ["repo", "owner_full_name"]
        })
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
            use unicode_normalization::UnicodeNormalization;
            let owner = match args.get("owner_full_name").and_then(|v| v.as_str()) {
                Some(s) => crate::code_usages::normalize_object_ref(s)
                    .nfc()
                    .collect::<String>(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'owner_full_name' (string)"
                    }));
                }
            };
            let form_name = args
                .get("form_name")
                .and_then(|v| v.as_str())
                .map(|s| s.nfc().collect::<String>());
            let offset = crate::tools::offset_arg(&args);
            let list = (offset > 0 || args.get("list").and_then(Value::as_bool) == Some(true))
                .then_some(offset);
            let budget = resolve_request_budget(
                args.get("max_response_bytes")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
            );

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();
            let enrich = |key: &str, form: &str, handlers: &mut Value| {
                if args.get("include_event_xml").and_then(Value::as_bool) != Some(true) {
                    return;
                }
                let Ok(raw)=conn.query_row("SELECT source_paths_json FROM metadata_forms WHERE repo='default' AND owner_full_name=? AND form_name=?",params![key,form],|r|r.get::<_,String>(0)) else{return;};
                if let (Ok(paths), Some(rows)) = (
                    serde_json::from_str::<Vec<String>>(&raw),
                    handlers.as_array_mut(),
                ) {
                    crate::tools::add_form_events(&storage, rows, &paths);
                }
            };

            let namesakes = crate::tools::external_namesakes(conn, &owner);
            let owner = crate::tools::canonical_object_name(conn, &owner);
            let owner_keys = match form_owner_keys(conn, &owner) {
                Ok(keys) => keys,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({"error": format!("database error: {e}")}),
                    );
                }
            };

            if !namesakes.is_empty() {
                let forms = match namesake_forms(conn, &namesakes, form_name.as_deref(), enrich) {
                    Ok(forms) => forms,
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({"error": format!("database error: {e}")}),
                        );
                    }
                };
                // Нет ни у одной из тёзок — обычный ответ ниже назовёт имеющиеся формы.
                if let Some(first) = forms.first().map(|form| form.owner.clone()) {
                    let element = args.get("element").and_then(Value::as_str);
                    let mut forms: Vec<_> = forms.into_iter().map(|f| (f.name, f.rows)).collect();
                    let mut value = if form_name.is_some() && forms[0].1.is_array() {
                        let (name, rows) = forms.remove(0);
                        one_form_response(
                            &first,
                            &name,
                            rows,
                            element,
                            budget.applied,
                            ctx.repo,
                            list,
                        )
                    } else {
                        all_forms_response(&first, forms, budget.applied, ctx.repo, list)
                    };
                    crate::tools::note_namesakes(&mut value, &namesakes);
                    return crate::tools::wrap_with_meta("get_form_handlers", value, Vec::new());
                }
            }

            let Some(form_name) = form_name else {
                // ── Все формы объекта одним вызовом ───────────────────────────
                let mut matched: Option<(String, Vec<(String, Value)>)> = None;
                for key in &owner_keys {
                    match query_all_forms(conn, key) {
                        Ok(forms) if !forms.is_empty() => {
                            matched = Some((key.clone(), forms));
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            return crate::tools::wrap_error(json!({
                                "error": format!("database error: {}", e)
                            }));
                        }
                    }
                }
                let Some((matched_owner, mut forms)) = matched else {
                    return crate::tools::wrap_error(owner_not_found(&owner, ctx.repo));
                };
                for (form, rows) in &mut forms {
                    if rows.is_array() {
                        enrich(&matched_owner, form, rows);
                    }
                }
                let mut value =
                    all_forms_response(&matched_owner, forms, budget.applied, ctx.repo, list);
                if args.get("element").and_then(Value::as_str).is_some() {
                    value["warning"] = json!(
                        "element не применён: отбор по элементу работает только вместе с form_name"
                    );
                }
                return crate::tools::wrap_with_meta("get_form_handlers", value, Vec::new());
            };

            // Имя формы сравнивается без учёта регистра, в ответ идёт имя из базы.
            let form_key = crate::tools::name_key(&form_name);
            let mut found = None;
            let mut query = match prepare_form_query(
                conn,
                "SELECT form_name, handlers_json, parse_errors_json \
                 FROM metadata_forms \
                 WHERE repo = ? AND owner_full_name = ? AND lower(unicode_nfc(form_name)) = ?
                 ORDER BY (form_name = ?) DESC, form_name LIMIT 1",
            ) {
                Ok(query) => query,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({"error": format!("database error: {e}")}),
                    );
                }
            };
            for key in &owner_keys {
                let row =
                    query.query_row(params!["default", key, &form_key, &form_name], read_form);
                match row {
                    Ok((stored_name, handlers)) => {
                        found = Some((key.clone(), stored_name, handlers));
                        break;
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                    Err(e) => {
                        return crate::tools::wrap_error(json!({
                            "error": format!("database error: {}", e)
                        }));
                    }
                }
            }

            let result_value = match found {
                Some((matched_owner, form_name, handlers)) if handlers.is_object() => {
                    json!({
                        "owner_full_name": matched_owner,
                        "canonical_owner_full_name": canonical_owner(&matched_owner),
                        "form_name": form_name,
                        "error": handlers["error"],
                        "form_xml_errors": handlers["form_xml_errors"],
                        "handlers_included": false
                    })
                }
                Some((matched_owner, form_name, mut handlers)) => {
                    enrich(&matched_owner, &form_name, &mut handlers);
                    let element_filter = args.get("element").and_then(|v| v.as_str());
                    one_form_response(
                        &matched_owner,
                        &form_name,
                        handlers,
                        element_filter,
                        budget.applied,
                        ctx.repo,
                        list,
                    )
                }
                None => {
                    // Умная ошибка: если владелец есть, но формы с таким именем
                    // нет — показать его реальные формы; если владельца нет
                    // вовсе — подсказать формат и как проверить имя.
                    let mut available: Vec<String> = Vec::new();
                    for key in &owner_keys {
                        let stmt = conn.prepare(
                            "SELECT form_name FROM metadata_forms \
                             WHERE repo = ? AND owner_full_name = ? \
                             ORDER BY form_name",
                        );
                        if let Ok(mut stmt) = stmt {
                            let rows =
                                stmt.query_map(params!["default", key], |r| r.get::<_, String>(0));
                            if let Ok(rows) = rows {
                                available.extend(rows.flatten());
                            }
                        }
                        if !available.is_empty() {
                            break;
                        }
                    }
                    if available.is_empty() {
                        owner_not_found(&owner, ctx.repo)
                    } else {
                        json!({
                            "error": format!(
                                "form not found: owner='{}', form_name='{}', repo='{}'",
                                owner, form_name, ctx.repo
                            ),
                            "available_forms": available,
                        })
                    }
                }
            };
            crate::tools::wrap_with_meta("get_form_handlers", result_value, Vec::new())
        })
    }
}

/// Файловые формы обычно привязаны к имени папки выгрузки (`Documents.X`).
/// Если точных ключей нет, резолвим имя из самих форм. Метаданные владельца
/// могут отсутствовать, а старые индексы сохраняют исходное написание имени.
fn form_owner_keys(conn: &rusqlite::Connection, owner: &str) -> rusqlite::Result<Vec<String>> {
    let mut keys = vec![owner.to_string()];
    if let Some((meta_type, name)) = owner.split_once('.') {
        if let Some(folder) = crate::tools::meta_type_to_folder(meta_type) {
            let candidate = format!("{folder}.{name}");
            if candidate != owner {
                keys.push(candidate);
            }
        }
    }
    let mut exact = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM metadata_forms WHERE repo = 'default' AND owner_full_name = ?1)",
    )?;
    for key in &keys {
        if exact.query_row([key], |r| r.get::<_, bool>(0))? {
            return Ok(keys);
        }
    }
    let mut fallback = conn.prepare_cached(
        "SELECT owner_full_name FROM metadata_forms
         WHERE repo = 'default' AND lower(unicode_nfc(owner_full_name)) = ?1
         ORDER BY owner_full_name LIMIT 1",
    )?;
    let mut resolved = Vec::new();
    for key in keys {
        let rows = fallback.query_map([crate::tools::name_key(&key)], |r| r.get(0))?;
        for row in rows {
            resolved.push(row?);
        }
    }
    Ok(resolved)
}

/// Ошибка «владельца нет в индексе» с подсказкой про формат имени.
fn owner_not_found(owner: &str, repo: &str) -> Value {
    json!({
        "error": format!("form not found: owner='{}', repo='{}'", owner, repo),
        "hint": "Владелец не найден в metadata_forms. Формат owner_full_name — \
                 'Document.X' или 'Documents.X' (папка выгрузки). Проверьте имя \
                 объекта через get_object_structure, список форм — \
                 get_object_profile(sections=['forms']).",
    })
}

/// Форма, собранная по внешним обработкам с общим именем.
pub(crate) struct NamesakeForm {
    /// Первая обработка, у которой форма есть.
    pub owner: String,
    pub name: String,
    pub rows: Value,
}

/// Формы обработок-тёзок, одноимённые вместе. У каждого обработчика назван файл его
/// формы: по нему видно, чья она. `enrich` дополняет обработчики одной формы.
pub(crate) fn namesake_forms(
    conn: &rusqlite::Connection,
    namesakes: &[String],
    form_name: Option<&str>,
    enrich: impl Fn(&str, &str, &mut Value),
) -> rusqlite::Result<Vec<NamesakeForm>> {
    let wanted = form_name.map(crate::tools::name_key);
    let mut out: Vec<NamesakeForm> = Vec::new();
    for namesake in namesakes {
        let Some(key) = form_owner_keys(conn, namesake)?.pop() else {
            continue;
        };
        for (name, mut rows) in query_all_forms(conn, &key)? {
            let name_key = crate::tools::name_key(&name);
            if wanted.as_ref().is_some_and(|wanted| *wanted != name_key) {
                continue;
            }
            enrich(&key, &name, &mut rows);
            let path: Option<String> = conn
                .query_row(
                    "SELECT json_extract(source_paths_json, '$[0]') FROM metadata_forms \
                     WHERE repo = 'default' AND owner_full_name = ?1 AND form_name = ?2",
                    params![key, name],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            for handler in rows.as_array_mut().into_iter().flatten() {
                if handler["source_path"].is_null() {
                    handler["source_path"] = json!(path);
                }
            }
            let known = out
                .iter_mut()
                .find(|form| crate::tools::name_key(&form.name) == name_key);
            match (known, rows) {
                (Some(form), Value::Array(more)) => match form.rows.as_array_mut() {
                    Some(rows) => rows.extend(more),
                    None => form.rows = Value::Array(more),
                },
                (Some(_), _) => {}
                (None, rows) => out.push(NamesakeForm {
                    owner: key.clone(),
                    name,
                    rows,
                }),
            }
        }
    }
    Ok(out)
}

/// Все формы владельца: (имя формы, разобранные обработчики).
fn query_all_forms(
    conn: &rusqlite::Connection,
    owner_key: &str,
) -> rusqlite::Result<Vec<(String, Value)>> {
    let mut stmt = prepare_form_query(
        conn,
        "SELECT form_name, handlers_json, parse_errors_json FROM metadata_forms \
         WHERE repo = ? AND owner_full_name = ? ORDER BY form_name",
    )?;
    let rows = stmt.query_map(params!["default", owner_key], read_form)?;
    rows.collect()
}

fn prepare_form_query<'a>(
    conn: &'a rusqlite::Connection,
    sql: &str,
) -> rusqlite::Result<rusqlite::CachedStatement<'a>> {
    match conn.prepare_cached(sql) {
        Err(rusqlite::Error::SqlInputError { msg, .. })
        | Err(rusqlite::Error::SqliteFailure(_, Some(msg)))
            if msg == "no such column: parse_errors_json" =>
        {
            conn.prepare_cached(&sql.replace("parse_errors_json", "NULL"))
        }
        result => result,
    }
}

fn read_form(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Value)> {
    let name = row.get::<_, String>(0)?;
    let errors = row.get::<_, Option<String>>(2)?;
    if let Some(errors) = errors {
        let errors = serde_json::from_str::<Vec<crate::index_extras::FormXmlError>>(&errors)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        return Ok((
            name,
            json!({
                "error": "XML формы не разобран",
                "form_xml_errors": errors
            }),
        ));
    }
    let handlers = row
        .get::<_, Option<String>>(1)?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Ok((name, handlers))
}

/// Сколько элементов в массиве-значении (0 для всего остального).
fn len_of(v: &Value) -> usize {
    v.as_array().map(|a| a.len()).unwrap_or(0)
}

/// Ответ по ВСЕМ формам объекта: обработчики целиком, а если не укладываются —
/// перечень форм с числами и готовый вызов за самой крупной.
fn canonical_owner(owner: &str) -> String {
    if let Some((folder, name)) = owner.split_once('.') {
        if let Some((_, kind)) = crate::index_extras::ALL_OBJECT_FOLDERS
            .iter()
            .find(|(f, _)| *f == folder)
        {
            return format!("{kind}.{name}");
        }
        if matches!(folder, "ExternalDataProcessors" | "ExternalReports") {
            return format!("{}.{name}", &folder[..folder.len() - 1]);
        }
    }
    owner.to_owned()
}
/// Обработчики форм плоским списком. Форма без обработчиков и форма, чьи обработчики
/// не прочитаны, тоже дают запись: иначе список не отличал бы их от отсутствующих.
fn handler_items(forms: &[(String, Value)]) -> Vec<Value> {
    let mut items = Vec::new();
    for (name, handlers) in forms {
        match handlers.as_array() {
            Some(rows) if !rows.is_empty() => items.extend(rows.iter().map(|row| {
                let mut row = row.clone();
                row["form_name"] = json!(name);
                row
            })),
            Some(_) => items.push(json!({"form_name": name, "handlers_count": 0})),
            None => {
                let mut diagnostics = handlers.clone();
                diagnostics["form_name"] = json!(name);
                items.push(diagnostics);
            }
        }
    }
    items
}

fn all_forms_response(
    owner: &str,
    forms: Vec<(String, Value)>,
    budget: usize,
    repo: &str,
    list: Option<usize>,
) -> Value {
    let handlers_total: usize = forms.iter().map(|(_, h)| len_of(h)).sum();
    let top_form = forms
        .iter()
        .filter(|(_, handlers)| handlers.is_array())
        .max_by_key(|(_, h)| len_of(h))
        .map(|(n, _)| n.clone())
        .unwrap_or_default();
    if let Some(offset) = list {
        let head = json!({
            "owner_full_name": owner,
            "canonical_owner_full_name": canonical_owner(owner),
            "forms_total": forms.len(),
            "handlers_total": handlers_total,
        });
        return page::list_page(head, handler_items(&forms), offset, budget);
    }
    let forms_complete = forms.iter().all(|(_, handlers)| handlers.is_array());
    let format_form = |name: &str, value: &Value, full: bool| {
        if value.is_object() {
            let mut diagnostics = value.clone();
            diagnostics["form_name"] = json!(name);
            diagnostics
        } else if full {
            json!({ "form_name": name, "handlers": value })
        } else {
            json!({ "form_name": name, "handlers_count": len_of(value) })
        }
    };
    let map: Vec<Value> = forms
        .iter()
        .map(|(n, h)| format_form(n, h, false))
        .collect();
    let full: Vec<Value> = forms.iter().map(|(n, h)| format_form(n, h, true)).collect();
    let forms_total = full.len();

    let head = |forms_value: Vec<Value>, included: bool| -> Value {
        json!({
            "owner_full_name": owner,"canonical_owner_full_name":canonical_owner(owner),
            "forms": forms_value,
            "forms_total": forms_total,
            "handlers_total": handlers_total,
            "handlers_included": included && forms_complete,
        })
    };
    let full_bytes = serde_json::to_string(&full).map(|s| s.len()).unwrap_or(0);
    let (mut value, folded) = fold_to_budget(head(full, true), head(map, false), budget);
    if folded {
        value["page"] = page::first(None, json!({"list": true}));
    }
    if folded && !top_form.is_empty() {
        let call = next_call_hint(
            "get_form_handlers",
            &[
                ("repo", json!(repo)),
                ("owner_full_name", json!(owner)),
                ("form_name", json!(top_form)),
            ],
        );
        value["hint"] = json!(format!(
            "Формы отданы перечнем: {} форм, обработчиков всего {}, содержимое не включено \
             (целиком ≈{} КБ).\nОбработчики одной формы — 1 вызов:\n{}",
            forms_total,
            handlers_total,
            (full_bytes + 512) / 1024,
            call
        ));
    }
    value
}

/// Ответ по ОДНОЙ форме: обработчики целиком, а если не укладываются — счётчики
/// по элементам формы и готовый вызов за обработчиками самого крупного из них.
fn one_form_response(
    owner: &str,
    form_name: &str,
    handlers: Value,
    element_filter: Option<&str>,
    budget: usize,
    repo: &str,
    list: Option<usize>,
) -> Value {
    let total = len_of(&handlers);
    let known = element_names(&handlers);
    let handlers = match (element_filter, handlers) {
        (Some(filter), Value::Array(items)) => {
            let filter = crate::tools::name_key(filter);
            Value::Array(
                items
                    .into_iter()
                    .filter(|h| {
                        let element = h.get("element").and_then(|v| v.as_str()).unwrap_or("");
                        crate::tools::name_key(element) == filter
                    })
                    .collect(),
            )
        }
        (_, other) => other,
    };
    let shown = len_of(&handlers);
    let missing = match (shown, element_filter) {
        (0, Some("")) => {
            Some("У самой формы обработчиков нет, есть только у элементов.".to_string())
        }
        (0, Some(element)) => Some(format!(
            "У элемента '{element}' обработчиков нет. Элементы с обработчиками: {known}."
        )),
        _ => None,
    };
    if let Some(offset) = list {
        let mut head = json!({
            "owner_full_name": owner,
            "canonical_owner_full_name": canonical_owner(owner),
            "form_name": form_name,
            "handlers_total": total,
        });
        if let Some(hint) = missing {
            head["hint"] = json!(hint);
        }
        let forms = [(form_name.to_string(), handlers)];
        return page::list_page(head, handler_items(&forms), offset, budget);
    }

    // Счётчики по элементам формы: ключ "" — обработчики самой формы.
    let mut by_element = serde_json::Map::new();
    if let Some(items) = handlers.as_array() {
        for h in items {
            let key = h
                .get("element")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let n = by_element.get(&key).and_then(|v| v.as_u64()).unwrap_or(0) + 1;
            by_element.insert(key, json!(n));
        }
    }
    let top_element = by_element
        .iter()
        .filter(|(k, _)| !k.is_empty())
        .max_by_key(|(_, v)| v.as_u64().unwrap_or(0))
        .map(|(k, _)| k.clone())
        .unwrap_or_default();

    let head = |body: (&str, Value), included: bool| -> Value {
        let mut out = json!({
            "owner_full_name": owner,"canonical_owner_full_name":canonical_owner(owner),
            "form_name": form_name,
            "handlers_included": included,
            "handlers_total": total,
        });
        out[body.0] = body.1;
        if element_filter.is_some() {
            out["handlers_shown"] = json!(shown);
        }
        out
    };
    let full_bytes = serde_json::to_string(&handlers)
        .map(|s| s.len())
        .unwrap_or(0);
    let (mut value, folded) = fold_to_budget(
        head(("handlers", handlers), true),
        head(("handlers_by_element", Value::Object(by_element)), false),
        budget,
    );
    if folded {
        value["page"] = page::first(Some(shown), json!({"list": true}));
        let call = next_call_hint(
            "get_form_handlers",
            &[
                ("repo", json!(repo)),
                ("owner_full_name", json!(owner)),
                ("form_name", json!(form_name)),
                ("element", json!(top_element)),
            ],
        );
        value["hint"] = json!(format!(
            "Обработчики отданы счётчиками по элементам формы (ключ \"\" — события самой формы): \
             всего {}, целиком ≈{} КБ.\nОбработчики одного элемента — 1 вызов:\n{}",
            total,
            (full_bytes + 512) / 1024,
            call
        ));
    } else if let Some(hint) = missing {
        value["hint"] = json!(hint);
    }
    value
}

/// Имена элементов формы, у которых есть обработчики, через запятую, первые 20.
fn element_names(handlers: &Value) -> String {
    const SHOWN: usize = 20;
    let names: std::collections::BTreeSet<&str> = handlers
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| h["element"].as_str())
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return "нет".to_string();
    }
    let mut list: Vec<String> = names.iter().take(SHOWN).map(|n| n.to_string()).collect();
    if names.len() > SHOWN {
        list.push(format!("ещё {}", names.len() - SHOWN));
    }
    list.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handlers(n: usize, element: &str) -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "event": format!("Событие{}", i),
                    "handler": format!("Обработчик{}", i),
                    "element": element,
                })
            })
            .collect()
    }

    #[test]
    fn all_forms_returned_whole_while_they_fit() {
        let forms = vec![
            ("ФормаСписка".to_string(), json!(handlers(2, "Список"))),
            ("ФормаДокумента".to_string(), json!(handlers(5, "Сумма"))),
        ];
        let v = all_forms_response("Documents.Реализация", forms, 48_000, "ut", None);
        assert_eq!(v["handlers_included"], json!(true));
        assert_eq!(v["forms_total"], json!(2));
        assert_eq!(v["handlers_total"], json!(7));
        assert_eq!(v["forms"][0]["handlers"][0]["event"], json!("Событие0"));
        assert!(v.get("hint").is_none(), "укладывается — подсказка не нужна");
    }

    #[test]
    fn damaged_form_keeps_diagnostic_in_full_and_compact_lists() {
        let forms = || {
            vec![
                ("Good".to_owned(), json!(handlers(5, "Input"))),
                (
                    "Damaged".to_owned(),
                    json!({
                        "error": "XML формы не разобран",
                        "form_xml_errors": [{"path": "Form.xml", "message": "Form XML, строка 4"}]
                    }),
                ),
            ]
        };
        for budget in [200, 48_000] {
            let result = all_forms_response("Documents.Invoice", forms(), budget, "ut", None);
            assert_eq!(result["handlers_included"], false);
            assert_eq!(result["handlers_total"], 5);
            assert_eq!(result["forms"][1]["form_xml_errors"][0]["path"], "Form.xml");
            assert!(result["forms"][1].get("handlers").is_none());
            assert_eq!(result["forms"][0]["form_name"], "Good");
        }
    }

    #[test]
    fn older_read_only_schema_can_still_return_handlers() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata_forms (
                repo TEXT, owner_full_name TEXT, form_name TEXT, handlers_json TEXT
             );
             INSERT INTO metadata_forms VALUES ('default', 'Documents.Invoice', 'Saved', '[]');
             PRAGMA query_only = ON;",
        )
        .unwrap();
        let forms = query_all_forms(&conn, "Documents.Invoice").unwrap();
        assert_eq!(forms, [("Saved".to_owned(), json!([]))]);
    }

    #[test]
    fn all_forms_folded_to_counts_with_call_for_the_biggest() {
        let forms = vec![
            ("ФормаСписка".to_string(), json!(handlers(2, "Список"))),
            ("ФормаДокумента".to_string(), json!(handlers(40, "Сумма"))),
        ];
        let v = all_forms_response("Documents.Реализация", forms, 500, "ut", None);
        assert_eq!(v["handlers_included"], json!(false));
        assert_eq!(v["forms"][1]["handlers_count"], json!(40));
        assert!(v["forms"][1].get("handlers").is_none());
        let hint = v["hint"].as_str().unwrap();
        assert!(
            hint.contains("form_name='ФормаДокумента'"),
            "подсказка ведёт к самой крупной форме: {hint}"
        );
    }

    /// При неверном имени формы названы все формы владельца, сколько бы их ни было.
    #[tokio::test]
    async fn unknown_form_lists_every_form_of_the_owner() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        for i in 0..70 {
            storage
                .conn()
                .execute(
                    "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
                     VALUES ('default', 'Documents.Т', ?1, '[]')",
                    [format!("Форма{i}")],
                )
                .unwrap();
        }
        let pool = code_index_core::storage::StoragePool::single(storage);
        let ctx = ToolContext {
            repo: "default",
            root_path: None,
            language: Some("bsl"),
            storage: &pool,
        };
        let args = json!({ "owner_full_name": "Documents.Т", "form_name": "НетТакой" });
        let answer = GetFormHandlersTool.execute(args, ctx).await.to_string();
        assert_eq!(answer.matches("\"Форма").count(), 70, "{answer}");
    }

    #[test]
    fn one_form_folds_to_element_counts() {
        let mut items = handlers(30, "Товары");
        items.extend(handlers(3, "Список"));
        let v = one_form_response(
            "Documents.Реализация",
            "ФормаДокумента",
            json!(items),
            None,
            500,
            "ut",
            None,
        );
        assert_eq!(v["handlers_included"], json!(false));
        assert_eq!(v["handlers_total"], json!(33));
        assert_eq!(v["handlers_by_element"]["Товары"], json!(30));
        assert!(v.get("handlers").is_none(), "содержимое не отдаётся");
        let hint = v["hint"].as_str().unwrap();
        assert!(
            hint.contains("element='Товары'"),
            "подсказка ведёт к элементу: {hint}"
        );
    }

    #[test]
    fn one_form_keeps_element_filter_and_counters() {
        let mut items = handlers(3, "Товары");
        items.extend(handlers(2, "Список"));
        let v = one_form_response(
            "Documents.Реализация",
            "ФормаДокумента",
            json!(items),
            Some("Список"),
            48_000,
            "ut",
            None,
        );
        assert_eq!(v["handlers_included"], json!(true));
        assert_eq!(v["handlers_total"], json!(5), "всего до фильтра");
        assert_eq!(v["handlers_shown"], json!(2), "после фильтра");
        assert_eq!(v["handlers"].as_array().unwrap().len(), 2);
    }
}
