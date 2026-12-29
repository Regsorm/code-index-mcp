// MCP-tool `find_references` — ВСЁ, что ссылается на объект метаданных 1С,
// одним вызовом. Объединяет три источника обратных ссылок, собранных
// index_extras:
//
//   * data_links (по to_object_key, idx_dl_to_key) — кто ссылается на объект
//     через реквизиты/измерения (attr/tabular_attr/register_dim/addressing_attr), движения
//     (recorder), владение (owner), ссылки из СВОЙСТВ метаданных
//     (metadata_property: `<MainDataCompositionSchema>` отчёта → его макет),
//     а также состав подсистем/планов обмена и определяемые типы
//     (subsystem_content/exchange_plan_content/defined_type_content) —
//     «структурные» ссылки из метаданных-XML; сюда же идут ссылки на члены
//     объекта из перечня (`Document.X.Attribute.Y`, состав функциональной
//     опции) — см. [`DATA_REFS_WHERE`];
//   * metadata_code_usages (по object_ref) — обращения В КОДЕ (.bsl): менеджер
//     коллекции, тип-ссылка в литерале, путь метаданных в тексте запроса,
//     обращения к общим картинкам (`CommonPicture.X`) и элементам стиля
//     (`StyleItem.X`) — из кода (`БиблиотекаКартинок.X`/`ЦветаСтиля.X`) и из XML
//     выгрузки (`CommonPicture.X`/`style:X`), строковый доступ к общему модулю
//     (`ОбщийМодуль("X")` → `CommonModule.X`),
//     а также вызовы макетов через менеджер объекта
//     (`Справочники.X.ПолучитьМакет(...)` → строка с object_ref = владелец X).
//     Вызовы макетов разрешаются при индексации: голая форма и приёмник-выражение
//     дают ключ `<Владелец>.Template.<Имя>`, метод-форма через менеджер остаётся
//     на ключе владельца с именем макета в member_path;
//   * role_rights (по object_name) — какие роли выдают права на объект.
//
// Заменяет три отдельных запроса (get_data_links direction=in — он ищет точное
// имя, без членов объекта, — bsl_sql по metadata_code_usages и bsl_sql по
// role_rights) одним компактным ответом —
// «карта влияния» объекта: что сломается/затронется при его изменении.
//
// Счётчики (total + разбивка по видам) считаются точно по строкам
// `metadata_code_usages`; примеры (sample) ограничены `limit` на секцию (по
// умолчанию 20), чтобы ответ оставался лёгким для часто-ссылаемых объектов
// (Контрагенты, Номенклатура — тысячи ссылок).
//
// Выдача строк (sample и страницы секции `code_usages`) дедуплицируется по
// ОДНОМУ КОД-САЙТУ (`file_path`, `line`): после сведения макетных каналов один
// сайт даёт ДВЕ строки разных семейств — upstream `manager` (`Справочники.X`) и
// наш `template_call_via_manager` (`Справочники.X.ПолучитьМакет("Y")`), а также
// upstream `picture` и наш `common_picture` для `БиблиотекаКартинок.X`. В
// выдаче остаётся более специфичный вид (см. [`SITE_RANK_SQL`]); счётчики
// секции при этом остаются по строкам индекса (Требование: не менять числа).

use code_index_core::mcp::page;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use code_index_core::extension::{IndexTool, ToolContext};
use rusqlite::params;
use serde_json::{json, Map, Value};

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 200;
/// Таймаут набора запросов (как в bsl_sql): по истечении sqlite3_interrupt
/// обрывает runaway COUNT/GROUP BY на центральных объектах (десятки тысяч рёбер).
const QUERY_TIMEOUT_SECS: u64 = 8;

/// Ранг строки внутри одного код-сайта (`file_path`, `line`) для дедупликации
/// выдачи (D1): обобщённые виды (`manager` — обращение к менеджеру коллекции;
/// `picture` — обращение к библиотеке картинок; `full_name_via_literal` —
/// отдельное полное имя в строке без распознанного назначения, #129)
/// уступают специфичным
/// (`template_call*` — вызов макета, `common_picture`, `style_item`). Внутри
/// одного ранга порядок добивается `usage_kind` и `member_path` — дедуп
/// детерминирован.
///
/// `picture` — вид снятого канала 1.10.0: на свежем индексе такие строки не
/// создаются, значение оставлено для баз, собранных до унификации канала.
const SITE_RANK_SQL: &str =
    "CASE WHEN usage_kind IN ('manager','picture','full_name_via_literal') THEN 1 ELSE 0 END, \
     usage_kind, member_path";

pub struct FindReferencesTool;

impl IndexTool for FindReferencesTool {
    fn name(&self) -> &str {
        "find_references"
    }

    fn description(&self) -> &str {
        concat!(
            "Ссылки на объект метаданных 1С одним вызовом — «карта \
         влияния» (что затронется при изменении объекта). Объединяет три источника: \
         data_refs — структурные ссылки из метаданных (реквизиты/измерения других \
         объектов, движения, владение, состав подсистем/планов обмена, определяемые \
         типы), в том числе ссылки на члены объекта из перечня метаданных (реквизиты, \
         табличные части, измерения, ресурсы, команды, вложенные подсистемы и др.) — у таких \
         строк цель в поле to_object (например, функциональная опция, в состав которой \
         входит 'Document.X.Attribute.Y'); в sample сначала идут ссылки на сам объект. \
         Для имени вне перечня на входе (например, табличной части) ссылки на его реквизиты не \
         собираются: ищется только точное имя. collapsed_composites_in_repo=true — индекс прежней версии: в data_refs могут отсутствовать \
         поля с более чем 30 разными ссылочными целями, нужна перестройка. \
         ",
            super::data_link_scope!(),
            "code_usages — обращения В КОДЕ (менеджер коллекции, тип-ссылка, \
         путь в запросе, полное имя формы, предопределённого значения или пространства \
         блокировки в строке (form_via_literal/predefined_via_literal/data_lock_via_literal), \
         прочее отдельное полное имя в строке вне запроса, навигационная ссылка e1cib/ \
         (full_name_via_literal; часть имени, склеенная через +, остаётся query), \
         обращения к общим картинкам CommonPicture.X и элементам \
         стиля StyleItem.X из кода и XML, строковый доступ к общему модулю \
         ОбщийМодуль(\"X\") → CommonModule.X, вызовы ПолучитьМакет через менеджер \
         объекта); role_rights — какие \
         роли выдают права на объект. Строки code_usages выдаются по одному \
         код-сайту (file_path, line): если на одном сайте есть и обобщённый вид \
         (manager/picture/full_name_via_literal), и специфичный (template_call*/common_picture/\
         style_item), в выдаче остаётся специфичный; total и by_usage_kind при \
         этом считают строки индекса. У каждой \
         секции total + разбивка по видам + примеры (sample, ограничены параметром \
         limit). Объект задаётся канонически: 'Document.РеализацияТоваровУслуг', \
         'Catalog.Контрагенты', 'AccumulationRegister.ТоварыНаСкладах'. data_refs \
         шире get_data_links(direction=in, depth=1): тот ищет точное имя и ссылок на члены \
         объекта не видит. found показывает наличие имени в перечне \
         метаданных. У подчинённых объектов вне перечня тоже бывают ссылки. Если \
         имя отсутствует и все секции пусты, см. did_you_mean. For BSL/1C repositories only."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "object": {
                    "type": "string",
                    "description": "Канонический объект: 'Document.РеализацияТоваровУслуг', 'Catalog.Контрагенты', 'AccumulationRegister.ТоварыНаСкладах' и т.п."
                },
                "limit": {
                    "type": "integer",
                    "description": "Потолок примеров (sample) на секцию (default 20, max 200). На счётчики total не влияет. С section не действует: там размер страницы задаёт max_response_bytes.",
                    "minimum": 1
                },
                "section": {
                    "type": "string",
                    "enum": ["data_refs", "code_usages", "role_rights"],
                    "description": "Вернуть ОДНУ секцию целиком, страницами по размеру ответа, вместо трёх секций с примерами. Так забирают весь список (у центральных объектов это тысячи ссылок): рядом приходят items_shown/_total/_offset/_has_more и готовый вызов следующей страницы."
                },
                "offset": {
                    "type": "integer",
                    "description": "Смещение страницы внутри секции (работает вместе с section). Без параметра — с начала.",
                    "minimum": 0
                },
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Бюджет размера ЭТОГО ответа в байтах — перекрывает серверный на один вызов. Больше бюджет — больше строк в странице."
                }
            },
            "required": ["repo", "object"]
        })
    }

    fn adopt_object_name(&self, args: &mut serde_json::Map<String, Value>) {
        crate::tools::adopt_object_name(self, "object", args);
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
            let object = match crate::tools::object_value(&args, "object") {
                Some(s) => crate::code_usages::normalize_object_ref(s).into_owned(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'object' (string)"
                    }));
                }
            };
            let limit = args
                .get("limit")
                .and_then(|v| v.as_i64())
                .unwrap_or(DEFAULT_LIMIT)
                .clamp(1, MAX_LIMIT);
            // object_ref_key для metadata_code_usages — лоуэркейс с кириллицей
            // (SQLite lower() кириллицу не берёт, поэтому считаем в Rust).
            let object_key = object.to_lowercase();

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Данные ищутся по ключу в нижнем регистре и от написания не зависят,
            // но в ответе показываем имя так, как оно записано в конфигурации:
            // модель копирует его в следующий вызов, и там регистр уже важен.
            let (object, found) = crate::tools::resolve_object(conn, &object);
            // Члены ищутся только у объекта из перечня: иначе имя вида
            // `Document` собрало бы ссылки на все документы.
            let member_owner = found.then_some(object.as_str());

            // interrupt-таймаут против runaway COUNT/GROUP BY на больших
            // data_links / metadata_code_usages (центральные объекты — десятки
            // тысяч рёбер). Тот же паттерн, что в bsl_sql: handle живёт в отдельной
            // задаче, по истечении дёргает sqlite3_interrupt; после сбора гасим.
            let handle = conn.get_interrupt_handle();
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(QUERY_TIMEOUT_SECS)).await;
                handle.interrupt();
            });

            // Режим страниц: одна секция целиком, порциями по размеру ответа.
            // Нужен для центральных объектов, где секция — тысячи строк и
            // примеров недостаточно, а забрать весь список было нечем.
            if let Some(section) = args.get("section").and_then(|v| v.as_str()) {
                let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let budget = code_index_core::mcp::cap::resolve_request_budget(
                    args.get("max_response_bytes")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                );
                let page = query_section_page(
                    conn,
                    &object_key,
                    member_owner,
                    section,
                    offset,
                    budget.applied,
                );
                timer.abort();
                return match page {
                    Ok(Some(SectionPage { items, page, next })) => {
                        let mut out = json!({
                            "object": object,
                            "section": section,
                            "items": items,
                        });
                        // Пустая секция ещё не значит, что имя неверное: у
                        // подчинённого объекта (`Catalog.X.Attribute.Y`) ссылки
                        // бывают только в правах ролей. Как и в общем режиме,
                        // подсказка нужна, когда пусты все три секции.
                        let empty = page.total == 0
                            && !found
                            && matches!(has_any_reference(conn, &object_key), Ok(false));
                        if let Some(hint) =
                            crate::tools::mark_object_found(conn, &mut out, &object, found, empty)
                        {
                            out["hint"] = json!(hint);
                        }
                        if let Some(obj) = out.as_object_mut() {
                            page.annotate(obj, "items");
                            if next.is_some() || offset > 0 {
                                obj.insert(
                                    "page".into(),
                                    page::block(
                                        offset,
                                        page.shown,
                                        // Обращения считаются строками индекса, а показаны местами
                                        // в коде: на одно место бывает несколько строк.
                                        (section != "code_usages").then_some(page.total),
                                        next,
                                        json!({}),
                                    ),
                                );
                            }
                            if let Some(next) = next {
                                let call = code_index_core::mcp::cap::next_call_hint(
                                    "find_references",
                                    &[
                                        ("repo", json!(ctx.repo)),
                                        ("object", json!(&object)),
                                        ("section", json!(section)),
                                        ("offset", json!(next)),
                                    ],
                                );
                                obj.insert(
                                    "hint".to_string(),
                                    json!(format!(
                                        "Показано {} из {}. Следующая страница — 1 вызов:\n{}",
                                        page.shown, page.total, call
                                    )),
                                );
                            }
                        }
                        if section == "data_refs" && !object.starts_with('*') {
                            super::warn_collapsed_refs(conn, &mut out);
                        }
                        // Страница уже набрана по размеру. Общий предел срезал бы её ещё раз, а
                        // продолжение у `code_usages` считается по строкам индекса, а не по
                        // показанным: места на стыке страниц повторялись бы.
                        crate::tools::wrap_with_meta_structural(out, Vec::new(), false)
                    }
                    Ok(None) => crate::tools::wrap_error(json!({
                        "error": format!("unknown section '{}'", section),
                        "hint": "Допустимые значения: data_refs, code_usages, role_rights.",
                    })),
                    Err(e) => crate::tools::wrap_error(json!({
                        "error": format!("database error (section '{}'): {}", section, e)
                    })),
                };
            }

            let data_refs = match query_data_refs(conn, &object_key, member_owner, limit) {
                Ok(v) => v,
                Err(e) => {
                    timer.abort();
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (data_refs): {}", e)
                    }));
                }
            };
            let code_usages = match query_code_usages(conn, &object_key, limit) {
                Ok(v) => v,
                Err(e) => {
                    timer.abort();
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (code_usages): {}", e)
                    }));
                }
            };
            let role_rights = match query_role_rights(conn, &object_key, limit) {
                Ok(v) => v,
                Err(e) => {
                    timer.abort();
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (role_rights): {}", e)
                    }));
                }
            };
            timer.abort();

            // Три нуля у объекта, которого нет в перечне, — не «ссылок нет», а
            // неверное имя: отличаем одно от другого.
            let empty = [&data_refs, &code_usages, &role_rights]
                .iter()
                .all(|section| section["total"].as_i64() == Some(0));
            let mut result = json!({
                "object": object,
                "data_refs": data_refs,
                "code_usages": code_usages,
                "role_rights": role_rights,
            });
            if let Some(hint) =
                crate::tools::mark_object_found(conn, &mut result, &object, found, empty)
            {
                result["hint"] = json!(hint);
            }
            if !object.starts_with('*') {
                super::warn_collapsed_refs(conn, &mut result);
            }
            crate::tools::wrap_with_meta("find_references", result, Vec::new())
        })
    }
}

/// Сколько строк тянуть из базы под одну страницу. Дальше `page_by_bytes`
/// отрежет по бюджету; запас нужен, потому что вес строки заранее неизвестен
/// (путь в коде длиннее пары имён роли и права в разы).
const PAGE_ROWS: i64 = 2_000;

/// Одна секция карты влияния целиком, страницами по размеру ответа.
/// `None` — неизвестное имя секции. Смещение применяется в SQL, а бюджет —
/// уже к вынутым строкам: сколько поместилось, столько и отдаём.
///
/// `next` — смещение СЛЕДУЮЩЕГО вызова. Для `code_usages` оно считается по
/// СЫРЫМ строкам (см. [`query_code_usages_section`]), поэтому не равно
/// `page.next_offset()`: дедуп по сайту уменьшает число отданных строк, но не
/// сдвигает курсор набора.
fn query_section_page(
    conn: &rusqlite::Connection,
    object_key: &str,
    object: Option<&str>,
    section: &str,
    offset: usize,
    budget: usize,
) -> rusqlite::Result<Option<SectionPage>> {
    if section == "code_usages" {
        return query_code_usages_section(conn, object_key, offset, budget).map(Some);
    }
    // У обеих секций один набор параметров: `?3` (имя объекта из перечня или
    // NULL) нужен только условию `data_refs`, страница — `?4`/`?5`. Запрос берёт из набора
    // столько, сколько в нём параметров.
    let (count_sql, rows_sql) = match section {
        "data_refs" => (
            format!("SELECT COUNT(*) FROM data_links WHERE {DATA_REFS_WHERE}"),
            format!(
                "SELECT from_object, from_path, link_kind, \
                 CASE WHEN to_object_key <> ?2 THEN to_object END \
                 FROM data_links WHERE {DATA_REFS_WHERE} \
                 ORDER BY to_object_key <> ?2, link_kind, from_object LIMIT ?4 OFFSET ?5"
            ),
        ),
        "role_rights" => (
            "SELECT COUNT(*) FROM role_rights WHERE repo = ?1 AND object_name_key = ?2".to_string(),
            "SELECT role_name, right_name FROM role_rights \
             WHERE repo = ?1 AND object_name_key = ?2 \
             ORDER BY role_name, right_name LIMIT ?4 OFFSET ?5"
                .to_string(),
        ),
        _ => return Ok(None),
    };

    let offset_param = offset as i64;
    let args: [&dyn rusqlite::ToSql; 5] =
        [&"default", &object_key, &object, &PAGE_ROWS, &offset_param];
    let mut count_stmt = conn.prepare(&count_sql)?;
    let count_args = &args[..count_stmt.parameter_count()];
    let total: i64 = count_stmt.query_row(count_args, |r| r.get(0))?;
    let mut stmt = conn.prepare(&rows_sql)?;
    let rows = stmt.query_map(&args[..stmt.parameter_count()], |r| match section {
        "data_refs" => data_ref_row(r),
        _ => Ok(json!({
            "role_name": r.get::<_, String>(0)?,
            "right_name": r.get::<_, String>(1)?,
        })),
    })?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row?);
    }

    let mut page = code_index_core::mcp::cap::page_by_bytes(items, 0, budget);
    // Смещение и итог берём из запроса, а не из вынутой порции: страница знает
    // только про свои PAGE_ROWS строк и иначе объявила бы конец набора раньше.
    let shown = page.shown;
    page.offset = offset;
    page.total = total.max(0) as usize;
    page.has_more = offset + shown < page.total;
    let next = page.next_offset();
    let items = std::mem::take(&mut page.items);
    Ok(Some(SectionPage {
        items: Value::Array(items),
        page,
        next,
    }))
}

/// Страница секции `code_usages`: строки-обращения дедуплицируются по одному
/// код-сайту (`file_path`, `line`) с приоритетом специфичного вида (D1), а
/// `offset` — курсор по СЫРЫМ строкам набора (`raw_pos` из оконной функции):
/// так обход не пропускает и не повторяет сайты, а счётчик `items_total`
/// остаётся числом строк индекса (как и `by_usage_kind` в обычном режиме).
fn query_code_usages_section(
    conn: &rusqlite::Connection,
    object_key: &str,
    offset: usize,
    budget: usize,
) -> rusqlite::Result<SectionPage> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM metadata_code_usages WHERE repo = ?1 AND object_ref_key = ?2",
        params!["default", object_key],
        |r| r.get(0),
    )?;
    let sql = format!(
        "SELECT file_path, line, usage_kind, member_path, raw_pos FROM ( \
             SELECT file_path, line, usage_kind, member_path, \
                ROW_NUMBER() OVER (ORDER BY usage_kind, file_path, line, member_path, id) AS raw_pos, \
                ROW_NUMBER() OVER (PARTITION BY file_path, line ORDER BY {SITE_RANK_SQL}) \
                    AS site_rank \
             FROM metadata_code_usages WHERE repo = ?1 AND object_ref_key = ?2 \
         ) WHERE site_rank = 1 AND raw_pos > ?3 ORDER BY raw_pos LIMIT ?4"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params!["default", object_key, offset as i64, PAGE_ROWS],
        |r| {
            Ok((
                json!({
                    "file_path": r.get::<_, String>(0)?,
                    "line": r.get::<_, i64>(1)?,
                    "usage_kind": r.get::<_, String>(2)?,
                    "member_path": r.get::<_, Option<String>>(3)?,
                }),
                r.get::<_, i64>(4)?,
            ))
        },
    )?;
    // Сырая позиция каждой отданной строки нужна, чтобы сдвинуть курсор на
    // последнюю из них (а не на число показанных строк).
    let mut items = Vec::new();
    let mut positions = Vec::new();
    for row in rows {
        let (value, raw_pos) = row?;
        items.push(value);
        positions.push(raw_pos);
    }

    let mut page = code_index_core::mcp::cap::page_by_bytes(items, 0, budget);
    let shown = page.shown;
    let last_raw = if shown == 0 {
        None
    } else {
        Some(positions[shown - 1].max(0) as usize)
    };
    page.offset = offset;
    page.total = total.max(0) as usize;
    page.has_more = last_raw.is_some_and(|p| p < page.total);
    let next = if page.has_more { last_raw } else { None };
    let items = std::mem::take(&mut page.items);
    Ok(SectionPage {
        items: Value::Array(items),
        page,
        next,
    })
}

/// Есть ли на объект хоть одна ссылка любого вида — те же три набора, что
/// считает общий режим. Поиск по индексированным ключам, до первой строки.
/// Вызывается только для имени вне перечня, поэтому ссылки на члены не
/// считаются: `?3` равен NULL, и условие — точный ключ.
fn has_any_reference(conn: &rusqlite::Connection, object_key: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM data_links WHERE {DATA_REFS_WHERE}) \
                 OR EXISTS(SELECT 1 FROM metadata_code_usages \
                           WHERE repo = ?1 AND object_ref_key = ?2) \
                 OR EXISTS(SELECT 1 FROM role_rights WHERE repo = ?1 AND object_name_key = ?2)"
        ),
        params!["default", object_key, Option::<&str>::None],
        |r| r.get(0),
    )
}

/// Итог страницы секции: элементы, аннотация страницы и смещение следующего
/// вызова (`None` — набор кончился).
struct SectionPage {
    items: Value,
    page: code_index_core::mcp::cap::Page,
    next: Option<usize>,
}

/// Рёбра `data_links`, которые ссылаются на объект: на сам объект или на его
/// член — реквизит, табличную часть, реквизит табличной части, макет, команду,
/// вложенную подсистему
/// (`Document.D.Attribute.A`, `Document.D.TabularSection.T.Attribute.A`). Так в
/// карту влияния попадают функциональные опции, в состав которых входит поле
/// объекта, а не объект целиком.
///
/// Параметры: `?1` — repo, `?2` — ключ объекта (нижний регистр), `?3` — имя
/// объекта из перечня метаданных или NULL, если его там нет: тогда остаются
/// только ссылки на сам объект, и диапазон сужается до одного ключа
/// (`[?2, ?2 || char(1))`) — иначе имя вида (`Document`) прошло бы по всем ключам
/// документов. Ключи членов лежат в диапазоне `[?2, ?2 || '/')` индекса
/// `idx_dl_to_key`: за ключом члена идёт `.`, а `/` — следующий за ним символ;
/// соседние объекты (`Document.Заявки`, `Document.ЗаявкаНаОплату` для
/// `Document.Заявка`) лежат за верхней границей.
/// Проверка `substr` отсекает ключи, у которых после имени стоит символ меньше
/// `.` (пробел, `-`, `,`): в именах 1С их нет, это страховка. Ссылки объекта на
/// свои же члены (`metadata_property`: отчёт → свой макет) пропускаются — это
/// не влияние извне; прямые ссылки объекта на себя остаются.
const DATA_REFS_WHERE: &str = "repo = ?1 AND to_object_key >= ?2 \
     AND to_object_key < ?2 || CASE WHEN ?3 IS NULL THEN char(1) ELSE '/' END \
     AND (to_object_key = ?2 \
          OR (substr(to_object_key, length(?2) + 1, 1) = '.' AND from_object <> ?3))";

/// Строка `data_refs`: ссылка на член объекта несёт цель (`to_object`), ссылка
/// на сам объект — нет (у неё цель и есть объект; запрос отдаёт NULL).
fn data_ref_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut row = json!({
        "from_object": r.get::<_, String>(0)?,
        "from_path": r.get::<_, String>(1)?,
        "link_kind": r.get::<_, String>(2)?,
    });
    if let Some(member) = r.get::<_, Option<String>>(3)? {
        row["to_object"] = json!(member);
    }
    Ok(row)
}

/// Структурные ссылки на объект (data_links по to_object_key). В выборке
/// `sample` сначала ссылки на сам объект, затем на члены: при лимите строки на
/// члены занимают только оставшиеся места.
fn query_data_refs(
    conn: &rusqlite::Connection,
    object_key: &str,
    object: Option<&str>,
    limit: i64,
) -> rusqlite::Result<Value> {
    // Фильтр по to_object_key (= lower(to_object)): регистронезависимо по
    // кириллице, через индекс idx_dl_to_key.
    let mut by_kind = Map::new();
    let mut total: i64 = 0;
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT link_kind, COUNT(*) FROM data_links \
             WHERE {DATA_REFS_WHERE} GROUP BY link_kind ORDER BY link_kind"
        ))?;
        let rows = stmt.query_map(params!["default", object_key, object], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (kind, cnt) = row?;
            total += cnt;
            by_kind.insert(kind, json!(cnt));
        }
    }
    let mut sample = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT from_object, from_path, link_kind, \
             CASE WHEN to_object_key <> ?2 THEN to_object END FROM data_links \
             WHERE {DATA_REFS_WHERE} ORDER BY to_object_key <> ?2, link_kind, from_object \
             LIMIT ?4"
        ))?;
        let rows = stmt.query_map(params!["default", object_key, object, limit], data_ref_row)?;
        for row in rows {
            sample.push(row?);
        }
    }
    Ok(json!({ "total": total, "by_link_kind": by_kind, "sample": sample }))
}

/// Обращения к объекту в коде (metadata_code_usages по точному object_ref).
fn query_code_usages(
    conn: &rusqlite::Connection,
    object_key: &str,
    limit: i64,
) -> rusqlite::Result<Value> {
    // Фильтр по object_ref_key (= lower(object_ref)): регистронезависимо по
    // кириллице И задействует индекс idx_mcu_ref(repo, object_ref_key) вместо
    // полного скана по неиндексированному object_ref.
    let mut by_kind = Map::new();
    let mut total: i64 = 0;
    {
        let mut stmt = conn.prepare(
            "SELECT usage_kind, COUNT(*) FROM metadata_code_usages \
             WHERE repo = ?1 AND object_ref_key = ?2 GROUP BY usage_kind ORDER BY usage_kind",
        )?;
        let rows = stmt.query_map(params!["default", object_key], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (kind, cnt) = row?;
            total += cnt;
            by_kind.insert(kind, json!(cnt));
        }
    }
    // Выдача примеров дедуплицируется по одному код-сайту (`file_path`,
    // `line`) с приоритетом специфичного вида (D1); `total` и `by_usage_kind`
    // выше остаются по строкам индекса (числа не меняются).
    let sql = format!(
        "SELECT file_path, line, usage_kind, member_path FROM ( \
             SELECT file_path, line, usage_kind, member_path, \
                ROW_NUMBER() OVER (PARTITION BY file_path, line ORDER BY {SITE_RANK_SQL}) \
                    AS site_rank \
             FROM metadata_code_usages WHERE repo = ?1 AND object_ref_key = ?2 \
         ) WHERE site_rank = 1 ORDER BY usage_kind, file_path, line LIMIT ?3"
    );
    let mut sample = Vec::new();
    {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params!["default", object_key, limit], |r| {
            Ok(json!({
                "file_path": r.get::<_, String>(0)?,
                "line": r.get::<_, i64>(1)?,
                "usage_kind": r.get::<_, String>(2)?,
                "member_path": r.get::<_, Option<String>>(3)?,
            }))
        })?;
        for row in rows {
            sample.push(row?);
        }
    }
    Ok(json!({ "total": total, "by_usage_kind": by_kind, "sample": sample }))
}

/// Права ролей на объект (role_rights по object_name).
fn query_role_rights(
    conn: &rusqlite::Connection,
    object_key: &str,
    limit: i64,
) -> rusqlite::Result<Value> {
    // Фильтр по object_name_key (= lower(object_name)): регистронезависимо, idx_rr_object_key.
    let (total, roles): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COUNT(DISTINCT role_name) FROM role_rights \
         WHERE repo = ?1 AND object_name_key = ?2",
        params!["default", object_key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut sample = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT role_name, right_name FROM role_rights \
             WHERE repo = ?1 AND object_name_key = ?2 ORDER BY role_name, right_name LIMIT ?3",
        )?;
        let rows = stmt.query_map(params!["default", object_key, limit], |r| {
            Ok(json!({
                "role_name": r.get::<_, String>(0)?,
                "right_name": r.get::<_, String>(1)?,
            }))
        })?;
        for row in rows {
            sample.push(row?);
        }
    }
    Ok(json!({ "total": total, "roles": roles, "sample": sample }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn
    }

    #[test]
    fn collapsed_targets_warn_without_changing_pagination() {
        let conn = mem();
        let page = json!({"hint":"next", "items_has_more":true, "items_total":3});
        let mut result = page.clone();
        for (repo, target) in [
            ("default", "*AnyRef"),
            ("other", "*Multiple"),
            ("default", "*Multiple"),
        ] {
            conn.execute(
                "INSERT INTO data_links (repo,from_object,from_path,to_object,link_kind)
                 VALUES (?1,'Document.A','Field',?2,'attr')",
                [repo, target],
            )
            .unwrap();
            super::super::warn_collapsed_refs(&conn, &mut result);
            if repo == "default" && target == "*Multiple" {
                assert_eq!(result["collapsed_composites_in_repo"], true);
                assert!(result["hint"].as_str().unwrap().starts_with("next\n"));
                assert!(result["hint"].as_str().unwrap().contains("*Multiple"));
                assert_eq!(result["items_has_more"], true);
                assert_eq!(result["items_total"], 3);
                // Рядом записаны сами цели — предупреждать не о чем.
                conn.execute(
                    "INSERT INTO data_links (repo,from_object,from_path,to_object,link_kind)
                     VALUES ('default','Document.A','Field','Catalog.B','attr')",
                    [],
                )
                .unwrap();
                result = page.clone();
                super::super::warn_collapsed_refs(&conn, &mut result);
                assert_eq!(result, page);
            } else {
                assert_eq!(result, page);
            }
        }
    }

    /// Регистронезависимость по кириллице: lowercase-ввод находит данные через
    /// *_key-колонки (раньше canonical-only-фильтр давал тихий total=0).
    #[test]
    fn data_refs_and_role_rights_case_insensitive_by_key() {
        let conn = mem();
        conn.execute(
            "INSERT INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, to_object_key) \
             VALUES ('default','AccumulationRegister.Продажи','Заказ', \
                     'Document.ЗаказКлиента','attr','document.заказклиента')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO role_rights \
             (repo, role_name, object_name, right_name, object_name_key) \
             VALUES ('default','Менеджер','Document.ЗаказКлиента','Read','document.заказклиента')",
            [],
        )
        .unwrap();

        // Вызов с lowercase-ключом (как делает execute: object.to_lowercase()).
        let dr = query_data_refs(
            &conn,
            "document.заказклиента",
            Some("Document.ЗаказКлиента"),
            20,
        )
        .unwrap();
        assert_eq!(
            dr["total"],
            json!(1),
            "data_refs должен найти по lower-ключу"
        );
        let rr = query_role_rights(&conn, "document.заказклиента", 20).unwrap();
        assert_eq!(
            rr["total"],
            json!(1),
            "role_rights должен найти по lower-ключу"
        );

        // Несуществующий ключ — пусто (sanity).
        let none =
            query_data_refs(&conn, "document.нетакого", Some("Document.НеТакого"), 20).unwrap();
        assert_eq!(none["total"], json!(0));
    }

    #[test]
    fn section_page_walks_the_whole_list() {
        let conn = mem();
        for i in 0..120 {
            conn.execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES ('default', ?1, 'Реквизит', 'Catalog.Организации', 'attr', 'catalog.организации')",
                params![format!("Document.Документ{}", i)],
            )
            .unwrap();
        }

        // Первая страница ограничена бюджетом, но знает полный размер набора.
        let page = query_section_page(
            &conn,
            "catalog.организации",
            Some("Catalog.Организации"),
            "data_refs",
            0,
            4_000,
        )
        .unwrap()
        .expect("секция известна");
        let shown = page.page.shown;
        assert!(shown > 0 && shown < 120, "страница по бюджету: {shown}");
        assert_eq!(page.page.total, 120);
        assert_eq!(page.page.offset, 0);
        assert!(page.page.has_more);
        assert_eq!(page.next, Some(shown));
        assert_eq!(page.items.as_array().unwrap().len(), shown);

        // Продолжение со смещения доходит до конца.
        let mut offset = shown;
        let mut guard = 0;
        while guard < 20 {
            guard += 1;
            let p = query_section_page(
                &conn,
                "catalog.организации",
                Some("Catalog.Организации"),
                "data_refs",
                offset,
                4_000,
            )
            .unwrap()
            .unwrap();
            offset += p.page.shown;
            if !p.page.has_more {
                break;
            }
        }
        assert_eq!(offset, 120, "обход собрал весь набор");

        // Неизвестная секция — понятный отказ, а не паника.
        assert!(query_section_page(
            &conn,
            "catalog.организации",
            Some("Catalog.Организации"),
            "нет",
            0,
            4_000
        )
        .unwrap()
        .is_none());
    }

    /// Страница `role_rights` с середины набора: порядок роль → право, поля на
    /// своих местах. Страница `data_refs`: сначала строки на сам объект, внутри —
    /// по виду ссылки, затем по источнику; выборка — в том же порядке.
    #[test]
    fn section_pages_keep_order_and_fields() {
        let conn = mem();
        for (role, right) in [
            ("Б", "Read"),
            ("А", "Update"),
            ("В", "Edit"),
            ("А", "Read"),
            ("Б", "Delete"),
        ] {
            conn.execute(
                "INSERT INTO role_rights \
                 (repo, role_name, object_name, right_name, object_name_key) \
                 VALUES ('default', ?1, 'Document.Заявка', ?2, 'document.заявка')",
                params![role, right],
            )
            .unwrap();
        }
        let page = query_section_page(
            &conn,
            "document.заявка",
            Some("Document.Заявка"),
            "role_rights",
            2,
            64_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(page.page.total, 5);
        assert_eq!(
            page.items,
            json!([
                {"role_name": "Б", "right_name": "Delete"},
                {"role_name": "Б", "right_name": "Read"},
                {"role_name": "В", "right_name": "Edit"},
            ])
        );

        // Порядок источников обратен порядку видов ссылки.
        for (from, to, kind) in [
            ("Subsystem.А", "Document.Заявка", "subsystem_content"),
            ("Task.Я", "Document.Заявка", "attr"),
            (
                "Subsystem.Б",
                "Document.Заявка.Attribute.Сумма",
                "subsystem_content",
            ),
            ("Task.Ю", "Document.Заявка.Attribute.Сумма", "attr"),
        ] {
            conn.execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES ('default', ?1, '', ?2, ?3, ?4)",
                params![from, to, kind, to.to_lowercase()],
            )
            .unwrap();
        }
        let expected = ["Task.Я", "Subsystem.А", "Task.Ю", "Subsystem.Б"];
        let order = |rows: &Value| -> Vec<String> {
            rows.as_array()
                .unwrap()
                .iter()
                .map(|r| r["from_object"].as_str().unwrap().to_string())
                .collect()
        };
        let dr = query_data_refs(&conn, "document.заявка", Some("Document.Заявка"), 20).unwrap();
        assert_eq!(order(&dr["sample"]), expected, "{dr}");
        let page = query_section_page(
            &conn,
            "document.заявка",
            Some("Document.Заявка"),
            "data_refs",
            0,
            64_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(order(&page.items), expected);
    }

    /// Ссылка на реквизит или реквизит табличной части объекта — ссылка на
    /// объект: функциональная опция, в состав которой входит только поле
    /// документа, должна быть в его карте влияния.
    #[test]
    fn data_refs_include_links_to_object_members() {
        let conn = mem();
        for (from, path, to, kind) in [
            (
                "FunctionalOption.Целиком",
                "",
                "Document.Заявка",
                "functional_option_content",
            ),
            (
                "FunctionalOption.Лимиты",
                "",
                "Document.Заявка.Attribute.Сумма",
                "functional_option_content",
            ),
            (
                "FunctionalOption.Направления",
                "",
                "Document.Заявка.TabularSection.Расходы.Attribute.Направление",
                "functional_option_content",
            ),
            // Прямая ссылка объекта на себя — в ответе.
            ("Document.Заявка", "Основание", "Document.Заявка", "attr"),
            // Ссылка объекта на свой член — не влияние извне.
            (
                "Document.Заявка",
                "DefaultObjectForm",
                "Document.Заявка.Form.ФормаДокумента",
                "metadata_property",
            ),
            // Другие объекты с тем же началом имени — не члены: длиннее и той
            // же длины (без верхней границы диапазона второй попал бы в ответ).
            (
                "FunctionalOption.Чужая",
                "",
                "Document.ЗаявкаНаОплату.Attribute.Сумма",
                "functional_option_content",
            ),
            (
                "FunctionalOption.Соседняя",
                "",
                "Document.Заявки.Attribute.Сумма",
                "functional_option_content",
            ),
            // Сосед той же длины ниже по алфавиту: за нижней границей.
            (
                "FunctionalOption.Нижняя",
                "",
                "Document.Заявиа.Attribute.Сумма",
                "functional_option_content",
            ),
            // После имени символ меньше '.': в диапазон попадает, отсекает substr.
            (
                "FunctionalOption.Дефис",
                "",
                "Document.Заявка-1",
                "functional_option_content",
            ),
        ] {
            conn.execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES ('default', ?1, ?2, ?3, ?4, ?5)",
                params![from, path, to, kind, to.to_lowercase()],
            )
            .unwrap();
        }

        let dr = query_data_refs(&conn, "document.заявка", Some("Document.Заявка"), 20).unwrap();
        assert_eq!(dr["total"], json!(4), "{dr}");
        assert_eq!(
            dr["by_link_kind"],
            json!({"attr": 1, "functional_option_content": 3}),
            "{dr}"
        );
        let rows = dr["sample"].as_array().unwrap();
        let target = |from: &str| {
            rows.iter()
                .find(|r| r["from_object"] == from)
                .unwrap_or_else(|| panic!("{from} нет в ответе: {dr}"))
                .get("to_object")
                .cloned()
        };
        // Ссылка на сам объект цели не несёт.
        assert_eq!(target("FunctionalOption.Целиком"), None);
        assert_eq!(target("Document.Заявка"), None);
        assert_eq!(
            target("FunctionalOption.Лимиты"),
            Some(json!("Document.Заявка.Attribute.Сумма"))
        );
        assert_eq!(
            target("FunctionalOption.Направления"),
            Some(json!(
                "Document.Заявка.TabularSection.Расходы.Attribute.Направление"
            ))
        );

        // Страница секции считает и отдаёт то же.
        let page = query_section_page(
            &conn,
            "document.заявка",
            Some("Document.Заявка"),
            "data_refs",
            0,
            64_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(page.page.total, 4);
        assert_eq!(page.items, dr["sample"]);

        // Имя вне перечня: ссылка на его член не в счёт, ссылок нет.
        assert!(!has_any_reference(&conn, "document.заявканаоплату").unwrap());
        // Прямая ссылка в `data_links` — ссылка есть.
        assert!(has_any_reference(&conn, "document.заявка").unwrap());

        // Отбор идёт диапазоном индекса по ключу, без полного прохода.
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT from_object FROM data_links WHERE {DATA_REFS_WHERE}"
            ))
            .unwrap()
            .query_map(
                params!["default", "document.заявка", "Document.Заявка"],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter().any(|p| p.contains("idx_dl_to_key")
                && p.contains("to_object_key>? AND to_object_key<?")),
            "{plan:?}"
        );

        // Объекта нет в перечне (`?3` — NULL): только точное совпадение ключа,
        // члены не собираются. Так имя вида `Document` не берёт все документы.
        let class = query_data_refs(&conn, "document", None, 20).unwrap();
        assert_eq!(class["total"], json!(0), "{class}");
        let exact = query_data_refs(&conn, "document.заявка", None, 20).unwrap();
        assert_eq!(
            exact["by_link_kind"],
            json!({"attr": 1, "functional_option_content": 1}),
            "{exact}"
        );
    }

    /// D1: один код-сайт после сведения макетных каналов даёт ДВЕ строки разных
    /// семейств (upstream `manager` + наш `template_call_via_manager`, upstream
    /// `picture` + наш `common_picture`). В выдаче остаётся одна строка — с более
    /// специфичным видом; `total`/`by_usage_kind` (обычный режим) и `items_total`
    /// (секция) остаются по строкам индекса, а курсор обхода секции идёт по
    /// СЫРЫМ строкам: ни один сайт не выпадает и не повторяется.
    #[test]
    fn code_usages_are_deduped_by_site_with_specific_kind_preferred() {
        use std::collections::HashSet;

        let conn = mem();
        let key = "catalog.валюты";
        let rows = [
            (
                "Forms/ПодборВалют.bsl",
                47,
                "manager",
                Some("ОбщероссийскийКлассификаторВалют"),
            ),
            (
                "Forms/ПодборВалют.bsl",
                47,
                "template_call_via_manager",
                Some("ОбщероссийскийКлассификаторВалют"),
            ),
            ("CommonModules/Х.bsl", 3, "picture", Some("Логотип")),
            ("CommonModules/Х.bsl", 3, "common_picture", None),
            ("CommonModules/Х.bsl", 9, "manager", None),
        ];
        for (file, line, kind, member) in rows {
            conn.execute(
                "INSERT INTO metadata_code_usages \
                 (repo, object_ref, object_ref_key, member_path, usage_kind, file_path, line) \
                 VALUES ('default', 'Catalog.Валюты', ?1, ?2, ?3, ?4, ?5)",
                params![key, member, kind, file, line],
            )
            .unwrap();
        }

        // Обычный режим: примеры — по одному на сайт, счётчики — по строкам.
        let r = query_code_usages(&conn, key, 20).unwrap();
        assert_eq!(r["total"], json!(5), "total считает строки индекса");
        assert_eq!(r["by_usage_kind"]["manager"], json!(2));
        let sample = r["sample"].as_array().unwrap();
        assert_eq!(sample.len(), 3, "три уникальных сайта: {sample:?}");
        let kind_at = |file: &str, line: i64| -> String {
            sample
                .iter()
                .find(|it| it["file_path"] == json!(file) && it["line"] == json!(line))
                .unwrap_or_else(|| panic!("сайт {file}:{line} отсутствует в примерах: {sample:?}"))
                ["usage_kind"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            kind_at("Forms/ПодборВалют.bsl", 47),
            "template_call_via_manager",
            "специфичный вид важнее manager"
        );
        assert_eq!(
            kind_at("CommonModules/Х.bsl", 3),
            "common_picture",
            "common_picture важнее picture"
        );
        assert_eq!(
            kind_at("CommonModules/Х.bsl", 9),
            "manager",
            "обобщённый вид без пары остаётся"
        );

        // Секция целиком: тот же дедуп, `items_total` — строки индекса.
        let page = query_code_usages_section(&conn, key, 0, 1_000_000).unwrap();
        assert_eq!(page.page.total, 5, "items_total считает строки индекса");
        assert_eq!(page.page.shown, 3);
        assert!(!page.page.has_more);
        assert_eq!(page.next, None);
        assert_eq!(page.items.as_array().unwrap().len(), 3);

        // Обход секции с крошечным бюджетом (одна строка на страницу): каждый
        // сайт выдан ровно один раз, обход завершается.
        let mut seen: Vec<(String, i64)> = Vec::new();
        let mut offset = 0usize;
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 10, "обход должен завершиться: {seen:?}");
            let p = query_code_usages_section(&conn, key, offset, 200).unwrap();
            for it in p.items.as_array().unwrap() {
                seen.push((
                    it["file_path"].as_str().unwrap().to_string(),
                    it["line"].as_i64().unwrap(),
                ));
            }
            match p.next {
                Some(next) => {
                    assert!(next > offset, "курсор двигается вперёд ({next} > {offset})");
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(seen.len(), 3, "сайтов ровно три: {seen:?}");
        assert_eq!(
            seen.iter().collect::<HashSet<_>>().len(),
            3,
            "повторов нет: {seen:?}"
        );
    }

    /// Через инструмент целиком: отсев своих членов идёт по имени из перечня
    /// (вход в другом регистре), в sample ссылки на сам объект стоят раньше
    /// ссылок на члены, а имя вида без объекта членов не собирает.
    #[tokio::test]
    async fn tool_uses_catalog_name_and_keeps_object_rows_first() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        {
            let conn = storage.conn();
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
                 VALUES ('default', 'Report.Продажи', 'Report', 'Продажи', 'Продажи')",
                [],
            )
            .unwrap();
            crate::schema::backfill_metadata_object_keys(conn).unwrap();
            for (from, path, to, kind) in [
                // Вид прямых ссылок по алфавиту позже вида ссылок на члены.
                (
                    "Subsystem.Продажи",
                    "",
                    "Report.Продажи",
                    "subsystem_content",
                ),
                (
                    "Subsystem.Отчеты",
                    "",
                    "Report.Продажи",
                    "subsystem_content",
                ),
                (
                    "FunctionalOption.Аналитика",
                    "",
                    "Report.Продажи.Command.Открыть",
                    "functional_option_content",
                ),
                (
                    "Report.Продажи",
                    "MainDataCompositionSchema",
                    "Report.Продажи.Template.Схема",
                    "metadata_property",
                ),
                // Ссылка на член члена: для отчёта она в ответе, для команды на
                // входе — нет.
                (
                    "FunctionalOption.Детали",
                    "",
                    "Report.Продажи.Command.Открыть.Параметр",
                    "functional_option_content",
                ),
            ] {
                conn.execute(
                    "INSERT INTO data_links \
                     (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                     VALUES ('default', ?1, ?2, ?3, ?4, ?5)",
                    params![from, path, to, kind, to.to_lowercase()],
                )
                .unwrap();
            }
            // Обращений больше, чем помещается в общий предел ответа; у каждого
            // десятого места две строки индекса.
            for line in 1..=1500 {
                for kind in ["common_picture", "picture"] {
                    if kind == "picture" && line % 10 != 0 {
                        continue;
                    }
                    conn.execute(
                        "INSERT INTO metadata_code_usages \
                         (repo, object_ref, object_ref_key, usage_kind, file_path, line) \
                         VALUES ('default', 'Report.Продажи', 'report.продажи', ?1, \
                                 'CommonModules/ОбщийМодульПродаж/Ext/Module.bsl', ?2)",
                        params![kind, line],
                    )
                    .unwrap();
                }
            }
        }
        let pool = code_index_core::storage::StoragePool::single(storage);
        let call = |args: Value| {
            let pool = pool.clone();
            async move {
                let ctx = ToolContext {
                    repo: "default",
                    root_path: None,
                    language: Some("bsl"),
                    storage: &pool,
                };
                FindReferencesTool.execute(args, ctx).await["result"].clone()
            }
        };

        let res = call(json!({"repo": "default", "object": "report.продажи"})).await;
        let refs = &res["data_refs"];
        // Своя схема отчёта не в ответе: сравнение идёт с именем из перечня.
        assert_eq!(refs["total"], json!(4), "{res}");
        assert_eq!(
            refs["by_link_kind"],
            json!({"functional_option_content": 2, "subsystem_content": 2}),
            "{res}"
        );

        // При лимите строки на сам объект не вытесняются строками на члены.
        let res = call(json!({"repo": "default", "object": "Report.Продажи", "limit": 2})).await;
        let sample = res["data_refs"]["sample"].as_array().unwrap();
        assert_eq!(sample.len(), 2, "{res}");
        assert!(sample.iter().all(|r| r.get("to_object").is_none()), "{res}");

        // Секция через инструмент: те же четыре строки, цель есть у строк на члены.
        let res =
            call(json!({"repo": "default", "object": "Report.Продажи", "section": "data_refs"}))
                .await;
        assert_eq!(res["items_total"], json!(4), "{res}");
        let items = res["items"].as_array().unwrap();
        let members: Vec<_> = items.iter().filter_map(|r| r.get("to_object")).collect();
        assert_eq!(
            members,
            [
                &json!("Report.Продажи.Command.Открыть"),
                &json!("Report.Продажи.Command.Открыть.Параметр")
            ],
            "{res}"
        );

        // Список обращений одинаков при любом размере страницы, в том числе больше
        // общего предела: места не теряются и на стыках не повторяются.
        for budget in [3_000, 20_000, 60_000, 190_000] {
            let (mut offset, mut lines) = (0, Vec::new());
            loop {
                let page = call(json!({
                    "repo": "default", "object": "Report.Продажи", "section": "code_usages",
                    "max_response_bytes": budget, "offset": offset,
                }))
                .await;
                let items = page["items"].as_array().unwrap();
                assert_eq!(page["items_shown"], json!(items.len()));
                lines.extend(items.iter().map(|item| item["line"].as_i64().unwrap()));
                match page["page"]["next_offset"].as_u64() {
                    Some(next) => offset = next,
                    None => break,
                }
            }
            lines.sort_unstable();
            assert_eq!(lines, (1..=1500).collect::<Vec<i64>>(), "размер {budget}");
        }

        // Имя вида без объекта: объекта нет, ссылок нет, есть подсказка.
        let res = call(json!({"repo": "default", "object": "Report"})).await;
        assert_eq!(res["found"], json!(false), "{res}");
        assert_eq!(res["data_refs"]["total"], json!(0), "{res}");
        assert!(res["did_you_mean"].is_array(), "{res}");

        // Член объекта на входе: только точное имя, поле `to_object` не нужно.
        let res =
            call(json!({"repo": "default", "object": "Report.Продажи.Command.Открыть"})).await;
        assert_eq!(res["data_refs"]["total"], json!(1), "{res}");
        assert!(
            res["data_refs"]["sample"][0].get("to_object").is_none(),
            "{res}"
        );

        // `get_data_links(direction=in)` ищет точное имя: ссылки на член в нём нет.
        let ctx = ToolContext {
            repo: "default",
            root_path: None,
            language: Some("bsl"),
            storage: &pool,
        };
        let links = super::super::get_data_links::GetDataLinksTool
            .execute(
                json!({"repo": "default", "object": "Report.Продажи", "direction": "in"}),
                ctx,
            )
            .await;
        let text = links.to_string();
        assert!(
            text.contains("Subsystem.Продажи") && text.contains("Subsystem.Отчеты"),
            "{links}"
        );
        assert!(!text.contains("Command.Открыть"), "{links}");

        // Описание говорит то же, что проверено выше.
        let text = FindReferencesTool.description();
        for claim in [
            "у таких строк цель в поле to_object",
            "в sample сначала идут ссылки на сам объект",
            "ищется только точное имя",
            "data_refs шире get_data_links(direction=in, depth=1): тот ищет точное имя и ссылок на члены объекта не видит",
        ] {
            assert!(text.contains(claim), "{claim}: {text}");
        }
    }
}
