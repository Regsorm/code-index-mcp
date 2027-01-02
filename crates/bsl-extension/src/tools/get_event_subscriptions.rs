// MCP-tool `get_event_subscriptions` — возвращает список подписок на
// события 1С (event subscriptions) опционально с фильтрацией.
//
// Источник: таблица `event_subscriptions`, заполняется
// `index_extras::index_event_subscriptions` (этап 4c) из
// EventSubscriptions/<Name>.xml.
//
// Защита контекста: отдаётся СТРАНИЦА набора, а не весь список. Размер страницы
// задаёт бюджет ответа (`[mcp].max_response_bytes` либо параметр вызова
// `max_response_bytes`), `limit` — потолок строк на страницу. Смещение — `offset`;
// рядом с массивом идут `subscriptions_shown/_total/_offset/_has_more`, а в `hint`
// — готовая строка следующего вызова. Без этого полный список (97 подписок на
// центральный документ — около 60 КБ на кириллице) терялся на слепом обрезе
// массивов в `cap_response`: тот делил массив вдвое и оставлял 48 записей из 97
// при счётчике `count: 97` — второго способа получить остаток не было.

use code_index_core::mcp::page;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use super::subscription_sources::{is_extension, SourceResolver};
use crate::xml::event_subscriptions::{
    event_to_russian, parse_raw_event_subscription_xml, SourceTypes,
};
use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::storage::Storage;
use serde_json::{json, Value};

/// Потолок строк по умолчанию. Занижен с 200 до 50: безфильтровый вызов с 200
/// подписками (каждая с sources) раздувал ответ до ~52K токенов; truncated+total
/// в ответе подсказывают сузить фильтр или дослать больший limit.
const DEFAULT_LIMIT: i64 = 50;
/// Жёсткий максимум (защита от выгрузки всех подписок в контекст).
const MAX_LIMIT: i64 = 2000;

/// Допустимые параметры tool'а — неизвестные ключи отклоняются с подсказкой
/// (агент передавал object=… и молча получал ВСЕ подписки вместо фильтра).
const KNOWN_PARAMS: &[&str] = &[
    "repo",
    "handler_module",
    "event",
    "source",
    "exact_only",
    "include_event_xml",
    "limit",
    "offset",
    "max_response_bytes",
];

/// Совпадает ли подписка с фильтром source по её источникам
/// (sources — JSON-массив строк вида "cfg:DocumentObject.ЗаказКлиента").
/// Принимает 'Document.ЗаказКлиента', 'DocumentObject.ЗаказКлиента' или
/// короткое имя 'ЗаказКлиента'; регистр не учитывается (Unicode).
#[cfg(test)]
fn source_matches(sources: &Value, filter: &str) -> bool {
    sources.as_array().is_some_and(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .any(|entry| super::subscription_sources::exact_matches(entry, filter))
    })
}

/// Имя модуля из фильтра в виде индекса: `ОбщийМодуль.X` и `CommonModules.X`
/// → `CommonModule.X`, короткое имя не меняется.
fn module_ref(name: &str) -> String {
    crate::code_usages::normalize_object_ref(name).into_owned()
}

/// Условие «подписка принадлежит модулю»: `?2` — ключ имени с точкой впереди,
/// поэтому подходит и полное имя, и короткое. Конец строки сравнивается
/// буквально: в LIKE знак `_` из имени модуля — подстановка любого символа.
const MODULE_MATCH: &str = "substr('.' || lower(unicode_nfc(handler_module)), -length(?2)) = ?2";

/// События, на которые в индексе есть подписки, по алфавиту.
fn stored_events(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached(
        "SELECT DISTINCT event FROM event_subscriptions \
         WHERE repo = 'default' AND event <> '' ORDER BY event",
    )?
    .query_map([], |row| row.get(0))?
    .collect()
}

pub struct GetEventSubscriptionsTool;

impl IndexTool for GetEventSubscriptionsTool {
    fn name(&self) -> &str {
        "get_event_subscriptions"
    }

    fn description(&self) -> &str {
        "Возвращает список подписок на события 1С: name, event, handler_module, \
         handler_proc, sources. Опциональные фильтры: handler_module, event, \
         source (объект-источник: 'Document.ЗаказКлиента' или короткое имя). \
         Учитывает TypeSet, определяемые типы и расширения; Document.X включает \
         Object/Manager/RecordSet, явный суффикс ограничивает вид. exact_only=true \
         оставляет явные источники. matched_via объясняет совпадение, owner — область. \
         include_event_xml=true добавляет исходное значение Event из индексированного \
         XML Конфигуратора, либо null, если оно недоступно. Поле event остаётся нормализованным. \
         adopted=true — подписка основной конфигурации, заимствованная расширением: \
         её sources — источники, добавленные расширением, а event и handler_* берутся \
         у подписки основной конфигурации (inherited_from — её область) либо null, \
         если ни одна основная конфигурация репозитория такой подписки не определяет \
         или их несколько и событие либо обработчик у них различаются. \
         complete=false и warnings показывают нераскрытые источники, старый индекс \
         и заимствованные подписки, которые фильтр event/handler_module не может проверить. \
         handler_module_found=false — модуля из фильтра нет ни в перечне метаданных, ни в \
         подписках (вероятна опечатка, см. did_you_mean). \
         Выдача ПОСТРАНИЧНАЯ: в ответе subscriptions_shown/_total/_offset/_has_more, \
         а в hint — готовый следующий вызов с offset. Размер страницы ограничен \
         бюджетом ответа ([mcp].max_response_bytes, либо параметр max_response_bytes \
         на один вызов); limit (default 50, max 2000) — потолок строк на страницу. \
         Полный список обходится по offset; одним вызовом — с max_response_bytes \
         и limit побольше. \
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
                "handler_module": {
                    "type": "string",
                    "description": "Опционально: общий модуль обработчика — короткое имя, CommonModule.X или ОбщийМодуль.X"
                },
                "event": {
                    "type": "string",
                    "description": "Опционально: фильтр по событию. Принимает русское имя ('ПриЗаписи', 'ОбработкаПроведения') либо английское ('OnWrite', 'Posting') — нормализуется автоматически"
                },
                "source": {
                    "type": "string",
                    "description": "Опционально: фильтр по объекту-источнику подписки. Принимает 'Document.ЗаказКлиента', 'DocumentObject.ЗаказКлиента', то же по-русски или короткое имя 'ЗаказКлиента'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Потолок строк (default 50, max 2000). При превышении — первые limit + total + truncated=true.",
                    "default": 50,
                    "minimum": 1
                },
                "exact_only": {
                    "type": "boolean",
                    "default": false,
                    "description": "С source возвращать только явные типы, без TypeSet и определяемых типов"
                },
                "include_event_xml": {
                    "type": "boolean",
                    "default": false,
                    "description": "Добавить event_xml с исходным именем события из индексированного XML Конфигуратора. Null для EDT и при недоступном источнике."
                },
                "offset": {
                    "type": "integer",
                    "description": "Смещение в отфильтрованном наборе (по умолчанию 0). Берётся из subscriptions_offset/hint предыдущей страницы",
                    "default": 0,
                    "minimum": 0
                },
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Бюджет ЭТОГО ответа в байтах: перекрывает [mcp].max_response_bytes, но не выше [cap].max_response_bytes_hard. Позволяет забрать весь список одним вызовом",
                    "minimum": 1
                }
            },
            "required": ["repo"]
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
            // Неизвестные параметры → ошибка с перечнем допустимых (а не
            // молчаливое игнорирование с выгрузкой всех подписок в контекст).
            if let Some(obj) = args.as_object() {
                let unknown: Vec<&str> = obj
                    .keys()
                    .map(|k| k.as_str())
                    .filter(|k| !KNOWN_PARAMS.contains(k))
                    .collect();
                if !unknown.is_empty() {
                    return crate::tools::wrap_error(json!({
                        "error": format!("неизвестные параметры: {}", unknown.join(", ")),
                        "hint": "Допустимые фильтры: handler_module (модуль-обработчик), \
                                 event (событие, рус./англ.), source (объект-источник, \
                                 например 'Document.ЗаказКлиента' или короткое имя), exact_only, include_event_xml, limit.",
                    }));
                }
            }
            let handler_module = args
                .get("handler_module")
                .and_then(|v| v.as_str())
                .map(module_ref);
            let module_key = handler_module.as_deref().map(crate::tools::name_key);
            // Второй параметр `MODULE_MATCH`. Строка владеющая, для ToSql.
            let module_suffix = module_key.as_ref().map(|m| format!(".{m}"));
            // Фильтр по событию — двусторонний: в БД событие хранится в русском
            // виде (`ПриЗаписи`), поэтому вход нормализуем тем же маппингом
            // (англ. `OnWrite` → рус., рус./неизвестное — без изменений), чтобы
            // матчились оба варианта.
            let event = args
                .get("event")
                .and_then(|v| v.as_str())
                .map(|s| crate::xml::event_subscriptions::event_filter_to_russian(s).to_string());
            let event_key = event.as_deref().map(crate::tools::name_key);
            // Фильтр по объекту-источнику: применяется в Rust после выборки
            // (sources_json — JSON-массив, SQL LIKE по нему ловит ложные
            // подстроки; подписок в репо сотни, полный проход дёшев).
            // Пустая строка - источник не задан.
            let source = crate::tools::object_value(&args, "source").map(|s| s.to_string());
            let exact_only = args
                .get("exact_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_event_xml = args
                .get("include_event_xml")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit: i64 = args
                .get("limit")
                .and_then(|v| v.as_i64())
                .unwrap_or(DEFAULT_LIMIT)
                .clamp(1, MAX_LIMIT);
            // Смещение по отфильтрованному набору и бюджет одной страницы.
            // Бюджет разрешается тем же способом, что у find_references и
            // get_data_links: клиентский `max_response_bytes` главнее серверного,
            // но не выше потолка `[cap].max_response_bytes_hard`.
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let budget = code_index_core::mcp::cap::resolve_request_budget(
                args.get("max_response_bytes")
                    .and_then(Value::as_u64)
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
            let resolver = match source
                .as_deref()
                .map(|s| SourceResolver::load(conn, s))
                .transpose()
            {
                Ok(r) => r,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({"error":format!("source resolution: {e}")}),
                    )
                }
            };
            let mut warnings = BTreeSet::new();
            let built = code_index_core::storage::schema::index_data_version(conn);
            if built < code_index_core::storage::schema::ROLES_AND_EVENTS_SINCE {
                warnings.insert("reindex_required: source sets, configuration owners and subscriptions adopted by extensions may be missing; rebuild the index with index --force".to_string());
            }
            // Подписки из повреждённого описания в ответе может не быть.
            for (_, path, message) in crate::index_extras::parse_issues(
                conn,
                crate::index_extras::ISSUE_SUBSCRIPTION,
                None,
            ) {
                warnings.insert(format!("subscription_incomplete: {path}: {message}"));
            }

            // Динамический WHERE для опциональных фильтров.
            let mut filter_parts: Vec<&str> = Vec::new();
            if module_key.is_some() {
                filter_parts.push(MODULE_MATCH);
            }
            if event_key.is_some() {
                filter_parts.push("lower(unicode_nfc(event)) = ?");
            }
            // Заимствованная подписка хранит событие и обработчик пустыми — их
            // задаёт основная конфигурация. Фильтр по ним проверяется ниже, после
            // того как строка получит событие и обработчик основной конфигурации.
            let where_sql = if filter_parts.is_empty() {
                "repo = ?".to_string()
            } else {
                format!(
                    "repo = ? AND (({}) OR adopted = 1)",
                    filter_parts.join(" AND ")
                )
            };
            // Подписки основы для заимствованных строк читаются по первой такой
            // строке выборки: без заимствований ответ их не касается.
            let mut bases: Option<std::collections::HashMap<String, Option<AdoptedBase>>> = None;

            // Базовые параметры WHERE (без LIMIT) — пересобираются для data и count
            // запросов (Vec<&dyn ToSql> не клонируется). Замыкание захватывает
            // владеющие строки, которые живут до конца блока.
            let base_params = || -> Vec<&dyn rusqlite::ToSql> {
                let mut v: Vec<&dyn rusqlite::ToSql> = vec![&"default" as &dyn rusqlite::ToSql];
                if let Some(ref m) = module_suffix {
                    v.push(m as &dyn rusqlite::ToSql);
                }
                if let Some(ref e) = event_key {
                    v.push(e as &dyn rusqlite::ToSql);
                }
                v
            };

            // Inspect all rows even without source: omitted rows can contain
            // warnings that affect the completeness of this answer.
            let lim_plus: i64 = -1;
            let data_sql = format!(
                "SELECT name, event, handler_module, handler_proc, sources_json, \
                 owner, source_path, type_sets_json, warnings_json, adopted \
                 FROM event_subscriptions WHERE {} ORDER BY name, owner LIMIT ?",
                where_sql
            );
            let mut data_params = base_params();
            data_params.push(&lim_plus as &dyn rusqlite::ToSql);

            let mut stmt = match conn.prepare(&data_sql) {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("prepare failed: {}", e)
                    }))
                }
            };
            let rows = stmt.query_map(data_params.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, bool>(9)?,
                ))
            });

            let mut out: Vec<Value> = Vec::new();
            let mut xml_paths = Vec::new();
            match rows {
                Ok(iter) => {
                    for row in iter {
                        match row {
                            Ok((
                                name,
                                event,
                                module,
                                proc_,
                                sources,
                                owner,
                                source_path,
                                sets,
                                source_warnings,
                                adopted,
                            )) => {
                                let types = (|| -> serde_json::Result<SourceTypes> {
                                    Ok(SourceTypes {
                                        sources: serde_json::from_str(
                                            sources.as_deref().unwrap_or("[]"),
                                        )?,
                                        type_sets: serde_json::from_str(&sets)?,
                                        warnings: serde_json::from_str(&source_warnings)?,
                                    })
                                })();
                                let types = match types {
                                    Ok(t) => t,
                                    Err(e) => {
                                        warnings.insert(format!("{owner}/{name}: invalid stored source description: {e}"));
                                        continue;
                                    }
                                };
                                let mut row_warnings = BTreeSet::new();
                                row_warnings.extend(types.warnings.iter().cloned());
                                let matched = resolver.as_ref().and_then(|r| {
                                    r.matches(&types, &owner, exact_only, &mut row_warnings)
                                });
                                warnings.extend(
                                    row_warnings
                                        .into_iter()
                                        .map(|w| format!("{owner}/{name}: {w}")),
                                );
                                if resolver.is_some() && matched.is_none() {
                                    continue;
                                }
                                let scoped = if owner.is_empty() {
                                    name.clone()
                                } else {
                                    format!("{owner}/{name}")
                                };
                                let candidate = if adopted && module.is_empty() && proc_.is_empty()
                                {
                                    if bases.is_none() {
                                        match adopted_bases(conn) {
                                            Ok(b) => bases = Some(b),
                                            Err(e) => {
                                                return crate::tools::wrap_error(json!({
                                                    "error": format!("adopted subscriptions: {e}")
                                                }))
                                            }
                                        }
                                    }
                                    bases
                                        .as_ref()
                                        .and_then(|b| b.get(&crate::tools::name_key(&name)))
                                } else {
                                    None
                                };
                                let base = candidate.and_then(Option::as_ref);
                                if candidate.is_some() && base.is_none() {
                                    warnings.insert(format!(
                                        "{scoped}: adopted subscription: several base configurations \
                                         in this repository define a subscription with this name and \
                                         different event or handler, so neither is taken"
                                    ));
                                }
                                let (event, module, proc_) = match base {
                                    Some(b) => (b.event.clone(), b.module.clone(), b.proc_.clone()),
                                    None => (event, module, proc_),
                                };
                                let unresolved = adopted && module.is_empty() && proc_.is_empty();
                                if adopted && (module_key.is_some() || event_key.is_some()) {
                                    if unresolved && candidate.is_none() {
                                        warnings.insert(format!(
                                            "{scoped}: adopted subscription: its event and handler \
                                             are defined in the base configuration, and no base configuration \
                                             in this repository has a subscription with this name, so the \
                                             event/handler_module filter cannot be checked"
                                        ));
                                        continue;
                                    }
                                    if unresolved {
                                        continue;
                                    }
                                    let module_ok = module_key.as_ref().is_none_or(|key| {
                                        let m = crate::tools::name_key(&module);
                                        m == *key || m.ends_with(&format!(".{key}"))
                                    });
                                    let event_ok = event_key
                                        .as_ref()
                                        .is_none_or(|key| crate::tools::name_key(&event) == *key);
                                    if !(module_ok && event_ok) {
                                        continue;
                                    }
                                }
                                // При заданном source полный список источников НЕ печатаем:
                                // мы уже знаем, что запрошенный объект в нём есть, а у глобальных
                                // подписок (ПередЗаписью, ПриЗаписи…) sources — до сотен типов;
                                // эхопечать раздувала ответ (80К+ → срыв лимита вывода). Отдаём
                                // только размер. Без фильтра — полный sources, как раньше.
                                let mut entry = if unresolved {
                                    json!({
                                        "name": name,
                                        "event": Value::Null,
                                        "handler_module": Value::Null,
                                        "handler_proc": Value::Null,
                                        "owner": owner,
                                    })
                                } else {
                                    json!({
                                        "name": name,
                                        "event": event,
                                        "handler_module": module,
                                        "handler_proc": proc_,
                                        "owner": owner,
                                    })
                                };
                                if is_extension(&owner) {
                                    entry["extension"] = json!(owner);
                                }
                                if adopted {
                                    entry["adopted"] = json!(true);
                                }
                                if let Some(b) = base {
                                    entry["inherited_from"] = json!(b.owner);
                                }
                                if include_event_xml {
                                    let xml_path = base
                                        .map_or(source_path.as_str(), |b| b.source_path.as_str());
                                    xml_paths.push(
                                        (!unresolved && !xml_path.is_empty())
                                            .then(|| xml_path.to_owned()),
                                    );
                                }
                                if let Some(matched) = matched {
                                    let n = types.sources.len() + types.type_sets.len();
                                    entry["sources_count"] = json!(n);
                                    entry["matches_source"] = json!(true);
                                    entry["matched_via"] = json!(matched.via);
                                    entry["matched_source"] = json!(matched.source);
                                    if let Some(name) = matched.defined_type {
                                        entry["defined_type"] = json!(name);
                                    }
                                } else {
                                    entry["source_path"] = json!(source_path);
                                    entry["sources"] = json!(types.sources);
                                    entry["type_sets"] = json!(types.type_sets);
                                }
                                out.push(entry);
                            }
                            Err(e) => {
                                return crate::tools::wrap_error(json!({
                                    "error": format!("row error: {}", e)
                                }))
                            }
                        }
                    }
                }
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("query failed: {}", e)
                    }))
                }
            }

            // An empty result needs the same check as a type-wide match.
            // Keep explicit sources authoritative for extension-only exports.
            let has_exact_match = out.iter().any(|entry| entry["matched_via"] == "exact");
            if let Some((resolver, source)) = resolver.as_ref().zip(source.as_deref()) {
                if built >= code_index_core::storage::schema::ROLES_AND_EVENTS_SINCE
                    && !has_exact_match
                {
                    match resolver.missing_qualified_object(conn) {
                        Ok(true) => {
                            warnings.insert(format!(
                                "source_not_found: {source} is absent from indexed metadata. Subscriptions matching a source type set may still be listed"
                            ));
                        }
                        Ok(false) => {}
                        Err(e) => {
                            return crate::tools::wrap_error(
                                json!({"error": format!("source metadata: {e}")}),
                            );
                        }
                    }
                }
            }

            // Страница набора: окно [offset, offset+limit) разрезается по бюджету
            // ответа. `total` и `has_more` считаются по ПОЛНОМУ набору, а не по
            // окну — иначе страница объявила бы конец набора раньше срока.
            let mut page =
                code_index_core::mcp::cap::page_window(out, offset, limit as usize, budget.applied);
            let mut xml_dependencies = BTreeSet::new();
            if include_event_xml {
                // Дополнительное поле увеличивает размер строки. После первого
                // ограничения читаем XML только для возможных строк страницы.
                let paths = &xml_paths[page.offset..page.offset + page.shown];
                for (entry, path) in page.items.iter_mut().zip(paths) {
                    let event_xml = path.as_deref().and_then(|path| {
                        indexed_event_xml(
                            &storage,
                            path,
                            entry["name"].as_str()?,
                            entry["event"].as_str()?,
                        )
                    });
                    entry["event_xml"] = json!(event_xml);
                }
                let enriched = code_index_core::mcp::cap::page_by_bytes(
                    std::mem::take(&mut page.items),
                    0,
                    budget.applied,
                );
                page.items = enriched.items;
                page.shown = enriched.shown;
                page.has_more = page.offset + page.shown < page.total;
                xml_dependencies.extend(paths.iter().take(page.shown).flatten().cloned());
            }
            let shown = page.shown;
            let next_offset = page.next_offset();
            let items = std::mem::take(&mut page.items);

            let mut result = json!({
                "subscriptions": items,
                // count — РЕАЛЬНОЕ число отданных записей (было числом до обрезки:
                // при срабатывании стража ответ говорил 97 при 48 элементах).
                "count": shown,
                "total": page.total,
                "truncated": page.has_more,
                "limit": limit,
                "complete": warnings.is_empty(),
                "warnings_count": warnings.len(),
                "warnings": warnings.into_iter().take(80).collect::<Vec<_>>(),
            });
            // Пустой ответ на имя модуля, которого нет, иначе не отличить от
            // модуля без подписок.
            let missing_module = handler_module.as_deref().and_then(|module| {
                let full = if module.contains('.') {
                    module.to_string()
                } else {
                    format!("CommonModule.{module}")
                };
                // Подписка модуля могла не пройти остальные фильтры.
                let subscribed = || {
                    conn.query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM event_subscriptions \
                             WHERE repo = ?1 AND handler_module <> '' AND {MODULE_MATCH})"
                        ),
                        rusqlite::params!["default", &module_suffix],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
                };
                let listed = || {
                    crate::tools::name_key(&full).starts_with("commonmodule.")
                        && crate::tools::resolve_object_name(conn, &full).is_some()
                };
                let found = page.total > 0 || listed() || subscribed();
                result["handler_module_found"] = json!(found);
                (!found).then(|| {
                    let similar: Vec<String> = crate::tools::similar_object_names(conn, &full)
                        .into_iter()
                        .filter(|name| name.starts_with("CommonModule."))
                        .collect();
                    let see = if similar.is_empty() {
                        ""
                    } else {
                        " (похожие — в did_you_mean)"
                    };
                    result["did_you_mean"] = json!(similar);
                    format!(
                        "Общего модуля '{module}' нет ни в перечне метаданных, ни в подписках, \
                         поэтому пустой ответ не означает, что подписок у модуля нет: проверьте \
                         имя{see}."
                    )
                })
            });
            // Источник с опечаткой: пустой ответ не должен читаться как «подписок нет».
            let missing_source = source.as_ref().filter(|_| page.total == 0).map(|source| {
                format!(
                    "Подписок с источником '{source}' не нашлось: проверьте имя{}. Полное имя \
                         вида Document.Имя сверяется с перечнем метаданных.",
                    if exact_only {
                        " или уберите exact_only — он отбрасывает наборы типов"
                    } else {
                        ""
                    }
                )
            });
            // Событие с опечаткой: сверяемся с событиями самого индекса (#211).
            let missing_event = event_key
                .as_ref()
                .filter(|_| page.total == 0)
                .and_then(|key| {
                    let known = stored_events(conn).ok()?;
                    let found = known
                        .iter()
                        .any(|name| crate::tools::name_key(name) == *key);
                    result["event_found"] = json!(found);
                    (!found && !known.is_empty()).then(|| {
                        format!(
                            "Подписок на такое событие в конфигурации нет. События подписок: {}.",
                            known.join(", ")
                        )
                    })
                });
            if let Some(obj) = result.as_object_mut() {
                page.annotate(obj, "subscriptions");
                if next_offset.is_some() || offset > 0 {
                    obj.insert(
                        "page".into(),
                        page::block(offset, shown, Some(page.total), next_offset, json!({})),
                    );
                }
                if budget.requested.is_some() {
                    obj.insert("response_budget_applied".to_string(), json!(budget.applied));
                }
                if let Some(next) = next_offset {
                    // Подсказка обязана нести фильтры текущего вызова: без них
                    // следующая страница была бы страницей ДРУГОГО набора.
                    let mut call: Vec<(&str, Value)> = vec![("repo", json!(ctx.repo))];
                    if let Some(ref s) = source {
                        call.push(("source", json!(s)));
                    }
                    if let Some(ref e) = event {
                        call.push(("event", json!(e)));
                    }
                    if let Some(ref m) = handler_module {
                        call.push(("handler_module", json!(m)));
                    }
                    if exact_only {
                        call.push(("exact_only", json!(true)));
                    }
                    if include_event_xml {
                        call.push(("include_event_xml", json!(true)));
                    }
                    call.push(("limit", json!(limit)));
                    if let Some(requested) = budget.requested {
                        call.push(("max_response_bytes", json!(requested)));
                    }
                    call.push(("offset", json!(next)));
                    obj.insert(
                        "hint".to_string(),
                        json!(format!(
                            "Показано {} из {} (со смещения {}). Следующая страница — 1 вызов:\n{}",
                            shown,
                            page.total,
                            offset,
                            code_index_core::mcp::cap::next_call_hint(
                                "get_event_subscriptions",
                                &call
                            )
                        )),
                    );
                } else if page.total == 0 {
                    if let Some(hint) = code_index_core::mcp::tools::empty_index_hint(&storage)
                        .map(|hint| json!(hint))
                        .or_else(|| {
                            missing_module
                                .or(missing_event)
                                .or(missing_source)
                                .map(|hint| json!(hint))
                        })
                    {
                        obj.insert("hint".into(), hint);
                    }
                }
            }

            crate::tools::wrap_with_meta(
                "get_event_subscriptions",
                result,
                xml_dependencies.into_iter().collect(),
            )
        })
    }
}

fn indexed_event_xml(storage: &Storage, path: &str, name: &str, event: &str) -> Option<String> {
    let content = crate::tools::indexed_xml(storage, path)?;
    let raw = parse_raw_event_subscription_xml(&content).ok()??;
    (!raw.event.is_empty()
        && crate::tools::name_key(&raw.name) == crate::tools::name_key(name)
        && event_to_russian(&raw.event) == event)
        .then_some(raw.event)
}

/// Событие и обработчик подписки основной конфигурации, которую заимствовало
/// расширение.
struct AdoptedBase {
    owner: String,
    event: String,
    module: String,
    proc_: String,
    source_path: String,
}

/// Подписки основной конфигурации, заимствованные расширениями того же
/// репозитория (выгрузка базы и расширений одним деревом), по ключу имени
/// подписки ([`crate::tools::name_key`]: регистр и NFC). Имя у заимствованного
/// объекта то же, что в основной конфигурации. Строка другого расширения
/// основной не считается. Вызывается один раз за ответ, на первой
/// заимствованной строке выборки. Несколько основных конфигураций с одноимённой
/// подпиской, у которых событие или обработчик различаются, дают `None`: какую
/// заимствовало расширение, по выгрузке не определить. При совпадающих событии
/// и обработчике основой считается область с меньшим именем.
fn adopted_bases(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<std::collections::HashMap<String, Option<AdoptedBase>>> {
    let mut stmt = conn.prepare(
        "SELECT b.name, b.owner, b.event, b.handler_module, b.handler_proc, b.source_path \
         FROM event_subscriptions b \
         WHERE b.repo = ?1 AND b.adopted = 0 AND b.handler_proc <> ''",
    )?;
    let rows = stmt.query_map(["default"], |r| {
        Ok((
            r.get::<_, String>(0)?,
            AdoptedBase {
                owner: r.get(1)?,
                event: r.get(2)?,
                module: r.get(3)?,
                proc_: r.get(4)?,
                source_path: r.get(5)?,
            },
        ))
    })?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let (name, base) = row?;
        if is_extension(&base.owner) {
            continue;
        }
        match out.entry(crate::tools::name_key(&name)) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Some(base));
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                // Имена в 1С регистронезависимы: обработчик, записанный в
                // основах в разном регистре, — один и тот же.
                let key = crate::tools::name_key;
                let same = slot.get().as_ref().is_some_and(|first| {
                    key(&first.event) == key(&base.event)
                        && key(&first.module) == key(&base.module)
                        && key(&first.proc_) == key(&base.proc_)
                });
                if !same {
                    slot.insert(None);
                } else if slot
                    .get()
                    .as_ref()
                    .is_some_and(|first| base.owner < first.owner)
                {
                    slot.insert(Some(base));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{indexed_event_xml, source_matches};
    use code_index_core::mcp::cap::page_window;
    use code_index_core::storage::{models::FileRecord, Storage};
    use serde_json::{json, Value};

    #[test]
    fn event_xml_reads_indexed_xml_1c_code_content() {
        let storage = Storage::open_in_memory().unwrap();
        let path = "EventSubscriptions/FillCheck.xml";
        let xml = "<EventSubscription><Properties><Name>FillCheck</Name>\
                   <Event>FillCheckProcessing</Event><Handler>Module.Proc</Handler>\
                   </Properties></EventSubscription>";
        let id = storage
            .upsert_file(&FileRecord {
                id: None,
                path: path.into(),
                content_hash: "test".into(),
                language: "xml_1c".into(),
                lines_total: 1,
                indexed_at: "2026-01-01 00:00:00".into(),
                mtime: None,
                file_size: Some(xml.len() as i64),
            })
            .unwrap();
        storage.upsert_file_content(id, xml, 4096).unwrap();
        assert_eq!(
            indexed_event_xml(&storage, path, "FillCheck", "ОбработкаПроверкиЗаполнения")
                .as_deref(),
            Some("FillCheckProcessing"),
        );
        assert!(
            indexed_event_xml(&storage, path, "Other", "ОбработкаПроверкиЗаполнения").is_none()
        );
    }

    /// Запись подписки без source-фильтра: те же поля, что отдаёт инструмент.
    fn subs(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "name": format!("Подписка_{}", i),
                    "event": "ПриЗаписи",
                    "handler_module": "CommonModule.Обмен",
                    "handler_proc": format!("Обработчик{}", i),
                    "owner": "cfg",
                })
            })
            .collect()
    }

    /// Регрессия по #25: набор из 97 подписок обходится страницами целиком —
    /// без пропусков, повторов и зацикливания на одном смещении.
    #[test]
    fn page_walks_whole_set_without_gaps_or_repeats() {
        let items = subs(97);
        let mut offset = 0usize;
        let mut seen: Vec<String> = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages < 20, "обход обязан завершиться");
            let page = page_window(items.clone(), offset, 50, 6_000);
            assert!(
                page.shown > 0,
                "пустая страница на offset={offset} — обход зациклится"
            );
            assert_eq!(page.total, 97, "total — размер всего набора");
            for it in &page.items {
                seen.push(it["name"].as_str().unwrap().to_string());
            }
            match page.next_offset() {
                Some(next) => {
                    assert!(next > offset, "курсор двигается вперёд");
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(seen.len(), 97, "весь набор собран");
        let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), 97, "повторов нет");
    }

    /// `limit` — потолок строк на страницу, а не размер набора: маркеры должны
    /// говорить правду (97 в total, has_more=true, next=limit).
    #[test]
    fn limit_caps_rows_and_markers_stay_honest() {
        let page = page_window(subs(97), 0, 10, 1_000_000);
        assert_eq!(page.shown, 10, "limit — потолок строк на страницу");
        assert_eq!(page.total, 97, "total — размер всего набора");
        assert!(page.has_more);
        assert_eq!(page.next_offset(), Some(10));
    }

    /// Бюджет режет страницу ниже limit — иначе крупный sources-набор рвал бы
    /// ответ клиента (прежнее поведение: 48 записей из 97 без пути к остатку).
    #[test]
    fn budget_shrinks_the_page_below_limit() {
        let page = page_window(subs(97), 0, 2_000, 4_000);
        assert!(
            page.shown > 0 && page.shown < 97,
            "страница по бюджету: {}",
            page.shown
        );
        assert!(page.has_more);
        assert_eq!(page.next_offset(), Some(page.shown));
    }

    /// Смещение за концом набора — пустая страница с честным offset, без паники
    /// и без ложного has_more.
    #[test]
    fn offset_past_the_end_is_empty_and_terminal() {
        let page = page_window(subs(5), 99, 50, 48_000);
        assert_eq!(page.shown, 0);
        assert_eq!(page.offset, 5);
        assert!(!page.has_more);
        assert_eq!(page.next_offset(), None);
    }

    #[test]
    fn source_filter_matches_all_accepted_forms() {
        let sources = json!([
            "cfg:DocumentObject.ЗаказКлиента",
            "cfg:CatalogObject.Контрагенты"
        ]);
        // Singular-тип, тип с суффиксом Object, короткое имя, cfg-префикс, регистр.
        assert!(source_matches(&sources, "Document.ЗаказКлиента"));
        assert!(source_matches(&sources, "DocumentObject.ЗаказКлиента"));
        assert!(source_matches(&sources, "ЗаказКлиента"));
        assert!(source_matches(&sources, "cfg:Document.ЗаказКлиента"));
        assert!(source_matches(&sources, "documentobject.заказклиента"));
        assert!(source_matches(&sources, "ДокументОбъект.ЗаказКлиента"));
        assert!(source_matches(&sources, "документобъект.заказклиента"));
        assert!(source_matches(&sources, "СправочникОбъект.Контрагенты"));
        // Окончание ограничивает вид и по-русски.
        assert!(!source_matches(&sources, "ДокументМенеджер.ЗаказКлиента"));
        assert!(!source_matches(&sources, "СправочникОбъект.ЗаказКлиента"));
        assert!(source_matches(&sources, "Catalog.Контрагенты"));
    }

    #[test]
    fn source_filter_rejects_mismatches() {
        let sources = json!(["cfg:DocumentObject.ЗаказКлиента"]);
        // Чужое имя, чужой тип при совпавшем имени, не-массив.
        assert!(!source_matches(&sources, "Document.ЗаказПоставщику"));
        assert!(!source_matches(&sources, "Catalog.ЗаказКлиента"));
        assert!(!source_matches(&json!(null), "ЗаказКлиента"));
        // Имя — подстрока, а не точное совпадение → не матчится.
        assert!(!source_matches(&sources, "Заказ"));
    }

    /// Одинаковые основы: выбор не зависит от порядка строк в таблице. Точечное
    /// обновление переписывает строку подписки, и основа с меньшим именем может
    /// оказаться позже второй.
    #[test]
    fn identical_bases_choose_smaller_scope_in_any_row_order() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        for owner in ["cf2", "cf1"] {
            conn.execute(
                "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, owner) \
                 VALUES ('default', 'Подписка', 'ПриЗаписи', 'Модуль', 'Процедура', ?1)",
                [owner],
            )
            .unwrap();
        }
        // Без ORDER BY порядок строк — дело SQLite: проверяем оба направления.
        for reverse in ["OFF", "ON"] {
            conn.execute_batch(&format!("PRAGMA reverse_unordered_selects = {reverse}"))
                .unwrap();
            let bases = super::adopted_bases(&conn).unwrap();
            let base = bases[&crate::tools::name_key("Подписка")].as_ref().unwrap();
            assert_eq!(base.owner, "cf1", "reverse_unordered_selects = {reverse}");
        }
    }
}
