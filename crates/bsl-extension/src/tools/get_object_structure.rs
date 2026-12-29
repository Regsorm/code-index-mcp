// MCP-tool `get_object_structure` — отдаёт структуру объекта конфигурации
// 1С (Catalog/Document/...) по его full_name (`Catalog.Контрагенты`).
//
// Источник данных: таблица `metadata_objects`. Имя/тип заполняет
// `index_extras::index_metadata_objects` (из Configuration.xml), а
// `attributes_json` — `index_extras::index_object_attributes` (парсит
// корневой XML объекта `Catalogs/<Name>.xml` через
// `xml::object_attributes::parse_object_structure_file`): реквизиты с
// типами, табличные части, измерения и ресурсы регистров.
//
// `attributes` в ответе = распарсенный `attributes_json` (Null, если объект
// без полей либо его XML не найден — например, для типов вне OBJECT_FOLDERS).

use code_index_core::mcp::page;
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use code_index_core::mcp::cap;
use rusqlite::params;
use serde_json::{json, Value};

pub struct GetObjectStructureTool;

impl IndexTool for GetObjectStructureTool {
    fn name(&self) -> &str {
        "get_object_structure"
    }

    fn description(&self) -> &str {
        "Возвращает полную структуру объекта конфигурации 1С по полному имени \
         ('Catalog.Контрагенты', 'Document.РеализацияТоваровУслуг'): реквизиты с типами, \
         табличные части с подписями из XML Конфигуратора, измерения/ресурсы регистров; 'addressing_attributes' — реквизиты адресации задачи; 'enum_values' для перечислений \
         (+'enum_synonyms' — UI-подписи значений); 'predefined' для объектов с \
         предопределёнными элементами; 'owners' — владельцы подчинённого справочника; \
         'value_types' — тип значения характеристик ПВХ (доступные аналитики) / константы; \
         'properties' — свойства шапки (периодичность ИР, режим записи, нумерация документа, \
         иерархия); 'commands' — команды объекта (имя + UI-подпись: «Создать на основании», \
         печатные формы и т.п.). У реквизитов есть 'synonym' (UI-подпись) и 'required' \
         (обязательность заполнения), когда они заданы. Базовые секции \
         (attributes/dimensions/resources/tabular_sections) присутствуют всегда (пустые — []). \
         Это единственный источник структуры объекта — XML объектов НЕ индексируется как \
         текст, не ищите его через list_files/grep_text. For BSL/1C repositories only. \
         МАССОВЫЙ РЕЖИМ ('full_names'): батчи список ТОЛЬКО когда точно нужен ВЕСЬ набор и структура одного объекта не отменит надобность в остальных (например, разбираешь уже подтверждённый список). Если ОТБИРАЕШЬ, какие из объектов релевантны, или результат одного может сделать остальные ненужными — НЕ батчи, запрашивай по одному с остановкой по ходу. Сомневаешься — по одному. Ответ на батч — {results:[...]} в том же порядке. КРИТЕРИЙ-СЕЛЕКТОР ('name_like' + опц. 'meta_type'): когда нужны структуры ВСЕХ объектов одной темы — не зови по одному и не перечисляй имена, передай подстроку имени: name_like='ЭДО' вернёт структуры всех объектов, чьё имя ИЛИ синоним (включая подписи на других языках) содержит 'ЭДО', ОДНИМ вызовом. Совпадение Unicode-регистронезависимое (кириллица тоже), '%' и '_' работают как в LIKE, причина совпадения приходит в 'matched_by'. Сочетай с sections= (узкие секции на каждый объект). Лимит 50 объектов (truncated=true, если совпало больше — уточни критерий). Ответ — {matched:N, truncated, results:[...]}. РАЗМЕР ОТВЕТА: опознание найденного (full_name/meta_type/name/synonym) сохраняется всегда — при нехватке бюджета опускаются тяжёлые секции ВНУТРИ элементов (`<секция>_omitted` + `<секция>_count`), список объектов не пропадает. Дёшево искать — 'names_only=true' (только паспорта); нужны полные секции — повтори вызов с 'max_response_bytes' побольше."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "metadata",
            summary: "Структура объекта 1С: реквизиты, табличные части и свойства",
            example: json!({"full_name": "Document.SalesOrder", "sections": ["attributes"]}),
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
                "include_xml": {
                    "type": "boolean",
                    "description": "Для XML Конфигуратора добавить исходные подписи по языкам (synonyms_xml, enum_synonyms_xml) и type_xml у полей. Один тип — строка, составной — массив. По умолчанию false."
                },
                "full_name": {
                    "type": "string",
                    "description": "Полное имя ОДНОГО объекта вида '<MetaType>.<Name>', например 'Catalog.Контрагенты'. Для нескольких объектов используйте 'full_names'."
                },
                "full_names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Список полных имён для МАССОВОГО запроса. Применяй ТОЛЬКО когда заведомо нужен весь набор (см. описание инструмента); если отбираешь релевантные — по одному 'full_name'. Ответ — {results:[...]} в том же порядке."
                },
                "name_like": {
                    "type": "string",
                    "description": "КРИТЕРИЙ-СЕЛЕКТОР: подстрока имени ИЛИ синонима объекта (без префикса типа; синоним ищется и в подписях на других языках, например en). Вернёт структуры ВСЕХ объектов, чьё имя либо синоним содержит подстроку, ОДНИМ вызовом — вместо серии вызовов по одному. Применяй, когда нужны все объекты одной темы (name_like='ЭДО' → все объекты ЭДО). Сочетай с sections= (узкие секции) и при необходимости meta_type=. Лимит 50 объектов (truncated=true, если совпало больше — уточни подстроку). Регистр НЕ учитывается, кириллица тоже (сравнение Unicode-регистронезависимое). '%' означает любую последовательность символов, '_' — ровно один символ, остальные символы буквальны (обратная косая черта НЕ экранирует). Причина совпадения приходит в каждом объекте полем 'matched_by': 'name', 'synonym' (основной синоним) и 'synonym:<язык>' (подпись на другом языке, например 'synonym:en'), например ['name', 'synonym'] или ['synonym:en']; объект возвращается один раз."
                },
                "meta_type": {
                    "type": "string",
                    "description": "Необязательный фильтр типа для name_like: 'Catalog'/'Document'/'InformationRegister'/'Enum'/… (RU тоже: 'Справочник'/'Документ'). Сужает критерий до одного вида метаданных. Без name_like не действует."
                },
                "sections": {
                    "type": "array",
                    "items": { "type": "string", "enum": ["attributes", "tabular_sections", "dimensions", "resources", "addressing_attributes", "posting", "enum_values", "predefined", "owners", "value_types", "properties", "enum_synonyms", "commands"] },
                    "description": "Узкая выборка секций структуры (как sections у get_object_profile): вернуть ТОЛЬКО указанные ключи. Без параметра — все секции. Рычаг экономии контекста: ['posting'] (поведение проведения, ~0.2 КБ вместо полного объекта), ['attributes'] (только реквизиты шапки без табличных частей), ['tabular_sections'], ['dimensions','resources'] (для регистров)."
                },
                "offset": {
                    "type": "integer",
                    "description": "Смещение страницы внутри ОДНОЙ запрошенной секции (работает при sections=['enum_values'] и т.п.). Крупные секции — значения перечислений на сотни позиций — отдаются порциями по размеру ответа: рядом приходят <секция>_shown/_total/_offset/_has_more и готовый вызов следующей страницы. Без параметра — с начала."
                },
                "names_only": {
                    "type": "boolean",
                    "description": "Вернуть ТОЛЬКО паспорт каждого объекта (full_name, meta_type, name, synonym) без структуры. Самый дешёвый режим поиска: с name_like на 38 объектах ~9 КБ вместо ~63 КБ. Бери, когда нужно СНАЧАЛА понять, какие объекты подходят, а структуру запросить потом по конкретному full_name. Учти: sections=[] означает «все секции» (обратная совместимость), а не «только имена» — для имён нужен именно этот параметр."
                },
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Бюджет размера ЭТОГО ответа в байтах — перекрывает серверный [cap].max_response_bytes на один вызов. Применяй, когда ответ пришёл ужатым и нужны полные секции: повтори тот же вызов с большим значением. Запрос сверх серверного потолка не отклоняется, а зажимается до потолка; фактически применённое значение возвращается полем response_budget_applied. Ноль (снять ограничение) на вызов не разрешён."
                }
            },
            "required": ["repo"]
        })
    }

    fn adopt_object_name(&self, args: &mut serde_json::Map<String, Value>) {
        // Набор объектов задан — одиночное имя не ищется.
        if ["full_names", "name_like"]
            .iter()
            .all(|key| args.get(*key).is_none_or(Value::is_null))
        {
            crate::tools::adopt_object_name(self, "full_name", args);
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
            let include_xml = args
                .get("include_xml")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Узкая выборка секций (sections): без параметра — все секции.
            let sections: Option<Vec<String>> =
                args.get("sections").and_then(|v| v.as_array()).map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                });
            // Явный режим «только имена». Отдельный вход, потому что sections=[]
            // означает «все секции» (обратная совместимость, тест
            // apply_sections_filters_top_level_keys) — попросить одни имена
            // через sections клиент не может.
            let names_only = args
                .get("names_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Смещение страницы — работает, когда запрошена ровно одна секция
            // (sections=['enum_values'] и т.п.). Продолжение выдачи, а не выбор.
            let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            // Бюджет размера этого ответа: клиентский max_response_bytes
            // поверх серверного, но не выше серверного потолка.
            let budget = code_index_core::mcp::cap::resolve_request_budget(
                args.get("max_response_bytes")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
            );
            let resolve = {
                let root = ctx.root_path.map(std::path::Path::to_owned);
                let repo = ctx.repo.to_owned();
                let sections = sections.clone();
                // Области выгрузки ищутся один раз на вызов, а не на каждый объект.
                let areas = std::sync::OnceLock::new();
                move |storage: &code_index_core::storage::Storage, name: &str, offset, budget| {
                    let mut value = resolve_metadata(
                        storage.conn(),
                        &repo,
                        name,
                        sections.as_deref(),
                        names_only,
                    );
                    if value.get("did_you_mean").is_some() {
                        if let Some(hint) = code_index_core::mcp::tools::empty_index_hint(storage) {
                            value["hint"] = json!(hint);
                        }
                    } else if (!names_only || include_xml) && value.get("error").is_none() {
                        crate::tools::add_descriptor_freshness(
                            storage,
                            root.as_deref(),
                            &mut value,
                        );
                        let has_tables = value
                            .pointer("/attributes/tabular_sections")
                            .and_then(Value::as_array)
                            .is_some_and(|tables| !tables.is_empty());
                        if include_xml || has_tables {
                            let result = add_descriptor_details(
                                storage,
                                &areas,
                                &mut value,
                                sections.as_deref(),
                                has_tables,
                                include_xml,
                            );
                            if let (true, Err(error)) = (include_xml, result) {
                                value["xml_warning"] = json!(error.to_string());
                            }
                        }
                        page_section(
                            &mut value,
                            &repo,
                            sections.as_deref(),
                            offset,
                            budget,
                            include_xml,
                        );
                    }
                    value
                }
            };
            // Критерий-селектор (name_like) приоритетен: сервер сам разворачивает
            // плоский предикат в список объектов и отдаёт их структуры за 1 ход
            // (общая конвенция объектно-ключевых инструментов). Массовый режим
            // (full_names) — следующий по приоритету; иначе одиночный full_name.
            let mut result_value = if let Some(name_like) = args
                .get("name_like")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                // Лимит объектов: защита от слишком широкого критерия (иначе
                // LIKE '%а%' вытащит пол-конфигурации). Больше лимита → truncated.
                const NAME_LIKE_CAP: usize = 50;
                let meta_type = args
                    .get("meta_type")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                // Развернуть критерий в список full_name (одно соединение, до mass_map).
                // Вместе с именами приходит причина совпадения (`matched_by`): объект
                // мог совпасть по имени, по синониму или по обоим сразу.
                let expanded = {
                    let storage = match ctx.storage.get().await {
                        Ok(s) => s,
                        Err(e) => {
                            return crate::tools::wrap_error(json!({
                                "error": format!("storage pool: {}", e)
                            }));
                        }
                    };
                    crate::tools::expand_object_criterion_matched(
                        storage.conn(),
                        name_like,
                        meta_type,
                        crate::tools::offset_arg(&args),
                        code_index_core::storage::search_support::search_limit()
                            .or_else(|| args.get("limit")?.as_u64().map(|limit| limit as usize))
                            .unwrap_or(NAME_LIKE_CAP)
                            .clamp(1, NAME_LIKE_CAP),
                    )
                    .map(|(objects, truncated)| {
                        let hint = if objects.is_empty() {
                            code_index_core::mcp::tools::empty_index_hint(&storage)
                        } else {
                            None
                        };
                        (objects, truncated, hint)
                    })
                };
                let (matched_objects, truncated, empty_hint) = match expanded {
                    Ok(t) => t,
                    Err(e) => {
                        return crate::tools::wrap_error(json!({
                            "error": format!("name_like: {}", e)
                        }));
                    }
                };
                if matched_objects.is_empty() {
                    json!({
                        "matched": 0,
                        "results": [],
                        "truncated": truncated,
                        "complete": !truncated,
                        "hint": empty_hint.map(str::to_owned).unwrap_or_else(|| format!(
                            "Критерий name_like='{}'{} не нашёл объектов. Совпадение ищется \
                             внутри имени ИЛИ синонима (и его подписей на других языках) без учёта \
                             регистра (кириллица тоже); \
                             '%' — любая последовательность, '_' — один символ, остальные \
                             символы буквальны. Проверь подстроку/тип или используй \
                             search_terms для поиска по теме.",
                            name_like,
                            meta_type
                                .map(|m| format!(", meta_type='{}'", m))
                                .unwrap_or_default()
                        ))
                    })
                } else {
                    let matched = matched_objects.len();
                    let (full_names, matched_by): (Vec<String>, Vec<Vec<String>>) = matched_objects
                        .into_iter()
                        .map(|(fqn, by)| (fqn, by.tokens()))
                        .unzip();
                    let matched_names = full_names.clone();
                    let rows = code_index_core::mcp::tools::mass_map(
                        ctx.storage,
                        full_names,
                        move |st, fqn| {
                            // Страницы (offset/budget) — только для одиночного объекта: в массовом
                            // режиме размером управляет shrink_search_results, и постраничная выдача
                            // внутри каждого элемента сделала бы ответ невнятным.
                            resolve(st, &fqn, 0, 0)
                        },
                    )
                    .await;
                    // `mass_map` сохраняет порядок и длину входа, поэтому причина
                    // совпадения переносится в свой объект по позиции. Ошибка
                    // (объект не прочитался) причины совпадения не несёт.
                    let results: Vec<Value> = rows
                        .into_iter()
                        .zip(matched_by)
                        .zip(matched_names)
                        .map(|((r, by), full_name)| match r {
                            Ok(mut v) => {
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert("matched_by".to_string(), json!(by));
                                }
                                v
                            }
                            Err(e) => json!({
                                "error": e, "full_name": full_name,
                                "matched_by": by,
                            }),
                        })
                        .collect();
                    json!({ "matched": matched, "truncated": truncated, "results": results })
                }
            } else if let Some(arr) = args.get("full_names").and_then(|v| v.as_array()) {
                let cap =
                    code_index_core::storage::search_support::search_limit().unwrap_or(arr.len());
                let truncated = arr.len() > cap;
                let arr = &arr[..arr.len().min(cap)];
                // Конкуррентно: каждый элемент берёт своё соединение из пула и
                // исполняется в spawn_blocking (mass_map). Нестроковые элементы
                // получают {error} на своей позиции без обращения к пулу.
                let mut results: Vec<Value> = arr
                    .iter()
                    .map(|v| match v.as_str() {
                        Some(_) => Value::Null, // заполнится результатом ниже
                        None => {
                            json!({ "error": "full_names: каждый элемент должен быть строкой" })
                        }
                    })
                    .collect();
                let positions: Vec<usize> = arr
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| v.as_str().map(|_| i))
                    .collect();
                let items: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                let rows =
                    code_index_core::mcp::tools::mass_map(ctx.storage, items, move |st, fqn| {
                        // Страницы (offset/budget) — только для одиночного объекта: в массовом
                        // режиме размером управляет shrink_search_results, и постраничная выдача
                        // внутри каждого элемента сделала бы ответ невнятным.
                        resolve(st, &fqn, 0, 0)
                    })
                    .await;
                for (pos, row) in positions.into_iter().zip(rows) {
                    results[pos] = match row {
                        Ok(v) => v,
                        Err(e) => json!({ "error": e }),
                    };
                }
                if code_index_core::storage::search_support::search_limit().is_some() {
                    json!({ "results": results, "truncated": truncated })
                } else {
                    json!({ "results": results })
                }
            } else if let Some(fqn) = crate::tools::object_value(&args, "full_name") {
                let storage = match ctx.storage.get().await {
                    Ok(s) => s,
                    Err(e) => {
                        return crate::tools::wrap_error(serde_json::json!({
                            "error": format!("storage pool: {}", e)
                        }));
                    }
                };
                resolve(&storage, fqn, offset, budget.applied)
            } else {
                json!({
                    "error": "missing parameter: передайте 'full_name' — полное имя вида '<MetaType>.<Name>' (строка)"
                })
            };
            // Файлы-источники уходят в `_meta` до ужатия: у объекта с десятком
            // расширений их пути съедали бы бюджет страницы.
            let mut paths = crate::tools::take_descriptor_paths(&mut result_value);
            // Структурный инструмент (cap::STRUCTURAL_TOOLS): вместо слепого
            // cap_response — посекционный omit (тяжёлую секцию ЦЕЛИКОМ, не обрезая
            // частично), затем wrap БЕЗ cap. Так enum_synonyms (сотни ключей)
            // выкидывается с count, а enum_values/имена остаются полными.
            if !code_index_core::mcp::cap::is_structural_tool("get_object_structure") {
                return crate::tools::wrap_with_meta(
                    "get_object_structure",
                    result_value,
                    paths.concat(),
                );
            }
            // Ответ-ПОИСК (name_like/full_names) ужимается иначе, чем структура
            // одного объекта: там самая тяжёлая секция — сам массив results, и
            // общий omit выбрасывал его первым же шагом, оставляя клиенту три
            // числа вместо списка найденного. Опознание объектов неприкосновенно.
            if result_value.get("results").is_some() {
                let (result_value, shrink) =
                    code_index_core::mcp::cap::shrink_search_results(result_value, budget.applied);
                // Маркеры ставим свои: общий OMIT_HINT здесь не годится (советует
                // grep_code/grep_body и не называет ни размера, ни ручки).
                // Источники только тех объектов, что остались в ответе.
                let shown = result_value["results"].as_array().map_or(0, Vec::len);
                paths.truncate(shown);
                let mut result_value = result_value;
                result_value["page"] = search_page(&args, &result_value, shown);
                if result_value["page"].is_null() {
                    if let Some(map) = result_value.as_object_mut() {
                        map.remove("page");
                    }
                }
                let mut out =
                    crate::tools::wrap_with_meta_structural(result_value, paths.concat(), false);
                if let Some(obj) = out.as_object_mut() {
                    if shrink.sections_omitted {
                        obj.insert("response_sections_omitted".to_string(), json!(true));
                    }
                    if shrink.results_shortened {
                        obj.insert("response_results_shortened".to_string(), json!(true));
                    }
                    if shrink.any() {
                        obj.insert(
                            "response_shrink_hint".to_string(),
                            json!(shrink_hint(&shrink, &budget)),
                        );
                    }
                    if shrink.any() || budget.requested.is_some() {
                        obj.insert("response_budget_applied".to_string(), json!(budget.applied));
                    }
                }
                return out;
            }
            // Структура ОДНОГО объекта — прежнее поведение: тяжёлая секция
            // (сотни значений перечисления) опускается целиком с `_count`.
            let (result_value, omitted) =
                code_index_core::mcp::cap::omit_oversize_sections(result_value, budget.applied);
            // Имена опущенных секций — по маркерам `<секция>_omitted`, которые
            // проставил omit выше. Нужны, чтобы подсказка называла КОНКРЕТНУЮ
            // секцию и готовый вызов, а не общий совет.
            let omitted_sections = omitted_section_names(&result_value);
            let mut out =
                crate::tools::wrap_with_meta_structural(result_value, paths.concat(), omitted);
            if let Some(obj) = out.as_object_mut() {
                // Готовый вызов собираем только для одиночного объекта: в массовом
                // режиме страницы по секции выключены намеренно.
                let single = crate::tools::object_value(&args, "full_name");
                if let (Some(section), Some(name)) = (omitted_sections.first(), single) {
                    let mut params = vec![
                        ("repo", json!(ctx.repo)),
                        ("full_name", json!(name)),
                        ("sections", json!([section])),
                    ];
                    if include_xml {
                        params.push(("include_xml", json!(true)));
                    }
                    let call = cap::next_call_hint("get_object_structure", &params);
                    obj.insert(
                        "response_sections_omitted_hint".to_string(),
                        json!(format!(
                            "Секции опущены целиком (рядом `<секция>_omitted` + `<секция>_count`): {}. \
                             Любая из них доступна ПОЛНОСТЬЮ — запросите её отдельно, при большом \
                             объёме придёт страницами (в ответе `<секция>_shown`/`<секция>_total` \
                             и вызов следующей страницы). Например — 1 вызов:\n{}",
                            omitted_sections.join(", "),
                            call
                        )),
                    );
                }
                if budget.requested.is_some() {
                    obj.insert("response_budget_applied".to_string(), json!(budget.applied));
                }
            }
            out
        })
    }
}

/// Дополнить структуру подписями и типами из XML: из основного описания объекта
/// и из его копий в расширениях — структура слита из всех копий (#141). Копии
/// читаются, только пока в ответе есть неописанное: у большинства объектов
/// хватает основного описания.
fn add_descriptor_details(
    storage: &code_index_core::storage::Storage,
    areas: &std::sync::OnceLock<Vec<std::path::PathBuf>>,
    value: &mut Value,
    sections: Option<&[String]>,
    has_tables: bool,
    include_xml: bool,
) -> anyhow::Result<()> {
    use crate::xml::object_attributes::{
        add_table_labels, add_xml_details, fields_without_xml, is_fully_described,
    };
    let add = |value: &mut Value, text: &str| -> anyhow::Result<()> {
        if has_tables {
            add_table_labels(text, value, include_xml)?;
        }
        if include_xml {
            add_xml_details(text, value, sections)?;
        }
        Ok(())
    };
    let (primary, text) = value
        .pointer("/descriptor_freshness/path")
        .and_then(Value::as_str)
        .filter(|path| path.ends_with(".xml"))
        .and_then(|path| Some((path.to_owned(), crate::tools::indexed_xml(storage, path)?)))
        .ok_or_else(|| anyhow::anyhow!("no unique indexed Designer XML descriptor"))?;
    add(value, &text)?;
    if is_fully_described(value, include_xml) {
        return Ok(());
    }
    let mut used = Vec::new();
    let areas = areas.get_or_init(|| crate::tools::dump_areas(storage));
    for path in crate::tools::other_descriptors(storage, areas, &primary) {
        if is_fully_described(value, include_xml) {
            break;
        }
        let added =
            crate::tools::indexed_xml(storage, &path).is_some_and(|text| add(value, &text).is_ok());
        if added {
            used.push(path);
        }
    }
    if !used.is_empty() {
        value["descriptor_freshness"]["other_paths"] = json!(used);
    }
    if include_xml {
        let missing = fields_without_xml(value);
        anyhow::ensure!(
            missing.is_empty(),
            "no XML details for fields: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

/// Имена секций, опущенных стражем размера: ключи-маркеры `<секция>_omitted`
/// со значением `true`. Нужны, чтобы подсказка назвала конкретную секцию и
/// собрала готовый вызов за ней; общий текст без имени модель игнорирует.
///
/// Обход рекурсивный: у структуры объекта секции лежат не на верхнем уровне,
/// а внутри `attributes`, и поиск только по верхушке не находил ничего.
/// Порядок — по убыванию `<секция>_count`: первой называем самую крупную,
/// ради которой повторный вызов и делается.
fn omitted_section_names(value: &Value) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<(String, u64)>) {
        if let Some(obj) = v.as_object() {
            for (k, val) in obj {
                if val.as_bool() == Some(true) {
                    if let Some(section) = k.strip_suffix("_omitted") {
                        let count = obj
                            .get(&format!("{section}_count"))
                            .and_then(|c| c.as_u64())
                            .unwrap_or(0);
                        out.push((section.to_string(), count));
                        continue;
                    }
                }
                walk(val, out);
            }
        }
    }
    let mut found: Vec<(String, u64)> = Vec::new();
    walk(value, &mut found);
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found.into_iter().map(|(name, _)| name).collect()
}

/// Подсказка при ужатом ответе-поиске. Обязательны ОБА числа (сколько весил бы
/// полный ответ и каков был бюджет) и КОНКРЕТНАЯ ручка: из ответа «38 объектов,
/// секции опущены» слабая модель не понимает, что делать дальше, — на этом и
/// сорвался разобранный прогон. Совет про grep_code сюда не годится: этих
/// инструментов у вызывающего агента может не быть в разрешённых.
fn shrink_hint(shrink: &cap::SearchShrink, budget: &cap::RequestBudget) -> String {
    let kb = |b: usize| (b + 512) / 1024;
    let hard = cap::response_cap_hard();
    // Запас сверх фактического размера, округлённый до килобайта.
    let suggested = (shrink.full_bytes / 1000 + 2) * 1000;
    let mut s = format!(
        "Ответ ужат под бюджет: полный ответ ≈{} КБ ({} байт) при бюджете {} КБ ({} байт). \
         Опознание объектов (full_name/meta_type/name/synonym) сохранено полностью — \
         работай по нему. ",
        kb(shrink.full_bytes),
        shrink.full_bytes,
        kb(budget.applied),
        budget.applied
    );
    if shrink.sections_omitted {
        s.push_str(
            "Тяжёлые секции внутри элементов опущены — рядом `<секция>_omitted` + \
             `<секция>_count`. ",
        );
    }
    if shrink.results_shortened {
        s.push_str(&format!(
            "Отдано {} элементов из {} (`results_shown` / `results_total`). ",
            shrink.results_shown, shrink.results_total
        ));
    }
    if budget.clamped {
        s.push_str(&format!(
            "Запрошенный `max_response_bytes`={} зажат до потолка сервера {}. ",
            budget.requested.unwrap_or_default(),
            hard
        ));
    }
    if suggested <= hard {
        s.push_str(&format!(
            "Нужны полные секции — повтори ТОТ ЖЕ вызов с `max_response_bytes={}` \
             (потолок сервера {}). ",
            suggested, hard
        ));
    } else {
        s.push_str(&format!(
            "Полный ответ не влезает даже в потолок сервера ({} байт) — сузь набор. ",
            hard
        ));
    }
    s.push_str(
        "Нужны только имена — повтори с `names_only=true` (самый дешёвый режим). \
         Нужен ОДИН объект из списка — вызови с его `full_name`. \
         Сузить набор — `name_like` поточнее и/или `meta_type`.",
    );
    s
}

/// Обработка ОДНОГО объекта по full_name → Value (структура либо
/// {error, did_you_mean}). Свободная fn, а не замыкание: одиночный путь зовёт
/// её inline, массовый — из spawn_blocking со своим соединением из пула
/// (mass_map). `repo_label` — алиас репо, только для текста ошибки.
/// Сузить структуру до запрошенных секций (узкая выборка `sections`). None или
/// пустой список → без изменений. Фильтрует ключи верхнего уровня
/// `attributes_json` (attributes/dimensions/resources/tabular_sections/posting/
/// enum_values/predefined) — рычаг гигиены контекста.
fn apply_sections(value: Value, sections: Option<&[String]>) -> Value {
    match (sections, value) {
        (Some(secs), Value::Object(mut map)) if !secs.is_empty() => {
            map.retain(|k, _| secs.iter().any(|s| s == k));
            Value::Object(map)
        }
        (_, v) => v,
    }
}

/// Страница списка объектов: по критерию — следующие объекты, по списку имён — те
/// имена, что не поместились.
fn search_page(args: &Value, result: &Value, shown: usize) -> Value {
    if let Some(names) = args.get("full_names").and_then(Value::as_array) {
        if shown == 0 || shown >= names.len() {
            return Value::Null;
        }
        return json!({
            "offset": 0, "shown": shown, "total": names.len(), "has_more": true,
            "pin": {"full_names": names[shown..]},
        });
    }
    let offset = crate::tools::offset_arg(args);
    let matched = result["matched"].as_u64().unwrap_or(0) as usize;
    let more = shown > 0 && (shown < matched || result["truncated"] == true);
    if !more && offset == 0 {
        return Value::Null;
    }
    page::block(
        offset,
        shown,
        None,
        more.then_some(offset + shown),
        json!({}),
    )
}

fn page_section(
    value: &mut Value,
    repo: &str,
    sections: Option<&[String]>,
    offset: usize,
    budget: usize,
    include_xml: bool,
) {
    let Some([key]) = sections else { return };
    let Some(items) = value
        .get_mut("attributes")
        .and_then(|a| a.get_mut(key))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let mut page = cap::page_by_bytes(std::mem::take(items), offset, budget);
    *items = std::mem::take(&mut page.items);
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    page.annotate(obj, key);
    if page.has_more || offset > 0 {
        obj.insert(
            "page".into(),
            page::block(
                offset,
                page.shown,
                Some(page.total),
                page.next_offset(),
                json!({}),
            ),
        );
    }
    if let Some(next) = page.next_offset() {
        let mut params = vec![
            ("repo", json!(repo)),
            ("full_name", obj["full_name"].clone()),
            ("sections", json!([key])),
            ("offset", json!(next)),
        ];
        if include_xml {
            params.push(("include_xml", json!(true)));
        }
        let call = cap::next_call_hint("get_object_structure", &params);
        obj.insert(
            "hint".into(),
            json!(format!(
                "Показано {} из {}. Следующая страница — 1 вызов:\n{}",
                page.shown, page.total, call
            )),
        );
    }
}

fn resolve_metadata(
    conn: &rusqlite::Connection,
    repo_label: &str,
    full_name: &str,
    sections: Option<&[String]>,
    names_only: bool,
) -> Value {
    // Нормализация типа метаданных: 'Документ.X' → 'Document.X' (RU/EN, регистр неважен).
    // В metadata_objects.full_name хранится canonical (англ.) тип; без этого
    // 'Документ.РеализацияТоваровУслуг' не находился, хотя объект есть. См. META_FORMS.
    let normalized = crate::code_usages::normalize_object_ref(full_name);
    // Регистр кириллицы: 'Catalog.организации' → 'Catalog.Организации'. Без
    // резолва объект «не находился», и ответ уходил в ветку ошибки, где подбор
    // похожих имён по образцу тоже регистрозависим — did_you_mean выходил пустым.
    let canonical = crate::tools::canonical_object_name(conn, normalized.as_ref());
    let full_name = canonical.as_str();
    let row = conn.query_row(
        "SELECT meta_type, name, synonym, attributes_json \
                     FROM metadata_objects WHERE repo = ? AND full_name = ?",
        params!["default", full_name],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        },
    );

    match row {
        Ok((meta_type, name, synonym, attrs)) => {
            // Режим «только паспорт»: структуру даже не разбираем.
            if names_only {
                return json!({
                    "full_name": full_name,
                    "meta_type": meta_type,
                    "name": name,
                    "synonym": synonym,
                });
            }
            let attrs_value = attrs
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            let attrs_value = apply_sections(attrs_value, sections);
            // Готовые счётчики секций (детерминированно): число элементов каждой
            // секции-массива (tabular_sections, attributes, dimensions, resources,
            // enum_values, …). Модель цитирует counts.tabular_sections, а не
            // пересчитывает массив — LLM занижает длину (10 ТЧ → 5).
            let counts: serde_json::Map<String, Value> = match &attrs_value {
                Value::Object(m) => m
                    .iter()
                    .filter_map(|(k, v)| v.as_array().map(|a| (k.clone(), json!(a.len()))))
                    .collect(),
                _ => serde_json::Map::new(),
            };
            let mut value = json!({
                "full_name": full_name,
                "meta_type": meta_type,
                "name": name,
                "synonym": synonym,
                "attributes": attrs_value,
                "counts": counts,
            });
            // Файл объекта (основы или расширения) разобран не до конца (#138):
            // структура выше частичная, а не полная.
            let broken = crate::index_extras::parse_issues(
                conn,
                crate::index_extras::ISSUE_OBJECT,
                Some(full_name),
            );
            if !broken.is_empty() {
                value["parse_incomplete"] = crate::index_extras::parse_issues_json(&broken, None);
            }
            let namesakes = crate::tools::external_namesakes(conn, normalized.as_ref());
            crate::tools::note_namesakes(&mut value, &namesakes);
            value
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            let suggestions = crate::tools::similar_object_names(conn, full_name);
            json!({
                "error": format!("object '{}' not found in repo '{}'", full_name, repo_label),
                "did_you_mean": suggestions,
                "hint": "Формат '<MetaType>.<Name>': MetaType англ. (Catalog/Document/AccumulationRegister/InformationRegister/ChartOfAccounts/…), Name — точное имя из конфигурации. Список объектов типа — через MCP 1c list_metadata_objects."
            })
        }
        Err(e) => json!({
            "error": format!("database error: {}", e)
        }),
    }
}

#[cfg(test)]
mod tests {
    fn resolve_one(
        conn: &rusqlite::Connection,
        repo: &str,
        name: &str,
        sections: Option<&[String]>,
        names_only: bool,
        offset: usize,
        budget: usize,
    ) -> Value {
        let mut value = resolve_metadata(conn, repo, name, sections, names_only);
        page_section(&mut value, repo, sections, offset, budget, false);
        value
    }

    #[test]
    fn table_labels_are_separate_from_fields_and_use_the_object_language_order() {
        use crate::xml::object_attributes::{add_table_labels, parse_object_structure_xml};
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><Catalog><Properties><Name>Goods</Name></Properties>
          <ChildObjects><TabularSection><Properties><Name>Barcodes</Name>
          <Synonym><v8:item><v8:lang>en</v8:lang><v8:content>Barcodes &amp; tags</v8:content></v8:item>
          <v8:item><v8:lang>ru</v8:lang><v8:content>Штрихкоды</v8:content></v8:item></Synonym></Properties>
          <ChildObjects><Attribute><Properties><Name>Barcode</Name>
          <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Штрихкод</v8:content></v8:item></Synonym>
          </Properties></Attribute></ChildObjects></TabularSection>
          <TabularSection><Properties><Name>Rows</Name><Synonym><v8:item><v8:lang>en</v8:lang>
          <v8:content>Rows</v8:content></v8:item></Synonym></Properties></TabularSection>
          <TabularSection><Properties><Name>Empty</Name></Properties></TabularSection>
          </ChildObjects></Catalog></MetaDataObject>"#;
        for include in [false, true] {
            let mut value = json!({"full_name":"Catalog.Goods","attributes":parse_object_structure_xml(xml).unwrap().to_json()});
            let with_bom = format!("\u{feff}{xml}");
            add_table_labels(if include { &with_bom } else { xml }, &mut value, include).unwrap();
            let tables = &value["attributes"]["tabular_sections"];
            assert_eq!(tables[0]["synonym"], "Штрихкоды");
            assert_eq!(tables[0]["attributes"][0]["synonym"], "Штрихкод");
            assert_eq!(tables[1]["synonym"], "Rows");
            assert!(tables[2].get("synonym").is_none());
            assert_eq!(tables[0].get("synonyms_xml").is_some(), include);
            if include {
                assert_eq!(
                    tables[0]["synonyms_xml"],
                    json!({"ru":"Штрихкоды","en":"Barcodes & tags"})
                );
            }
        }
    }

    #[test]
    fn xml_labels_types_and_pagination_follow_the_requested_section() {
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><Catalog><Properties><Name>Goods</Name>
            <Synonym><v8:item><v8:lang>en</v8:lang><v8:content>Goods &amp; services</v8:content></v8:item>
            <v8:item><v8:lang>ru</v8:lang><v8:content>Товары</v8:content></v8:item></Synonym></Properties>
            <ChildObjects><Attribute><Properties><Name>Unit</Name>
            <Synonym><v8:item><v8:lang>en</v8:lang><v8:content>Unit</v8:content></v8:item></Synonym>
            <Type><v8:Type>cfg:CatalogRef.Units</v8:Type></Type></Properties></Attribute>
            <Attribute><Properties><Name>Code</Name><Type><v8:Type>xs:boolean</v8:Type><v8:Type>xs:string</v8:Type></Type></Properties></Attribute>
            <TabularSection><Properties><Name>Rows</Name></Properties><ChildObjects>
            <Attribute><Properties><Name>Unit</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties></Attribute>
            </ChildObjects></TabularSection></ChildObjects></Catalog></MetaDataObject>"#;
        use crate::xml::object_attributes::{add_xml_details, parse_object_structure_xml};
        let attrs = parse_object_structure_xml(xml).unwrap().to_json();
        let mut value = json!({"full_name":"Catalog.Goods","synonym":"Товары","attributes":attrs});
        add_xml_details(xml, &mut value, None).unwrap();
        assert_eq!(value["synonyms_xml"]["en"], "Goods & services");
        assert_eq!(value["synonyms_xml"]["ru"], "Товары");
        let fields = &value["attributes"]["attributes"];
        assert_eq!(fields[0]["synonyms_xml"]["en"], "Unit");
        assert_eq!(fields[0]["type_xml"], "cfg:CatalogRef.Units");
        assert_eq!(fields[0]["type"], "СправочникСсылка.Units");
        assert_eq!(fields[1]["type_xml"], json!(["xs:boolean", "xs:string"]));
        assert_eq!(
            value["attributes"]["tabular_sections"][0]["attributes"][0]["type_xml"],
            "xs:decimal"
        );
        page_section(&mut value, "repo", Some(&["attributes".into()]), 0, 1, true);
        assert!(value["hint"].as_str().unwrap().contains("include_xml=true"));
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><Enum><Properties><Name>Kinds</Name></Properties>
            <ChildObjects><EnumValue><Properties><Name>Item</Name><Synonym><v8:item><v8:lang>en</v8:lang>
            <v8:content>Product</v8:content></v8:item></Synonym></Properties></EnumValue></ChildObjects></Enum></MetaDataObject>"#;
        let mut value = json!({"full_name":"Enum.Kinds","attributes":{"enum_values":["Item"]}});
        add_xml_details(xml, &mut value, None).unwrap();
        assert_eq!(
            value["attributes"]["enum_synonyms_xml"]["Item"]["en"],
            "Product"
        );
        value["full_name"] = json!("Enum.Other");
        assert!(add_xml_details(xml, &mut value, None).is_err());
    }

    use super::*;

    #[test]
    fn apply_sections_filters_top_level_keys() {
        let v = json!({
            "attributes": [1, 2],
            "tabular_sections": [3],
            "posting": { "Posting": "Allow" },
            "dimensions": []
        });
        // None → без изменений.
        assert_eq!(apply_sections(v.clone(), None), v);
        // Пустой список → без изменений.
        let empty: Vec<String> = vec![];
        assert_eq!(apply_sections(v.clone(), Some(&empty)), v);
        // Только запрошенные ключи (['posting']) остаются.
        let only = vec!["posting".to_string()];
        let filtered = apply_sections(v.clone(), Some(&only));
        let obj = filtered.as_object().unwrap();
        assert_eq!(obj.len(), 1);
        assert!(obj.contains_key("posting"));
        assert!(!obj.contains_key("attributes"));
        // Не-объект (Null) → без изменений (ненайденный объект отдаёт error-Value).
        assert_eq!(apply_sections(Value::Null, Some(&only)), Value::Null);
    }

    /// `names_only=true` → только паспорт объекта, структуры нет.
    /// Отдельный вход нужен именно потому, что `sections=[]` означает
    /// «все секции» (см. тест выше) и попросить одни имена через него нельзя.
    #[test]
    fn names_only_returns_identity_without_structure() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym, attributes_json) \
             VALUES ('default', 'Catalog.СоглашенияСКлиентами', 'Catalog', 'СоглашенияСКлиентами', \
             'Соглашения с клиентами', ?)",
            params![r#"{"attributes":[{"name":"Партнер"},{"name":"Организация"}]}"#],
        )
        .unwrap();

        let v = resolve_one(
            &conn,
            "ut",
            "Catalog.СоглашенияСКлиентами",
            None,
            true,
            0,
            0,
        );
        assert_eq!(v["full_name"], json!("Catalog.СоглашенияСКлиентами"));
        assert_eq!(v["meta_type"], json!("Catalog"));
        assert_eq!(v["name"], json!("СоглашенияСКлиентами"));
        assert_eq!(v["synonym"], json!("Соглашения с клиентами"));
        assert!(
            v.get("attributes").is_none(),
            "структура не должна отдаваться"
        );
        assert!(v.get("counts").is_none());

        // names_only=false → структура на месте (прежнее поведение).
        let full = resolve_one(
            &conn,
            "ut",
            "Catalog.СоглашенияСКлиентами",
            None,
            false,
            0,
            0,
        );
        assert_eq!(full["counts"]["attributes"], json!(2));
    }

    #[test]
    fn omitted_section_names_reads_markers() {
        // Маркеры лежат ВНУТРИ `attributes` — как в реальном ответе структуры
        // объекта, а не на верхнем уровне. Порядок — по убыванию количества.
        let v = json!({
            "attributes": {
                "enum_synonyms_omitted": true,
                "enum_synonyms_count": 814,
                "enum_values_omitted": true,
                "enum_values_count": 816,
                "tabular_sections_omitted": false,
                "attributes": [],
            },
            "counts": { "enum_values": 816 },
        });
        assert_eq!(
            omitted_section_names(&v),
            vec!["enum_values".to_string(), "enum_synonyms".to_string()],
            "первой называется самая крупная секция"
        );
        assert!(omitted_section_names(&json!({ "attributes": [] })).is_empty());
    }

    #[test]
    fn omit_hint_leads_to_the_section_instead_of_denying_it() {
        // Прежняя редакция подсказки утверждала, что полный набор значений
        // перечисления «дампом недоступен», и отправляла искать по коду —
        // после появления страниц по секции это стало неправдой, и выпущенная
        // возможность оставалась невидимой для модели.
        let hint = code_index_core::mcp::cap::OMIT_HINT;
        assert!(
            !hint.contains("недоступен"),
            "подсказка не должна отрицать доступность: {hint}"
        );
        assert!(
            hint.contains("sections=[<секция>]"),
            "нужен путь к секции: {hint}"
        );
        assert!(hint.contains("offset="), "нужно упоминание страниц: {hint}");
    }

    #[test]
    fn single_section_is_paged_by_bytes_with_next_call() {
        use rusqlite::Connection;
        let conn = Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        // Перечисление с сотней значений — как крупные типовые перечисления,
        // где раньше секция выбрасывалась целиком и была недоступна.
        let values: Vec<Value> = (0..100)
            .map(|i| json!({ "name": format!("Значение{}", i), "synonym": format!("Подпись {}", i) }))
            .collect();
        let attrs = json!({ "enum_values": values, "attributes": [] }).to_string();
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym, attributes_json) \
             VALUES ('default','Enum.ХозяйственныеОперации','Enum','ХозяйственныеОперации',NULL,?1)",
            params![attrs],
        )
        .unwrap();

        let secs = vec!["enum_values".to_string()];
        let first = resolve_one(
            &conn,
            "ut",
            "Enum.ХозяйственныеОперации",
            Some(&secs),
            false,
            0,
            3_000,
        );
        let shown = first["enum_values_shown"].as_u64().unwrap() as usize;
        assert!(
            shown > 0 && shown < 100,
            "страница набирается по бюджету: {shown}"
        );
        assert_eq!(first["enum_values_total"], json!(100));
        assert_eq!(first["enum_values_has_more"], json!(true));
        assert_eq!(
            first["attributes"]["enum_values"].as_array().unwrap().len(),
            shown
        );
        let hint = first["hint"].as_str().unwrap();
        assert!(
            hint.contains(&format!("offset={}", shown)),
            "подсказка несёт смещение следующей страницы: {hint}"
        );

        // Продолжение со смещения доходит до конца набора.
        let last = resolve_one(
            &conn,
            "ut",
            "Enum.ХозяйственныеОперации",
            Some(&secs),
            false,
            90,
            3_000,
        );
        assert_eq!(last["enum_values_offset"], json!(90));
        assert_eq!(last["enum_values_shown"], json!(10));
        assert_eq!(last["enum_values_has_more"], json!(false));
        assert!(
            last.get("hint").is_none(),
            "конец набора — продолжать некуда"
        );
    }
}
