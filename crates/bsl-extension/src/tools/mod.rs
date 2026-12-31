// MCP-инструменты, специфичные для конфигураций 1С.
//
// Все четыре инструмента опираются на таблицы, заполняемые
// `index_extras::run_index_extras` (этап 4):
//
// - `get_object_structure` — читает строку из `metadata_objects` по
//   full_name и возвращает meta_type/name/synonym/attributes.
// - `get_form_handlers` — читает запись из `metadata_forms` по
//   (owner_full_name, form_name) и возвращает массив (event, handler).
// - `get_event_subscriptions` — отдаёт все подписки репо из
//   `event_subscriptions` (с опциональной фильтрацией по handler-модулю).
// - `find_path_bsl` — проходит по `proc_call_graph` через recursive CTE
//   и возвращает первый путь из caller в callee длиной до max_depth
//   (BSL-вариант универсального `find_path` ядра по таблице `calls`).
//
// Регистрируются в `BslLanguageProcessor::additional_tools()` и
// попадают в MCP `tools/list` только если хотя бы у одного репо
// `language = "bsl"` (этап 1.5/1.6 → conditional registration).

pub mod bsl_sql;
pub mod find_data_path;
pub mod find_path_bsl;
pub mod find_references;
pub mod get_data_links;
pub mod get_dcs_schema;
pub mod get_event_subscriptions;
pub mod get_form_handlers;
pub mod get_object_profile;
pub mod get_object_structure;
pub mod get_register_writers;
pub mod get_role_rights;
pub mod posting_map;
pub mod search_terms;
pub mod structure;
mod subscription_sources;

pub use bsl_sql::BslSqlTool;
pub use find_data_path::FindDataPathTool;
pub use find_path_bsl::FindPathBslTool;
pub use find_references::FindReferencesTool;
pub use get_data_links::GetDataLinksTool;
pub use get_dcs_schema::GetDcsSchemaTool;
pub use get_event_subscriptions::GetEventSubscriptionsTool;
pub use get_form_handlers::GetFormHandlersTool;
pub use get_object_profile::GetObjectProfileTool;
pub use get_object_structure::GetObjectStructureTool;
pub use get_register_writers::GetRegisterWritersTool;
pub use get_role_rights::GetRoleRightsTool;
pub use posting_map::PostingMapTool;
pub use search_terms::SearchTermsTool;
pub use structure::{GetLineContextTool, GetNodeStructureTool, QueryCallSitesTool};
pub(crate) use subscription_sources::is_extension;

use serde_json::{json, Value};

macro_rules! data_link_scope {
    () => {
        "Граф не учитывает корневой Type констант, критериев отбора, параметров сеанса и общих реквизитов и тип параметра команды (CommandParameterType). Реквизиты адресации задачи дают рёбра addressing_attr. Состав определяемых типов учитывается отдельно (defined_type_content). Тип значения характеристик ПВХ даёт рёбра value_type (from_path=Type); больше 30 целей дополнительно помечаются узлом *Multiple, как у реквизитов. "
    };
}
use data_link_scope;

/// Индексы версии данных до 29 у полей с более чем 30 целями хранят только
/// пометку `*Multiple`, без самих целей. Пока база не перестроена, ответ об
/// этом говорит; в новых индексах цели записаны все.
fn warn_collapsed_refs(conn: &rusqlite::Connection, result: &mut Value) {
    let collapsed: rusqlite::Result<bool> = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM data_links m WHERE m.repo=?1 AND m.to_object='*Multiple'
           AND NOT EXISTS(SELECT 1 FROM data_links t WHERE t.repo=m.repo AND t.from_object=m.from_object
             AND t.from_path=m.from_path AND t.link_kind=m.link_kind AND substr(t.to_object,1,1)<>'*'))",
        [crate::index_extras::REPO_DEFAULT],
        |r| r.get(0),
    );
    let warning = match collapsed {
        Ok(false) => return,
        Ok(true) => {
            result["collapsed_composites_in_repo"] = json!(true);
            "Индекс построен прежней версией: у полей с более чем 30 ссылочными целями сами цели не записаны, входящие ссылки могут быть неполными. Полные сведения появятся после перестройки (index --force). Проверьте поля через get_data_links(object='*Multiple', direction='in') и их типы через get_object_structure."
        }
        Err(e) => {
            tracing::debug!(%e, "could not check collapsed data links");
            "Не удалось проверить наличие полей *Multiple. Входящие ссылки могут быть неполными."
        }
    };
    result["hint"] = match result["hint"].as_str() {
        Some(hint) => json!(format!("{hint}\n{warning}")),
        None => json!(warning),
    };
}

/// Read the original spelling only from the indexed descriptor. A translated
/// event is not reversible, and two extensions may use different spellings.
pub(crate) fn add_form_events(
    storage: &code_index_core::storage::Storage,
    handlers: &mut [Value],
    paths: &[String],
) {
    use crate::xml::forms::{form_event_to_russian, parse_events};
    let sources: Vec<_> = paths
        .iter()
        .filter(|p| p.ends_with("/Form.xml"))
        .filter_map(|path| {
            let events = parse_events(&indexed_xml(storage, path)?, false).ok()?;
            Some((path, events))
        })
        .collect();
    for h in handlers {
        if h["kind"] == "command" || h["binding"] == "command" {
            continue;
        }
        let mut names = sources
            .iter()
            .filter(|(p, _)| {
                h["source_path"]
                    .as_str()
                    .or(h["path"].as_str())
                    .is_none_or(|v| v == p.as_str())
            })
            .flat_map(|(_, items)| items)
            .filter(|item| {
                item.kind == "event"
                    && h["element"].as_str() == item.element.as_deref()
                    && h["handler"].as_str().or(h["callee"].as_str()) == Some(item.handler.as_str())
                    && h["event"] == form_event_to_russian(&item.event)
            })
            .map(|item| item.event.as_str());
        if let Some(first) = names.next() {
            if names.all(|n| n == first) {
                h["event_xml"] = json!(first);
            }
        }
    }
}

#[test]
fn original_form_event_is_scoped_to_handler_and_element() {
    use code_index_core::storage::{models::FileRecord, Storage};
    let storage = Storage::open_in_memory().unwrap();
    let path = "Catalogs/Goods/Forms/Item/Ext/Form.xml";
    let xml = r#"<Form><ChildItems><InputField name="Kind"><Events><Event name="OnChange">Changed</Event></Events></InputField></ChildItems></Form>"#;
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

    let mut rows = vec![
        json!({"event":"ПриИзменении","handler":"Changed","element":"Kind"}),
        json!({"event":"ПриИзменении","handler":"Changed","element":"Other"}),
        json!({"kind":"command","event":"ПриИзменении","handler":"Changed","element":"Kind"}),
    ];
    add_form_events(&storage, &mut rows, &[path.into()]);
    assert_eq!(rows[0]["event_xml"], "OnChange");
    assert!(rows[1].get("event_xml").is_none());
    assert!(rows[2].get("event_xml").is_none());
}

fn indexed_xml(storage: &code_index_core::storage::Storage, path: &str) -> Option<String> {
    let id = storage.get_file_id_by_path(path).ok()??;
    match storage.read_text_content(id).ok()? {
        Some(text) => Some(text),
        None => storage.read_file_content(id).ok()??.0,
    }
}

/// Области выгрузки по путям индекса, в порядке слияния структуры.
fn dump_areas(storage: &code_index_core::storage::Storage) -> Vec<std::path::PathBuf> {
    let areas = storage
        .conn()
        .prepare_cached(
            // LIKE с простым окончанием проходит индекс путей быстрее GLOB и substr;
            // лишнее (`XConfiguration.xml`) отсеивается ниже.
            "SELECT path FROM files WHERE path LIKE '%Configuration.xml'",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    let mut areas: Vec<std::path::PathBuf> = match areas {
        Ok(paths) => paths
            .iter()
            .map(std::path::Path::new)
            .filter(|path| path.file_name() == Some("Configuration.xml".as_ref()))
            .filter_map(|path| path.parent().map(Into::into))
            .collect(),
        Err(error) => {
            tracing::warn!("области выгрузки: {}", error);
            return Vec::new();
        }
    };
    crate::index_extras::sort_base_first(std::path::Path::new(""), &mut areas);
    areas
}

/// Описания того же объекта в остальных областях выгрузки (расширения, #141).
/// `primary` — путь основного описания.
fn other_descriptors(
    storage: &code_index_core::storage::Storage,
    areas: &[std::path::PathBuf],
    primary: &str,
) -> Vec<String> {
    let primary = std::path::Path::new(primary);
    // Путь внутри области: ближайшая к файлу область — его собственная.
    let Some(relative) = areas
        .iter()
        .filter_map(|area| primary.strip_prefix(area).ok())
        .min_by_key(|relative| relative.components().count())
    else {
        return Vec::new();
    };
    areas
        .iter()
        .map(|area| area.join(relative))
        .filter(|path| path != primary)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .filter(|path| {
            storage
                .get_file_id_by_path(path)
                .is_ok_and(|id| id.is_some())
        })
        .collect()
}

/// Свежесть файла-описания объекта. Данные из форм, модулей и расширений
/// могут собираться из других файлов, поэтому у всего объекта нет одного mtime.
fn add_descriptor_freshness(
    storage: &code_index_core::storage::Storage,
    root: Option<&std::path::Path>,
    object: &mut Value,
) {
    let Some((root, full_name)) = root.zip(object.get("full_name").and_then(Value::as_str)) else {
        return;
    };
    let Some((kind, name, owner)) =
        crate::index_extras::lookup_object_meta(storage.conn(), full_name)
    else {
        return;
    };
    let Some(folder) = crate::index_extras::plural_folder(&kind) else {
        return;
    };
    // Вложенная подсистема лежит по цепочке родителей (#120):
    // `Subsystem.A.Subsystem.B` → `Subsystems/A/Subsystems/B.xml`.
    let (xml, mdo) = match full_name
        .strip_prefix("Subsystem.")
        .filter(|chain| kind == "Subsystem" && chain.contains(".Subsystem."))
    {
        Some(chain) => {
            let dir = chain.replace(".Subsystem.", "/Subsystems/");
            (
                format!("{folder}/{dir}.xml"),
                format!("{folder}/{dir}/{name}.mdo"),
            )
        }
        None => (
            format!("{folder}/{name}.xml"),
            format!("{folder}/{name}/{name}.mdo"),
        ),
    };
    let candidates = if owner.is_empty() {
        vec![format!("base/{xml}"), xml, format!("src/{mdo}"), mdo]
    } else {
        vec![format!("{owner}/{xml}")]
    };
    let mut files = candidates
        .iter()
        .filter_map(|path| storage.get_file_by_path(path).ok().flatten());
    if let (Some(file), None) = (files.next(), files.next()) {
        let mut freshness = code_index_core::mcp::tools::file_freshness(root, &file);
        freshness.insert("path".into(), json!(file.path));
        object["descriptor_freshness"] = Value::Object(freshness);
    }
}

fn descriptor_paths(object: &Value) -> Vec<String> {
    let objects = match object.get("results").and_then(Value::as_array) {
        Some(results) => results.as_slice(),
        None => std::slice::from_ref(object),
    };
    objects
        .iter()
        .filter_map(|item| {
            item.pointer("/descriptor_freshness/path")?
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

/// Файлы-источники каждого объекта ответа: основное описание и прочитанные
/// копии из расширений (`other_paths`). Сам список копий из ответа убирается.
fn take_descriptor_paths(object: &mut Value) -> Vec<Vec<String>> {
    let is_list = object.get("results").is_some_and(Value::is_array);
    let objects = if is_list {
        object["results"].as_array_mut().map(Vec::as_mut_slice)
    } else {
        Some(std::slice::from_mut(object))
    };
    objects
        .into_iter()
        .flatten()
        .map(|item| {
            let mut paths = descriptor_paths(item);
            let others = item
                .get_mut("descriptor_freshness")
                .and_then(Value::as_object_mut)
                .and_then(|freshness| freshness.remove("other_paths"));
            if let Some(Value::Array(others)) = others {
                paths.extend(others.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            paths
        })
        .collect()
}

/// Описание параметра `offset` в схемах инструментов.
pub(crate) fn offset_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Сколько записей пропустить. Для следующей страницы бери готовый вызов из page.next_call ответа."
    })
}

/// Описание параметра `list` в схемах сводных инструментов.
pub(crate) fn list_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "Отдать содержимое плоским списком items, страницами по размеру ответа. Нужен, когда сводка не поместилась и пришли счётчики: готовый вызов — в page.next_call."
    })
}

pub(crate) fn offset_arg(args: &Value) -> usize {
    args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize
}

/// Завернуть результат BSL-tool'а в `{result, _meta: {dependent_files: [...]}}`
/// для cache-ci event-based invalidation (Phase 2). Инструменты без
/// известного файла-источника передают пустой массив.
pub(crate) fn wrap_with_meta(tool: &str, result: Value, dependent_files: Vec<String>) -> Value {
    // cap_response (обрез массивов с сэмплом) применяется ТОЛЬКО если инструмент
    // в списке `[mcp].cap_tools` (параметр сервера; дефолт — cap::DEFAULT_CAP_TOOLS).
    // Иначе ответ как есть. Серверная нода ужимает ДО federation-провода и клиента
    // (не давая harness'у сбросить громадный tool_result на диск).
    let (result, truncated) = if code_index_core::mcp::cap::cap_applies(tool) {
        cap_page(tool, result, code_index_core::mcp::cap::response_cap())
    } else {
        (result, false)
    };
    let mut out = json!({
        "result": result,
        "_meta": { "dependent_files": dependent_files },
    });
    if truncated {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("response_truncated".to_string(), json!(true));
            obj.insert(
                "response_truncated_hint".to_string(),
                json!(code_index_core::mcp::cap::CAP_HINT),
            );
        }
    }
    out
}

/// Списки, которые инструмент листает: смещение страницы считается по ним.
fn paged_lists(tool: &str) -> &'static [&'static str] {
    match tool {
        "bsl_sql" => &["rows"],
        "search_terms" => &["results"],
        "find_references" | "get_form_handlers" => &["items"],
        "get_event_subscriptions" => &["subscriptions"],
        "get_data_links" => &["in", "out"],
        "get_register_writers" => &["writers", "writes_to"],
        "get_role_rights" => &["roles", "objects"],
        _ => &[],
    }
}

/// `cap_response` с поправкой страницы. Предел размера режет список уже после того,
/// как посчитано продолжение: без поправки следующая страница начиналась бы за
/// срезанными строками, и они терялись бы.
fn cap_page(tool: &str, mut result: Value, budget: usize) -> (Value, bool) {
    use code_index_core::mcp::{cap::cap_response, page};
    let count = |value: &Value, key: &str| value[key].as_array().map_or(0, Vec::len);
    let lists = paged_lists(tool);
    let before: Vec<usize> = lists.iter().map(|key| count(&result, key)).collect();
    let fits = |value: &Value| budget == 0 || value.to_string().len() <= budget;
    let mut truncated = false;
    if tool == "get_register_writers" && !fits(&result) {
        // Смещение у сторон общее, поэтому и режутся они одинаково.
        let cut = |n: usize| {
            let mut value = result.clone();
            for (key, len) in lists.iter().zip(&before).filter(|(_, len)| **len > n) {
                if let Some(list) = value[key].as_array_mut() {
                    list.truncate(n);
                }
                value[format!("{key}_total")] = json!(len);
                value[format!("{key}_truncated")] = json!(true);
            }
            value
        };
        let (mut low, mut high) = (1, before.iter().copied().max().unwrap_or(1).max(1));
        while low < high {
            let middle = (low + high).div_ceil(2);
            if fits(&cut(middle)) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        result = cut(low);
        truncated = true;
    }
    let (mut result, capped) = cap_response(result, budget);
    if !(truncated || capped) {
        return (result, false);
    }
    let known = result["page"].clone();
    let offset = known["offset"].as_u64().unwrap_or(0) as usize;
    let mut pages = Vec::new();
    for (key, len) in lists.iter().zip(&before) {
        let shown = count(&result, key);
        if shown == *len {
            continue;
        }
        let total = known["total"].as_u64().map(|total| total as usize);
        let total = total.or_else(|| (known["has_more"] != true).then_some(offset + len));
        let pin = match tool {
            "get_data_links" => json!({"direction": key}),
            _ => known.get("pin").cloned().unwrap_or(json!({})),
        };
        pages.push(page::block(offset, shown, total, Some(offset + shown), pin));
    }
    // У сторон с общим смещением продолжение одно.
    if tool == "get_register_writers" {
        pages.truncate(1);
    }
    let mut pages = pages.into_iter();
    if let Some(mut first) = pages.next() {
        if let Some(note) = known.get("note") {
            first["note"] = note.clone();
        }
        if let Some(second) = pages.next() {
            first["also"] = second;
        }
        result["page"] = first;
    }
    (result, true)
}

/// Обёртка для СТРУКТУРНЫХ инструментов (get_object_structure и др. из
/// `cap::STRUCTURAL_TOOLS`): `{result, _meta}` БЕЗ `cap_response` — слепой обрез
/// массивов исказил бы авторитетную структуру объекта 1С (получишь «1 значение
/// перечисления из 816»). Размером такие tools управляют сами через
/// `cap::omit_oversize_sections` (тяжёлую секцию целиком) ДО этой обёртки.
/// `omitted` → добавить верхнеуровневый маркер + hint.
pub(crate) fn wrap_with_meta_structural(
    result: Value,
    dependent_files: Vec<String>,
    omitted: bool,
) -> Value {
    let mut out = json!({
        "result": result,
        "_meta": { "dependent_files": dependent_files },
    });
    if omitted {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("response_sections_omitted".to_string(), json!(true));
            obj.insert(
                "response_sections_omitted_hint".to_string(),
                json!(code_index_core::mcp::cap::OMIT_HINT),
            );
        }
    }
    out
}

/// Сохранить _meta даже на ошибке, чтобы клиенты всегда получали единый формат
/// `{result, _meta}`. Tool сам помещает в `result` что нужно (включая `{error: ...}`).
pub(crate) fn wrap_error(error_value: Value) -> Value {
    // Ошибки крошечные и капу не подлежат — без cap, без hint.
    wrap_with_meta_structural(error_value, Vec::new(), false)
}

/// Непустая строка объявленного параметра `key`.
pub(crate) fn object_value<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

/// Перенести имя объекта в объявленный параметр `key`, если агент назвал его
/// иначе (`name`, `document`, как угодно): объект у такого инструмента один.
/// Объявленный параметр главнее, а собственные параметры инструмента и общие
/// модификаторы именем объекта не считаются (#210).
///
/// НЕ применять в multi-object инструментах (`find_data_path` from/to,
/// `get_form_handlers` owner+form_name) — там имя ключа значимо.
pub(crate) fn adopt_object_name(
    tool: &dyn code_index_core::extension::IndexTool,
    key: &str,
    args: &mut serde_json::Map<String, Value>,
) {
    const SERVICE: &[&str] = &[
        "depth",
        "limit",
        "direction",
        "sections",
        "language",
        "max_depth",
        "name_like",
        "meta_type",
        "names_only",
        "max_response_bytes",
        "path_glob",
        "repos",
    ];
    let empty = |v: &Value| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
    if args.get(key).is_some_and(|v| !empty(v)) {
        return;
    }
    let schema = tool.input_schema();
    let found = args
        .iter()
        .find(|(k, v)| {
            schema["properties"].get(k.as_str()).is_none()
                && !SERVICE.contains(&k.as_str())
                && v.is_string()
                && !empty(v)
        })
        .map(|(k, _)| k.clone());
    if let Some(value) = found.and_then(|k| args.remove(&k)) {
        args.insert(key.to_string(), value);
    }
}

/// singular meta_type → имя папки выгрузки (plural), под которым хранятся
/// формы (`metadata_forms.owner_full_name`) и модули (`metadata_modules.full_name`).
/// Возвращает `None` для пустого типа. Покрывает все типы, у которых бывают
/// формы или модули; общий хелпер get_object_profile и get_form_handlers.
pub(crate) fn meta_type_to_folder(meta_type: &str) -> Option<String> {
    let folder = match meta_type {
        "Catalog" => "Catalogs",
        "Document" => "Documents",
        "DocumentJournal" => "DocumentJournals",
        "Enum" => "Enums",
        "Report" => "Reports",
        "DataProcessor" => "DataProcessors",
        "InformationRegister" => "InformationRegisters",
        "AccumulationRegister" => "AccumulationRegisters",
        "AccountingRegister" => "AccountingRegisters",
        "CalculationRegister" => "CalculationRegisters",
        "ChartOfCharacteristicTypes" => "ChartsOfCharacteristicTypes",
        "ChartOfAccounts" => "ChartsOfAccounts",
        "ChartOfCalculationTypes" => "ChartsOfCalculationTypes",
        "ExchangePlan" => "ExchangePlans",
        "BusinessProcess" => "BusinessProcesses",
        "Task" => "Tasks",
        "SettingsStorage" => "SettingsStorages",
        "CommonForm" => "CommonForms",
        "Constant" => "Constants",
        "FilterCriterion" => "FilterCriteria",
        "Sequence" => "Sequences",
        // Незнакомый тип — эвристика 1С «+s» (Document→Documents, Report→Reports);
        // покрывает регулярные случаи, нерегулярные (ChartOf*) перечислены явно выше.
        other if !other.is_empty() => return Some(format!("{}s", other)),
        _ => return None,
    };
    Some(folder.to_string())
}

/// Развернуть плоский критерий-селектор в список `full_name` по индексу
/// метаданных. ОБЩАЯ конвенция объектно-ключевых инструментов: вместо одного
/// имени модель передаёт предикат (`name_like` — подстрока имени объекта +
/// опц. `meta_type`), сервер сам разворачивает его в набор за один SQL по
/// `metadata_objects` (`repo='default'` — как в `resolve_one`), дальше набор
/// уходит в `mass_map`. Это форма ПРЕДИКАТА (высокий adoption, как sections=),
/// а не форма списка (`full_names[]` модель спонтанно не собирает).
///
/// `cap` — потолок объектов (защита от широкого критерия вроде LIKE '%а%').
/// Останавливаемся на `cap + 1`-м подходящем объекте, чтобы отличить «ровно cap»
/// от «больше cap». Возвращает `(full_names ≤ cap, truncated)`.
///
/// Совпадение проверяется в Rust, а не в SQL: SQLite сворачивает регистр только
/// для ASCII, и кириллица `LIKE` регистрозначима. Здесь работает
/// Unicode-регистронезависимое сравнение (см. [`LikePattern`]).
///
/// Адаптер «только имена» — для тестов критерия: рабочему пути нужна ещё и
/// причина совпадения, поэтому он зовёт [`expand_object_criterion_matched`].
#[cfg(test)]
pub(crate) fn expand_object_criterion(
    conn: &rusqlite::Connection,
    name_like: &str,
    meta_type: Option<&str>,
    cap: usize,
) -> rusqlite::Result<(Vec<String>, bool)> {
    let (rows, truncated) = expand_object_criterion_matched(conn, name_like, meta_type, 0, cap)?;
    Ok((rows.into_iter().map(|(fqn, _)| fqn).collect(), truncated))
}

/// Причина совпадения объекта с критерием-селектором.
///
/// Объект возвращается один раз, даже если совпало несколько полей.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MatchedBy {
    /// Совпало имя объекта (`metadata_objects.name`).
    pub(crate) name: bool,
    /// Совпал основной синоним (`metadata_objects.synonym`).
    pub(crate) synonym: bool,
    /// Языки подписей синонима (`metadata_objects.synonyms_json`), текст которых
    /// совпал и отличается от основного синонима (#123). Отсортированы, без
    /// повторов: подпись, равная основному синониму, даёт только `synonym`.
    pub(crate) languages: Vec<String>,
}

impl MatchedBy {
    /// Метки для поля `matched_by`: `name`, `synonym` и `synonym:<язык>`.
    pub(crate) fn tokens(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(2 + self.languages.len());
        if self.name {
            out.push("name".to_string());
        }
        if self.synonym {
            out.push("synonym".to_string());
        }
        out.extend(self.languages.iter().map(|l| format!("synonym:{l}")));
        out
    }

    fn is_empty(&self) -> bool {
        !self.name && !self.synonym && self.languages.is_empty()
    }
}

/// Есть ли в `metadata_objects` колонка `synonyms_json`. Индекс, собранный до
/// #123, её не содержит, а сервер чтения схему не меняет — поиск тогда идёт по
/// имени и основному синониму, как раньше.
fn has_synonyms_json(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(metadata_objects)")?;
    let found = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|c| c == "synonyms_json");
    Ok(found)
}

/// LIKE-шаблон критерия, скомпилированный в Unicode-регистронезависимый regex.
///
/// Семантика сохранена фактическая (SQLite `LIKE`), но регистр сворачивается
/// по-юникодному:
/// - `%` — произвольная последовательность символов (в том числе пустая);
/// - `_` — ровно один Unicode-символ;
/// - всё остальное — буквально, включая `\` (обратная косая черта НЕ экранирует);
/// - сравнение — поиск ВНУТРИ строки, а не полное совпадение;
/// - обе строки предварительно приводятся к NFC: имена 1С приходят в разных
///   формах нормализации, и без этого «й» из двух кодовых точек не совпадала.
///
/// Сворачивание регистра делает regex (`case_insensitive`), а не SQLite
/// `lower`/`NOCASE` — те знают только ASCII.
pub(crate) struct LikePattern {
    re: regex::Regex,
}

impl LikePattern {
    pub(crate) fn new(pattern: &str) -> Result<Self, regex::Error> {
        use unicode_normalization::UnicodeNormalization;
        let mut src = String::with_capacity(pattern.len() * 2 + 8);
        let mut literal = String::new();
        for ch in pattern.nfc() {
            match ch {
                '%' | '_' => {
                    if !literal.is_empty() {
                        src.push_str(&regex::escape(&literal));
                        literal.clear();
                    }
                    src.push_str(if ch == '%' { ".*" } else { "." });
                }
                other => literal.push(other),
            }
        }
        if !literal.is_empty() {
            src.push_str(&regex::escape(&literal));
        }
        // `(?s)` — `_`/`%` захватывают и перевод строки (как в SQLite).
        let re = regex::RegexBuilder::new(&format!("(?s){src}"))
            .case_insensitive(true)
            .build()?;
        Ok(Self { re })
    }

    /// Есть ли совпадение внутри `haystack` (поиск, не полное совпадение).
    pub(crate) fn is_match(&self, haystack: &str) -> bool {
        use unicode_normalization::UnicodeNormalization;
        let normalized: String = haystack.nfc().collect();
        self.re.is_match(&normalized)
    }
}

/// Развернуть критерий в список `full_name` вместе с причиной совпадения.
///
/// Чтение потоковое: SQL отбирает строки по `repo='default'` (и `meta_type`,
/// если он задан) в порядке `full_name`, совпадение по имени/синониму считается
/// в Rust, обход останавливается на `cap + 1`-м подходящем объекте — весь
/// `metadata_objects` в память не поднимается.
pub(crate) fn expand_object_criterion_matched(
    conn: &rusqlite::Connection,
    name_like: &str,
    meta_type: Option<&str>,
    mut skip: usize,
    cap: usize,
) -> rusqlite::Result<(Vec<(String, MatchedBy)>, bool)> {
    // meta_type канонизируем (RU→EN, как resolve_one); неизвестный тип оставляем
    // как есть — SQL просто вернёт 0 строк (критерий ни с чем не совпал).
    let canon = meta_type.map(|t| match english_kind(t) {
        Some(c) => c.to_string(),
        None => t.to_string(),
    });
    let pattern = match LikePattern::new(name_like) {
        Ok(p) => p,
        // Трансляция LIKE→regex не может не собраться, но паниковать в поиске
        // незачем: невалидный шаблон = «ничего не совпало».
        Err(_) => return Ok((Vec::new(), false)),
    };
    let labels_col = if has_synonyms_json(conn)? {
        "synonyms_json"
    } else {
        "NULL"
    };
    let filter = if canon.is_some() {
        "AND meta_type = ?1 "
    } else {
        ""
    };
    let sql = format!(
        "SELECT full_name, name, synonym, {labels_col} FROM metadata_objects \
         WHERE repo = 'default' {filter}ORDER BY full_name"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = match &canon {
        Some(mt) => stmt.query(rusqlite::params![mt])?,
        None => stmt.query([])?,
    };
    let mut out: Vec<(String, MatchedBy)> = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        if code_index_core::storage::search_support::deadline_expired() {
            truncated = true;
            break;
        }
        let full_name: String = row.get(0)?;
        let name: Option<String> = row.get(1)?;
        let synonym: Option<String> = row.get(2)?;
        let labels: Option<String> = row.get(3)?;
        let mut matched_by = MatchedBy {
            name: name.as_deref().is_some_and(|n| pattern.is_match(n)),
            // NULL и пустой синоним просто не совпадают.
            synonym: synonym
                .as_deref()
                .filter(|s| !s.is_empty())
                .is_some_and(|s| pattern.is_match(s)),
            languages: Vec::new(),
        };
        if let Some(labels) = labels.as_deref() {
            // Повреждённый JSON — как отсутствие подписей, поиск не падает.
            let map: std::collections::BTreeMap<String, String> =
                serde_json::from_str(labels).unwrap_or_default();
            for (lang, text) in map {
                if text.is_empty() || synonym.as_deref() == Some(text.as_str()) {
                    continue;
                }
                if pattern.is_match(&text) {
                    matched_by.languages.push(lang);
                }
            }
        }
        if matched_by.is_empty() {
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if out.len() >= cap {
            // Нашли `cap + 1`-й подходящий объект — набор шире потолка.
            truncated = true;
            break;
        }
        out.push((full_name, matched_by));
    }
    Ok((out, truncated))
}

/// Привести имя объекта к тому, как оно записано в конфигурации: `Catalog.организации`
/// → `Catalog.Организации`. Возвращает `None`, если такого объекта в перечне нет
/// (тогда вызывающий работает с исходной строкой — так узлы, которых нет в
/// `metadata_objects`, вроде обобщённых `*DefinedType.…`, остаются рабочими).
///
/// Зачем: имена объектов 1С кириллические, регистр в них легко перепутать, а
/// SQLite кириллицу не сворачивает — точное сравнение промахивалось МОЛЧА, и
/// связи данных отвечали «на объект никто не ссылается», регистраторы —
/// «регистраторов нет». Пустой ответ читался как содержательный вывод.
/// Один резолв на входе инструмента лечит это для всех запросов сразу: дальше
/// обход идёт по каноническим значениям, взятым из самой базы.
///
/// Сначала точное совпадение (обычный путь, один seek по UNIQUE), затем поиск
/// по ключу `full_name_key` (= lower(full_name), индекс `idx_mo_full_key`), затем
/// то же с переводом русских видов (`ОбщийМодуль.X` → `CommonModule.X`).
pub(crate) fn resolve_object_name(conn: &rusqlite::Connection, input: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    use unicode_normalization::UnicodeNormalization;
    if input.is_empty() {
        return None;
    }
    let input: String = input.nfc().collect();
    let exact: Option<String> = conn
        .query_row(
            "SELECT full_name FROM metadata_objects WHERE repo = 'default' AND full_name = ?1",
            rusqlite::params![&input],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if exact.is_some() {
        return exact;
    }
    conn.query_row(
        "SELECT full_name FROM metadata_objects \
         WHERE repo = 'default' AND full_name_key = ?1 ORDER BY full_name LIMIT 1",
        rusqlite::params![input.to_lowercase()],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
    .or_else(|| {
        // Имя без типа: объект определён, если такое имя в конфигурации одно (#170).
        // Для имени с типом перечень не просматриваем: это лишний полный проход.
        if input.contains('.') {
            let english = with_english_kinds(&input)?;
            return resolve_object_name(conn, &english);
        }
        match objects_named(conn, &input).as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    })
}

/// Русские имена видов, которых нет в `canonical_meta_type`: там только виды с
/// менеджером в коде, и по той же таблице переводятся литералы `bsl_sql`, где
/// `'Роль.Записать'` может быть вызовом метода переменной.
const RU_KINDS: &[(&str, &str, &str)] = &[
    ("ОбщийМодуль", "ОбщиеМодули", "CommonModule"),
    ("Подсистема", "Подсистемы", "Subsystem"),
    (
        "ПодпискаНаСобытие",
        "ПодпискиНаСобытия",
        "EventSubscription",
    ),
    ("РегламентноеЗадание", "РегламентныеЗадания", "ScheduledJob"),
    (
        "ФункциональнаяОпция",
        "ФункциональныеОпции",
        "FunctionalOption",
    ),
    (
        "ПараметрФункциональныхОпций",
        "ПараметрыФункциональныхОпций",
        "FunctionalOptionsParameter",
    ),
    ("ОпределяемыйТип", "ОпределяемыеТипы", "DefinedType"),
    ("ОбщийРеквизит", "ОбщиеРеквизиты", "CommonAttribute"),
    ("Роль", "Роли", "Role"),
    ("ОбщаяФорма", "ОбщиеФормы", "CommonForm"),
    ("ОбщаяКоманда", "ОбщиеКоманды", "CommonCommand"),
    ("ГруппаКоманд", "ГруппыКоманд", "CommandGroup"),
    ("ОбщийМакет", "ОбщиеМакеты", "CommonTemplate"),
    ("ОбщаяКартинка", "ОбщиеКартинки", "CommonPicture"),
    ("ПараметрСеанса", "ПараметрыСеанса", "SessionParameter"),
    ("HTTPСервис", "HTTPСервисы", "HTTPService"),
    ("WebСервис", "WebСервисы", "WebService"),
    ("ВебСервис", "ВебСервисы", "WebService"),
    ("WSСсылка", "WSСсылки", "WSReference"),
    ("ПакетXDTO", "ПакетыXDTO", "XDTOPackage"),
    (
        "НумераторДокументов",
        "НумераторыДокументов",
        "DocumentNumerator",
    ),
    ("ХранилищеНастроек", "ХранилищаНастроек", "SettingsStorage"),
    ("ЭлементСтиля", "ЭлементыСтиля", "StyleItem"),
    ("Стиль", "Стили", "Style"),
    ("Язык", "Языки", "Language"),
    ("Бот", "Боты", "Bot"),
    ("Макет", "Макеты", "Template"),
    (
        "ВнешнийИсточникДанных",
        "ВнешниеИсточникиДанных",
        "ExternalDataSource",
    ),
    ("ВнешнийОтчет", "ВнешниеОтчеты", "ExternalReport"),
    ("ВнешнийОтчёт", "ВнешниеОтчёты", "ExternalReport"),
    (
        "ВнешняяОбработка",
        "ВнешниеОбработки",
        "ExternalDataProcessor",
    ),
];

/// Английское имя вида объекта в единственном числе по русскому или английскому, в любом
/// числе и регистре. Для имён, которые передали инструменту: в тексте кода и `bsl_sql`
/// то же слово может быть переменной, там — `canonical_meta_type`.
pub(crate) fn english_kind(kind: &str) -> Option<&'static str> {
    let key = kind.to_lowercase();
    crate::code_usages::canonical_meta_type(kind).or_else(|| {
        RU_KINDS
            .iter()
            .find(|(one, many, english)| {
                one.to_lowercase() == key
                    || many.to_lowercase() == key
                    || english.eq_ignore_ascii_case(kind)
            })
            .map(|(_, _, english)| *english)
    })
}

/// Литерал `bsl_sql` с русским видом: `ОбщийМодуль.X` → `CommonModule.X`, папка остаётся
/// папкой (`ОбщиеМодули.X` → `CommonModules.X`). `None` — замена не нужна. Виды с
/// менеджером переводит `normalize_sql_object_refs`.
///
/// `Роль.Записать` в запросе по коду бывает вызовом метода переменной, поэтому вне таблиц
/// с именами объектов (`objects_only`) меняется только имя, которое есть в конфигурации.
pub(crate) fn sql_object_ref(
    conn: &rusqlite::Connection,
    value: &str,
    objects_only: bool,
) -> Option<String> {
    let mut changed = false;
    let parts: Vec<&str> = value
        .split('.')
        .enumerate()
        .map(|(at, part)| {
            let translated = RU_KINDS.iter().find_map(|(one, many, english)| {
                if at % 2 == 1 {
                    None
                } else if *one == part {
                    Some(*english)
                } else if at == 0 && *many == part {
                    crate::index_extras::ALL_OBJECT_FOLDERS
                        .iter()
                        // Внешних объектов нет в составе конфигурации, поэтому нет и в перечне.
                        .chain(&[
                            ("ExternalReports", "ExternalReport"),
                            ("ExternalDataProcessors", "ExternalDataProcessor"),
                        ])
                        .find(|(_, kind)| kind == english)
                        .map(|(folder, _)| *folder)
                } else {
                    None
                }
            });
            changed |= translated.is_some();
            translated.unwrap_or(part)
        })
        .collect();
    (changed && parts.len() > 1 && (objects_only || resolve_object_name(conn, value).is_some()))
        .then(|| parts.join("."))
}

/// Имя с переведёнными видами: `Подсистема.А.Подсистема.Б` →
/// `Subsystem.А.Subsystem.Б`. После имени объекта видом считаются только вложенная
/// подсистема и макет: табличная часть `Задачи` — это имя. `None` — переводить нечего.
pub(crate) fn with_english_kinds(name: &str) -> Option<String> {
    let mut translated = false;
    let mut parts: Vec<&str> = name.split('.').collect();
    let last = parts.len() - 1;
    for (at, part) in parts.iter_mut().enumerate().step_by(2) {
        let english = english_kind(part)
            .filter(|kind| at < last && (at == 0 || matches!(*kind, "Subsystem" | "Template")));
        if let Some(english) = english.filter(|english| *english != *part) {
            *part = english;
            translated = true;
        }
    }
    translated.then(|| parts.join("."))
}

/// Объекты любого типа с точно таким именем, без учёта регистра. Макеты объектов
/// не в счёт: их имена (`ПФ_MXL_…`, `ОсновнаяСхема…`) повторяются у многих.
fn objects_named(conn: &rusqlite::Connection, short_name: &str) -> Vec<String> {
    if short_name.is_empty() {
        return Vec::new();
    }
    let like = format!(
        "%.{}",
        crate::index_extras::like_escape(&name_key(short_name))
    );
    conn.prepare(
        "SELECT full_name FROM metadata_objects \
         WHERE repo = 'default' AND full_name_key LIKE ?1 ESCAPE '\\' \
           AND meta_type <> 'Template' \
         ORDER BY full_name LIMIT 8",
    )
    .and_then(|mut stmt| {
        stmt.query_map([like], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()
    })
    .unwrap_or_default()
}

/// Ключ имени 1С, эквивалентный `lower(unicode_nfc(...))` в запросах к индексу.
pub(crate) fn name_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    name.nfc().collect::<String>().to_lowercase()
}

/// Имя объекта для запроса и признак «объект есть в перечне»: канон из
/// перечня, а если объекта там нет — как передали.
pub(crate) fn resolve_object(conn: &rusqlite::Connection, input: &str) -> (String, bool) {
    use unicode_normalization::UnicodeNormalization;
    match resolve_object_name(conn, input) {
        Some(name) => (name, true),
        None => (input.nfc().collect(), false),
    }
}

/// Имя объекта для запроса: канон из перечня, а если объекта там нет — как
/// передали. Обёртка над [`resolve_object`] для мест, где нужна строка,
/// а не признак «нашёлся ли объект».
///
/// `Report.X` и `DataProcessor.X`, которых в конфигурации нет, находят внешний отчёт или
/// обработку X: до 1.28.0 их формы и схемы хранились под именами объектов конфигурации.
pub(crate) fn canonical_object_name(conn: &rusqlite::Connection, input: &str) -> String {
    resolve_object_or_external(conn, input).0
}

/// [`resolve_object`], который находит внешний отчёт или обработку и по прежнему имени.
/// Из тёзок берётся самая полная, остальные называет [`note_namesakes`].
/// В поиске ссылок не нужен: код обращается к объекту конфигурации, и такие ссылки
/// хранятся под её именем.
pub(crate) fn resolve_object_or_external(
    conn: &rusqlite::Connection,
    input: &str,
) -> (String, bool) {
    let (name, found) = resolve_object(conn, input);
    if found {
        return (name, true);
    }
    let external = external_name(&name)
        .and_then(|external| resolve_object_name(conn, &external))
        .or_else(|| {
            let tail = name.find(".Template.").map_or("", |at| &name[at..]);
            external_namesakes(conn, &name)
                .iter()
                .find_map(|owner| resolve_object_name(conn, &format!("{owner}{tail}")))
        });
    match external {
        Some(external) => (external, true),
        None => (name, false),
    }
}

/// То же имя среди внешних отчётов и обработок. `None` — вид другой.
fn external_name(name: &str) -> Option<String> {
    let (kind, rest) = name.split_once('.')?;
    match crate::code_usages::canonical_meta_type(kind)? {
        "Report" | "ExternalReport" => Some(format!("ExternalReport.{rest}")),
        "DataProcessor" | "ExternalDataProcessor" => Some(format!("ExternalDataProcessor.{rest}")),
        _ => None,
    }
}

/// Внешние отчёты и обработки, которые делят это имя: у каждой в имени папка. Самая
/// полная (по числу форм и связей) идёт первой. Пусто, если имя указывает на один объект.
pub(crate) fn external_namesakes(conn: &rusqlite::Connection, name: &str) -> Vec<String> {
    let Some(external) = external_name(name) else {
        return Vec::new();
    };
    if resolve_object(conn, name).1 {
        return Vec::new();
    }
    let owner = external.split(".Template.").next().unwrap_or(&external);
    let kind = owner.split('.').next().unwrap_or_default();
    // Отрезок ключей `имя (…`: `)` — следующий знак после `(`.
    let key = name_key(owner);
    conn.prepare(
        "SELECT o.full_name FROM metadata_objects o \
         WHERE o.repo = 'default' AND o.full_name_key >= ?1 AND o.full_name_key < ?2 \
           AND o.meta_type = ?3 \
         ORDER BY (SELECT COUNT(*) FROM metadata_forms f WHERE f.repo = 'default' \
                     AND f.owner_full_name = ?3 || 's' || substr(o.full_name, length(?3) + 1)) DESC, \
                  (SELECT COUNT(*) FROM data_links l WHERE l.repo = 'default' \
                     AND l.from_object = o.full_name) DESC, \
                  o.full_name",
    )
    .and_then(|mut stmt| {
        stmt.query_map(
            rusqlite::params![format!("{key} ("), format!("{key} )"), kind],
            |r| r.get(0),
        )?
        .collect()
    })
    .unwrap_or_default()
}

/// Внешняя обработка или отчёт, чья форма описана в файле `path`.
pub(crate) fn external_form_owner(
    conn: &rusqlite::Connection,
    form_name: &str,
    path: &str,
) -> Option<String> {
    conn.prepare_cached(
        "SELECT owner_full_name FROM metadata_forms \
         WHERE repo = 'default' AND owner_full_name >= 'ExternalDataProcessors.' \
           AND owner_full_name < 'ExternalReports/' AND form_name = ?1 \
           AND EXISTS (SELECT 1 FROM json_each(source_paths_json) WHERE value = ?2) \
         LIMIT 1",
    )
    .and_then(|mut stmt| stmt.query_row([form_name, path], |r| r.get(0)))
    .ok()
}

/// Сказать в ответе, что имя носят несколько внешних обработок, и назвать точные имена.
pub(crate) fn note_namesakes(result: &mut Value, namesakes: &[String]) {
    if namesakes.is_empty() {
        return;
    }
    result["namesakes_total"] = json!(namesakes.len());
    result["namesakes"] = json!(namesakes.iter().take(10).collect::<Vec<_>>());
    result["namesakes_hint"] = json!(
        "Это имя носят несколько внешних обработок или отчётов. Первой отвечает самая полная. \
         Только одна из них — тот же вызов с точным именем из namesakes."
    );
}

/// Прежнее имя внешнего объекта в тексте SQL.
#[derive(Debug, PartialEq)]
pub(crate) enum FormerRef {
    /// То же значение с нынешним видом.
    One(String),
    /// Имя у нескольких: начало до папки, конец после неё и сами значения.
    Several {
        head: String,
        tail: String,
        names: Vec<String>,
    },
}

/// Разобрать значение из SQL: `Report.X`, `Reports.X`, имя макета, шаблон `LIKE` или ключ
/// графа вызовов (`form::Reports.X::Форма::Событие`). `None` — замена не нужна.
pub(crate) fn former_external_ref(conn: &rusqlite::Connection, value: &str) -> Option<FormerRef> {
    if let Some(body) = value.strip_prefix("form::") {
        // Раньше формы разных копий различал файл в конце ключа, теперь — имя обработки.
        if let Some((key, path)) = body.split_once("::source=") {
            let named = key.split_once("::").and_then(|(_, event)| {
                let form = event.split("::").next()?;
                let owner = external_form_owner(conn, form, path)?;
                Some(FormerRef::One(format!("form::{owner}::{event}")))
            });
            let any = if path.ends_with('%') { "%" } else { "" };
            return named.or_else(|| former_external_ref(conn, &format!("form::{key}{any}")));
        }
        return former_external_ref(conn, body).map(|found| match found {
            FormerRef::One(name) => FormerRef::One(format!("form::{name}")),
            FormerRef::Several { head, tail, names } => FormerRef::Several {
                head: format!("form::{head}"),
                tail,
                names: names.iter().map(|name| format!("form::{name}")).collect(),
            },
        });
    }
    let (folder, rest) = value.split_once('.')?;
    let kind = match folder {
        "Report" | "Reports" => "Report",
        "DataProcessor" | "DataProcessors" => "DataProcessor",
        _ => return None,
    };
    let name = rest
        .split(['.', '%', '*', ':'])
        .next()
        .filter(|s| !s.is_empty())?;
    let plain = format!("{kind}.{name}");
    if resolve_object_name(conn, &plain).is_some() {
        return None;
    }
    if resolve_object_name(conn, &format!("External{plain}")).is_some() {
        return Some(FormerRef::One(format!("External{value}")));
    }
    let owners = external_namesakes(conn, &plain);
    if owners.is_empty() {
        return None;
    }
    let tail = &rest[name.len()..];
    let names = owners.iter().filter_map(|owner| owner.split_once('.'));
    Some(FormerRef::Several {
        head: format!("External{folder}.{name}"),
        tail: tail.to_string(),
        names: names
            .map(|(_, name)| format!("External{folder}.{name}{tail}"))
            .collect(),
    })
}

/// Объекта нет в перечне, а `Configuration.xml` прочитан не до конца: отсутствие
/// объекта в ответе тогда ничего не доказывает.
pub(crate) fn note_unread_listing(conn: &rusqlite::Connection, value: &mut Value) {
    use crate::index_extras::{parse_issues, parse_issues_json, ISSUE_CONFIGURATION};
    let broken = parse_issues(conn, ISSUE_CONFIGURATION, None);
    if broken.is_empty() {
        return;
    }
    value["parse_incomplete"] = parse_issues_json(&broken, None);
    let text = "Состав конфигурации прочитан не до конца (см. parse_incomplete): объект может \
                быть в выгрузке, хотя в индексе его нет. Исправьте файл; после переиндексации \
                признак снимется.";
    let hint = match value["hint"].as_str() {
        Some(previous) => format!("{text} {previous}"),
        None => text.to_owned(),
    };
    value["hint"] = json!(hint);
}

/// Похожие имена из перечня для объекта, которого в нём нет: сначала то же имя
/// с другим типом, затем тот же тип и начало имени, затем подстрока имени без оглядки на тип. Не больше
/// восьми. Ловит опечатки в середине слова, напр.
/// 'Document.РеализацияТоваровИУслуг' → 'РеализацияТоваровУслуг'
/// (префикс 'Реализ' совпадает). Слабое место #5 прогона УТ-11.
pub(crate) fn similar_object_names(conn: &rusqlite::Connection, full_name: &str) -> Vec<String> {
    let (mtype, short) = match full_name.split_once('.') {
        Some((t, n)) => (
            Some(english_kind(t).unwrap_or(t).to_string()),
            n.to_string(),
        ),
        None => (None, full_name.to_string()),
    };
    // Сравнение по образцу идёт по ключу `full_name_key` (нижний регистр):
    // SQLite кириллицу не сворачивает, и на различии ТОЛЬКО в регистре
    // прежний подбор по `name LIKE` не давал ни одной подсказки — при том
    // что объект отличается одной буквой.
    let prefix: String = short.chars().take(6).collect::<String>().to_lowercase();
    // Имя сравнивается буквально: `_` в LIKE — «любой символ», и чужие имена
    // занимали бы места среди восьми подсказок.
    let like_prefix = format!("%.{}%", crate::index_extras::like_escape(&prefix));
    let mut suggestions: Vec<String> = objects_named(conn, &short);
    // 1) тот же meta_type + префикс имени
    if let Some(ref t) = mtype {
        if let Ok(mut s) = conn.prepare(
            "SELECT full_name FROM metadata_objects \
             WHERE repo = 'default' AND meta_type = ?1 AND full_name_key LIKE ?2 ESCAPE '\\' \
             ORDER BY name LIMIT 8",
        ) {
            if let Ok(rows) =
                s.query_map(rusqlite::params![t, like_prefix], |r| r.get::<_, String>(0))
            {
                for name in rows.flatten() {
                    if !suggestions.contains(&name) {
                        suggestions.push(name);
                    }
                }
            }
        }
    }
    // 2) добор по подстроке имени без учёта meta_type
    if suggestions.len() < 8 {
        let sub: String = short.chars().take(8).collect::<String>().to_lowercase();
        let like_sub = format!("%{}%", crate::index_extras::like_escape(&sub));
        if let Ok(mut s) = conn.prepare(
            "SELECT full_name FROM metadata_objects \
             WHERE repo = 'default' AND full_name_key LIKE ?1 ESCAPE '\\' \
             ORDER BY name LIMIT 8",
        ) {
            if let Ok(rows) = s.query_map(rusqlite::params![like_sub], |r| r.get::<_, String>(0)) {
                for fqn in rows.flatten() {
                    if !suggestions.contains(&fqn) {
                        suggestions.push(fqn);
                    }
                }
            }
        }
    }
    suggestions.truncate(8);
    suggestions
}

/// Сообщить в ответе инструмента связей, есть ли объект в перечне метаданных.
///
/// `found` — тот же признак, что у `get_object_profile`: строка объекта в
/// `metadata_objects`. Когда объекта в перечне нет и ответ пуст, ноль ничего не
/// говорит о связях — скорее всего, имя написано иначе: рядом кладутся похожие
/// имена, а вызывающий получает текст подсказки. Непустой ответ без записи в
/// перечне подсказкой не сопровождается: так адресуются подчинённые объекты
/// (`Catalog.X.Command.Y` в правах ролей) и обобщённые узлы связей
/// (`*DefinedType.X`).
pub(crate) fn mark_object_found(
    conn: &rusqlite::Connection,
    result: &mut Value,
    object: &str,
    found: bool,
    empty: bool,
) -> Option<String> {
    result["found"] = json!(found);
    if found || !empty {
        return None;
    }
    let similar = similar_object_names(conn, object);
    let advice = if similar.is_empty() {
        "Похожих имён в перечне нет."
    } else {
        "Похожие имена — в did_you_mean."
    };
    result["did_you_mean"] = json!(similar);
    if !object.contains('.') {
        if let Some(first) = objects_named(conn, object).first() {
            return Some(format!(
                "Имя '{object}' указано без типа, а таких объектов несколько: они первые в \
                 did_you_mean. Повторите запрос с типом, например '{first}'."
            ));
        }
    }
    Some(format!(
        "Объекта '{object}' нет в перечне метаданных индекса, поэтому пустой ответ \
         не означает, что связей нет: проверьте тип и имя. Формат — '<Тип>.<Имя>', \
         например 'Document.X' ('Документ.X' и 'Documents.X' приводятся к нему). {advice}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// Имя объекта под чужим ключом переносится в объявленный параметр, а
    /// объявленный главнее любых других строк (#210).
    #[test]
    fn object_name_is_taken_from_the_declared_key_first() {
        use code_index_core::extension::IndexTool;
        let adopt = |tool: &dyn IndexTool, args: Value| {
            let mut args = args.as_object().unwrap().clone();
            tool.adopt_object_name(&mut args);
            Value::Object(args)
        };
        for unchanged in [
            json!({"object": "Document.A", "comment": "движения", "include_manager_module": "true"}),
            // Собственный параметр инструмента и общий модификатор — не имя.
            json!({"include_manager_module": "true", "language": "bsl"}),
            // Неверный тип не заменяется чужим значением: о нём скажет проверка.
            json!({"object": ["Document.A"], "name": "Document.B"}),
        ] {
            assert_eq!(adopt(&PostingMapTool, unchanged.clone()), unchanged);
        }
        for given in [
            json!({"document": "Document.A"}),
            json!({"object": "", "name": "Document.A"}),
        ] {
            assert_eq!(
                adopt(&PostingMapTool, given),
                json!({"object": "Document.A"})
            );
        }
        // Набор объектов: лишняя строка именем не становится.
        let set = json!({"name_like": "Заказ", "comment": "x"});
        assert_eq!(adopt(&GetObjectStructureTool, set.clone()), set);
        // Имя схемы необязательно, годятся только известные синонимы.
        let list = json!({"comment": "x"});
        assert_eq!(adopt(&GetDcsSchemaTool, list.clone()), list);
        assert_eq!(
            adopt(&GetDcsSchemaTool, json!({"template": "Report.A"})),
            json!({"full_name": "Report.A"})
        );
    }

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        let rows = [
            ("Catalog.НастройкиЭДО", "Catalog", "НастройкиЭДО"),
            ("Document.СообщениеЭДО", "Document", "СообщениеЭДО"),
            (
                "InformationRegister.АбонентыЭДО",
                "InformationRegister",
                "АбонентыЭДО",
            ),
            ("Catalog.Контрагенты", "Catalog", "Контрагенты"),
        ];
        for (fqn, mt, nm) in rows {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', ?, ?, ?)",
                rusqlite::params![fqn, mt, nm],
            )
            .unwrap();
        }
        // Как при индексации: ключи имён догоняются после вставок.
        crate::schema::backfill_metadata_object_keys(&conn).unwrap();
        conn
    }

    #[test]
    fn similar_names_treat_underscore_literally() {
        // `_` в LIKE совпадает с любым символом: восемь чужих имён, стоящих раньше
        // по алфавиту, занимали все места, и нужного имени в подсказке не было.
        let conn = mem_db();
        let foreign = (0..8).map(|n| format!("АБ{n}Заказ"));
        for name in foreign.chain(["АБ_Заказы".to_string()]) {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', 'Document.' || ?1, 'Document', ?1)",
                [name],
            )
            .unwrap();
        }
        crate::schema::backfill_metadata_object_keys(&conn).unwrap();
        // Тот же тип: начало имени. Другой тип: подстрока имени.
        for typo in ["Document.АБ_Заказ", "Catalog.АБ_Заказ"] {
            assert_eq!(
                similar_object_names(&conn, typo),
                vec!["Document.АБ_Заказы".to_string()],
                "{typo}"
            );
        }
    }

    #[test]
    fn resolve_object_name_exact_and_case_insensitive() {
        let conn = mem_db();
        // Точное имя — возвращается как есть.
        assert_eq!(
            resolve_object_name(&conn, "Catalog.Контрагенты").as_deref(),
            Some("Catalog.Контрагенты")
        );
        // Иной регистр кириллицы — канон из перечня. Прежде такой запрос
        // молча не находил объект, и инструменты отвечали пустотой.
        assert_eq!(
            resolve_object_name(&conn, "Catalog.контрагенты").as_deref(),
            Some("Catalog.Контрагенты")
        );
        assert_eq!(
            resolve_object_name(&conn, "catalog.КОНТРАГЕНТЫ").as_deref(),
            Some("Catalog.Контрагенты")
        );
    }

    #[test]
    fn resolve_object_name_unknown_stays_none() {
        let conn = mem_db();
        assert!(resolve_object_name(&conn, "Catalog.НетТакого").is_none());
        assert!(resolve_object_name(&conn, "").is_none());
        // Узлы, которых нет в перечне (обобщённые *-типы), остаются рабочими:
        // вызывающий получает исходную строку, а не пустоту.
        assert_eq!(
            canonical_object_name(&conn, "*DefinedType.ЛюбаяСумма"),
            "*DefinedType.ЛюбаяСумма"
        );
    }

    /// Русское имя вида работает у всех объектов, а не только у тех, к которым
    /// обращаются через менеджер (`Документ`, `Справочник`).
    #[test]
    fn resolve_object_name_accepts_russian_kinds() {
        let conn = mem_db();
        for name in [
            "CommonModule.Общий",
            "Role.Полная",
            "DefinedType.Сумма",
            "CommonModule.Роль",
            "Subsystem.Продажи",
            "Subsystem.Продажи.Subsystem.Опт",
            "Report.Остатки.Template.Схема",
        ] {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', ?1, ?2, ?1)",
                rusqlite::params![name, name.split('.').next()],
            )
            .unwrap();
        }
        crate::schema::backfill_metadata_object_keys(&conn).unwrap();
        for (given, expected) in [
            ("ОбщийМодуль.Общий", Some("CommonModule.Общий")),
            ("общиемодули.ОБЩИЙ", Some("CommonModule.Общий")),
            ("Роль.Полная", Some("Role.Полная")),
            ("ОпределяемыйТип.Сумма", Some("DefinedType.Сумма")),
            // Имя объекта, похожее на вид, не переводится.
            ("ОбщийМодуль.Роль", Some("CommonModule.Роль")),
            ("Подсистема.Продажи", Some("Subsystem.Продажи")),
            (
                "Подсистема.Продажи.Подсистема.Опт",
                Some("Subsystem.Продажи.Subsystem.Опт"),
            ),
            (
                "Отчет.Остатки.Макет.Схема",
                Some("Report.Остатки.Template.Схема"),
            ),
            ("ОбщийМодуль.НетТакого", None),
            ("Выдумка.Общий", None),
        ] {
            assert_eq!(
                resolve_object_name(&conn, given).as_deref(),
                expected,
                "{given}"
            );
        }
        // В тексте запроса `bsl_sql` те же слова остаются как есть: там это может
        // быть вызов метода переменной.
        let sql = "SELECT 1 FROM calls WHERE callee = 'Роль.Записать'";
        assert_eq!(crate::code_usages::normalize_sql_object_refs(sql).0, sql);
        // Переводится имя, которое есть в конфигурации, а в таблицах с именами
        // объектов — любое, в том числе образец.
        for (given, objects_only, expected) in [
            ("Роль.Записать", false, None),
            ("Роль.Полная", false, Some("Role.Полная")),
            ("ОбщийМодуль.%", false, None),
            ("ОбщийМодуль.%", true, Some("CommonModule.%")),
            ("ОбщиеМодули.Общий", true, Some("CommonModules.Общий")),
            ("ОбщиеМодули.Общий", false, Some("CommonModules.Общий")),
            (
                "Report.Остатки.Макет.Схема",
                true,
                Some("Report.Остатки.Template.Схема"),
            ),
            (
                "Подсистема.Продажи.Подсистема.Опт",
                false,
                Some("Subsystem.Продажи.Subsystem.Опт"),
            ),
            ("CommonModules.Роль", true, None),
            (
                "ВнешнийОтчет.Свод (a.b/x)",
                true,
                Some("ExternalReport.Свод (a.b/x)"),
            ),
            ("ВнешниеОбработки.%", true, Some("ExternalDataProcessors.%")),
            ("Роль", true, None),
        ] {
            assert_eq!(
                sql_object_ref(&conn, given, objects_only).as_deref(),
                expected,
                "{given}"
            );
        }
    }

    /// У каждого вида объекта, который попадает в индекс, есть русское имя, и отбор по
    /// виду понимает его в обоих числах.
    #[test]
    fn every_indexed_kind_has_a_russian_name() {
        for (folder, kind) in crate::index_extras::ALL_OBJECT_FOLDERS {
            assert_eq!(english_kind(folder), Some(*kind), "{folder}");
            assert_eq!(english_kind(&kind.to_lowercase()), Some(*kind), "{kind}");
        }
        for (one, many, english) in RU_KINDS {
            assert_eq!(english_kind(one), Some(*english), "{one}");
            assert_eq!(english_kind(&many.to_uppercase()), Some(*english), "{many}");
        }
        let without_manager: Vec<&str> = crate::index_extras::ALL_OBJECT_FOLDERS
            .iter()
            .map(|(_, kind)| *kind)
            .filter(|kind| {
                !RU_KINDS.iter().any(|(_, _, english)| english == kind)
                    && !crate::code_usages::has_manager_forms(kind)
            })
            .collect();
        assert!(without_manager.is_empty(), "{without_manager:?}");
    }

    /// Внешний отчёт отвечает и по имени объекта конфигурации, под которым его формы и
    /// схемы хранились до 1.28.0. Объект конфигурации главнее, тёзки не подставляются.
    #[test]
    fn external_object_answers_to_its_former_name() {
        let conn = mem_db();
        for (kind, name) in [
            ("ExternalReport", "Влажность"),
            ("Template", "Влажность.Template.Схема"),
            ("ExternalReport", "Полив"),
            ("Report", "Полив"),
            ("ExternalDataProcessor", "Чистка (epf/1)"),
            ("ExternalDataProcessor", "Чистка (epf/2)"),
            ("ExternalDataProcessor", "ЧисткаСклада (epf/3)"),
            ("Template", "Чистка (epf/1).Template.Т"),
        ] {
            let prefix = match kind {
                "Template" if name.starts_with("Чистка") => "ExternalDataProcessor",
                "Template" => "ExternalReport",
                kind => kind,
            };
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', ?1, ?2, ?3)",
                rusqlite::params![format!("{prefix}.{name}"), kind, name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, source_paths_json) \
             VALUES ('default', 'ExternalDataProcessors.Чистка (epf/2)', 'Ф', '[\"epf/2.xml\"]')",
            [],
        )
        .unwrap();
        crate::schema::backfill_metadata_object_keys(&conn).unwrap();
        for (given, expected) in [
            ("Report.Влажность", "ExternalReport.Влажность"),
            ("Reports.влажность", "ExternalReport.Влажность"),
            (
                "Report.Влажность.Template.Схема",
                "ExternalReport.Влажность.Template.Схема",
            ),
            ("Report.Полив", "Report.Полив"),
            ("DataProcessor.Влажность", "DataProcessor.Влажность"),
            // У второй есть форма, поэтому она полнее.
            (
                "DataProcessor.Чистка",
                "ExternalDataProcessor.Чистка (epf/2)",
            ),
            (
                "DataProcessor.Чистка.Template.Т",
                "ExternalDataProcessor.Чистка (epf/1).Template.Т",
            ),
            ("Catalog.Влажность", "Catalog.Влажность"),
        ] {
            assert_eq!(canonical_object_name(&conn, given), expected, "{given}");
        }
        let both = [
            "ExternalDataProcessor.Чистка (epf/2)",
            "ExternalDataProcessor.Чистка (epf/1)",
        ];
        for given in ["DataProcessor.Чистка", "ExternalDataProcessor.чистка"] {
            assert_eq!(external_namesakes(&conn, given), both, "{given}");
        }
        assert!(external_namesakes(&conn, "Catalog.Чистка").is_empty());
        for (given, expected) in [
            ("Report.Влажность", Some("ExternalReport.Влажность")),
            ("Reports.Влажность", Some("ExternalReports.Влажность")),
            (
                "Report.Влажность.Template.%",
                Some("ExternalReport.Влажность.Template.%"),
            ),
            (
                "form::Reports.Влажность::Ф::Соб",
                Some("form::ExternalReports.Влажность::Ф::Соб"),
            ),
            (
                "form::DataProcessors.Чистка::Ф::Соб::source=epf/2.xml",
                Some("form::ExternalDataProcessors.Чистка (epf/2)::Ф::Соб"),
            ),
            (
                "form::Reports.Влажность::%::source=%",
                Some("form::ExternalReports.Влажность::%%"),
            ),
            ("Reports.Влаж%", None),
            ("Reports.%", None),
            ("Report.Полив", None),
            ("Catalog.Влажность", None),
        ] {
            let found = former_external_ref(&conn, given);
            assert_eq!(found, expected.map(|s| FormerRef::One(s.into())), "{given}");
        }
        let several = former_external_ref(&conn, "DataProcessors.Чистка.%");
        let expected = FormerRef::Several {
            head: "ExternalDataProcessors.Чистка".into(),
            tail: ".%".into(),
            names: vec![
                "ExternalDataProcessors.Чистка (epf/2).%".into(),
                "ExternalDataProcessors.Чистка (epf/1).%".into(),
            ],
        };
        assert_eq!(several, Some(expected));
    }

    #[test]
    fn dump_folder_survives_the_trip_through_singular_type() {
        // Формы и модули хранятся под папкой выгрузки (`FilterCriteria.X`).
        // Имя в таком виде на входе приводится к типу (`FilterCriterion.X`), а
        // для запроса к формам — обратно к папке, и это две разные таблицы:
        // разойдись они, владелец, названный как в индексе, перестал бы находиться.
        for (folder, meta_type) in crate::index_extras::ALL_OBJECT_FOLDERS {
            assert_eq!(
                crate::code_usages::canonical_meta_type(folder),
                Some(*meta_type),
                "{folder}"
            );
            assert_eq!(
                meta_type_to_folder(meta_type).as_deref(),
                Some(*folder),
                "{meta_type}"
            );
        }
    }

    #[test]
    fn expand_filters_by_name_substring() {
        let conn = mem_db();
        let (names, truncated) = expand_object_criterion(&conn, "ЭДО", None, 50).unwrap();
        assert_eq!(names.len(), 3);
        assert!(!truncated);
        assert!(names.iter().all(|n| n.contains("ЭДО")));
        assert!(!names.contains(&"Catalog.Контрагенты".to_string()));
    }

    #[test]
    fn expand_filters_by_meta_type() {
        let conn = mem_db();
        let (names, _) = expand_object_criterion(&conn, "ЭДО", Some("Catalog"), 50).unwrap();
        assert_eq!(names, vec!["Catalog.НастройкиЭДО".to_string()]);
    }

    #[test]
    fn expand_meta_type_accepts_russian_singular() {
        let conn = mem_db();
        // RU singular «Документ» канонизируется в Document.
        let (names, _) = expand_object_criterion(&conn, "ЭДО", Some("Документ"), 50).unwrap();
        assert_eq!(names, vec!["Document.СообщениеЭДО".to_string()]);
    }

    #[test]
    fn expand_cap_sets_truncated() {
        let conn = mem_db();
        // cap=2 при 3 совпадениях → ровно 2 имени + truncated.
        let (names, truncated) = expand_object_criterion(&conn, "ЭДО", None, 2).unwrap();
        assert_eq!(names.len(), 2);
        assert!(truncated);
    }

    #[test]
    fn expand_empty_when_no_match() {
        let conn = mem_db();
        let (names, truncated) =
            expand_object_criterion(&conn, "НесуществующаяТема", None, 50).unwrap();
        assert!(names.is_empty());
        assert!(!truncated);
    }

    // ── #123: подписи синонима по языкам ─────────────────────────────────

    /// Объекты с основным синонимом и подписями по языкам. Только `synonyms_json`
    /// несёт английский текст: основной синоним — ru.
    fn mem_db_with_labels() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        let rows = [
            (
                "CommonModule.ПодключаемоеОборудованиеРМКПовтИсп",
                "CommonModule",
                "ПодключаемоеОборудованиеРМКПовтИсп",
                Some("Подключаемое оборудование РМК"),
                Some(r#"{"en":"TM peripherals","ru":"Подключаемое оборудование РМК"}"#),
            ),
            (
                "Catalog.Периферия",
                "Catalog",
                "Периферия",
                Some("Peripherals"),
                // en совпадает с основным синонимом — дубля метки быть не должно.
                Some(r#"{"en":"Peripherals","ru":"Peripherals"}"#),
            ),
            (
                "Catalog.Мультиязычный",
                "Catalog",
                "Мультиязычный",
                Some("Многоязычный"),
                Some(r#"{"de":"Peripherie peripherals","en":"Peripherals","ru":"Многоязычный"}"#),
            ),
            (
                "Catalog.ПериферийныеУстройства",
                "Catalog",
                "ПериферийныеУстройства",
                Some("Периферийные устройства"),
                None,
            ),
            ("Catalog.БезПодписей", "Catalog", "БезПодписей", None, None),
        ];
        for (fqn, mt, nm, syn, labels) in rows {
            conn.execute(
                "INSERT INTO metadata_objects \
                 (repo, full_name, meta_type, name, synonym, synonyms_json) \
                 VALUES ('default', ?, ?, ?, ?, ?)",
                rusqlite::params![fqn, mt, nm, syn, labels],
            )
            .unwrap();
        }
        conn
    }

    /// Предел размера срезал список — продолжение начинается со срезанной строки.
    #[test]
    fn size_cap_moves_the_next_page_back() {
        let row = |i: usize| json!([format!("Документ{i:04}")]);
        for (page, start) in [
            (Value::Null, 0),
            (
                json!({"offset": 0, "shown": 400, "has_more": true, "next_offset": 400}),
                0,
            ),
            (json!({"offset": 400, "shown": 400, "has_more": false}), 400),
        ] {
            let mut result = json!({"rows": (start..start + 400).map(row).collect::<Vec<_>>()});
            if !page.is_null() {
                result["page"] = page;
            }
            let (whole, cut) = cap_page("bsl_sql", result.clone(), 1_000_000);
            assert!(!cut && whole == result);
            let (part, cut) = cap_page("bsl_sql", result, 3_000);
            let shown = part["rows"].as_array().unwrap().len();
            assert!(cut && shown < 400);
            assert_eq!(part["page"]["shown"], shown);
            assert_eq!(part["page"]["has_more"], true);
            assert_eq!(part["page"]["next_offset"], start + shown);
        }
        // Стороны с общим смещением режутся поровну.
        let names = |n: usize| {
            (0..n)
                .map(|i| format!("Document.Д{i:03}"))
                .collect::<Vec<_>>()
        };
        let both = json!({"writers": names(300), "writes_to": names(40)});
        let (part, _) = cap_page("get_register_writers", both, 2_000);
        let count = |key: &str| part[key].as_array().unwrap().len();
        assert!(count("writes_to") == count("writers").min(40));
        assert_eq!(part["page"]["next_offset"], count("writers"));
        assert!(part.to_string().len() <= 2_200);
        // Направления листаются каждое своим вызовом.
        let links = json!({"in": names(200), "out": names(200)});
        let (part, _) = cap_page("get_data_links", links, 2_000);
        assert_eq!(part["page"]["pin"]["direction"], "in");
        assert_eq!(part["page"]["also"]["pin"]["direction"], "out");
        assert_eq!(
            part["page"]["also"]["next_offset"],
            part["out"].as_array().unwrap().len()
        );
    }

    fn matched(conn: &Connection, like: &str, cap: usize) -> (Vec<(String, Vec<String>)>, bool) {
        let (rows, truncated) = expand_object_criterion_matched(conn, like, None, 0, cap).unwrap();
        (
            rows.into_iter().map(|(f, by)| (f, by.tokens())).collect(),
            truncated,
        )
    }

    #[test]
    fn name_like_matches_translation_only_with_language() {
        let conn = mem_db_with_labels();
        let (rows, truncated) = matched(&conn, "TM peripherals", 50);
        assert!(!truncated);
        assert_eq!(
            rows,
            vec![(
                "CommonModule.ПодключаемоеОборудованиеРМКПовтИсп".to_string(),
                vec!["synonym:en".to_string()]
            )]
        );
    }

    #[test]
    fn name_like_languages_without_duplicates() {
        let conn = mem_db_with_labels();
        let (rows, _) = matched(&conn, "peripheral", 50);
        let got: std::collections::BTreeMap<String, Vec<String>> = rows.into_iter().collect();
        let tokens = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Подпись, равная основному синониму, даёт только `synonym`.
        assert_eq!(got["Catalog.Периферия"], tokens(&["synonym"]));
        // Несколько языков: по одной метке на язык, в порядке кода языка.
        assert_eq!(
            got["Catalog.Мультиязычный"],
            tokens(&["synonym:de", "synonym:en"])
        );
        assert_eq!(
            got["CommonModule.ПодключаемоеОборудованиеРМКПовтИсп"],
            tokens(&["synonym:en"])
        );
        assert_eq!(got.len(), 3, "{got:?}");
        // Совпадение по имени и основному синониму работает как раньше.
        let (rows, _) = matched(&conn, "периферийн", 50);
        assert_eq!(
            rows,
            vec![(
                "Catalog.ПериферийныеУстройства".to_string(),
                tokens(&["name", "synonym"])
            )]
        );
    }

    #[test]
    fn name_like_translation_hits_count_toward_cap() {
        let conn = mem_db_with_labels();
        // Три объекта совпадают по «peripheral», из них два — только по переводу.
        let (rows, truncated) = matched(&conn, "peripheral", 2);
        assert_eq!(rows.len(), 2);
        assert!(truncated, "совпадение по переводу учитывается в потолке");
        let (rows, truncated) = matched(&conn, "peripheral", 3);
        assert_eq!(rows.len(), 3);
        assert!(!truncated);
    }

    #[test]
    fn name_like_works_on_index_without_synonyms_json() {
        // Индекс версии до #123: колонки нет, сервер чтения схему не меняет.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata_objects (
                id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL,
                full_name TEXT NOT NULL, meta_type TEXT NOT NULL, name TEXT NOT NULL,
                synonym TEXT, attributes_json TEXT);
             INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym)
             VALUES ('default', 'Catalog.Периферия', 'Catalog', 'Периферия', 'Peripherals'),
                    ('default', 'Catalog.Склады', 'Catalog', 'Склады', 'Места хранения');",
        )
        .unwrap();
        let (rows, truncated) = matched(&conn, "peripheral", 50);
        assert!(!truncated);
        assert_eq!(
            rows,
            vec![("Catalog.Периферия".to_string(), vec!["synonym".to_string()])]
        );
        let (rows, _) = matched(&conn, "склад", 50);
        assert_eq!(
            rows,
            vec![("Catalog.Склады".to_string(), vec!["name".to_string()])]
        );
    }

    #[test]
    fn name_like_ignores_broken_synonyms_json() {
        let conn = mem_db_with_labels();
        conn.execute(
            "UPDATE metadata_objects SET synonyms_json = 'не json' \
             WHERE full_name = 'CommonModule.ПодключаемоеОборудованиеРМКПовтИсп'",
            [],
        )
        .unwrap();
        let (rows, _) = matched(&conn, "TM peripherals", 50);
        assert!(rows.is_empty());
        let (rows, _) = matched(&conn, "оборудование РМК", 50);
        assert_eq!(rows.len(), 1);
    }
}
