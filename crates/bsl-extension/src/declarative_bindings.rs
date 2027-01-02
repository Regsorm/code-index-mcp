//! Декларативные привязки процедуры, которых нет и не может быть в графе
//! вызовов кода.
//!
//! Три вида:
//!
//! * **форма** — `DeclarativeCallers` уже отвечает по формам (см.
//!   [`crate::form_bindings`]): процедура объявлена в модуле формы, а зовёт её
//!   платформа по записи в описании формы;
//! * **подписка на событие** — процедура общего модуля вызывается платформой
//!   при записи объектов-источников; в коде вызова нет;
//! * **перехват расширением** — процедура расширения подменяет или дополняет
//!   процедуру основной конфигурации.
//!
//! Обработчики, имя которых код передал платформе, ищет [`crate::callback_bindings`].
//!
//! До этого модуля `get_callers` знал только первый вид: по обработчику
//! подписки инструмент отвечал «вызывающих нет», и это читалось как «процедура
//! нигде не используется». Ответ по подписке точнее, чем по форме: сама строка
//! подписки называет и модуль, и процедуру, поэтому неоднозначности по имени
//! здесь не возникает.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use code_index_core::storage::Storage;

use crate::index_extras::REPO_DEFAULT;

/// Сколько записей отдаём по одному виду привязки. Больше — уже не ответ, а
/// свалка: на одно событие подписок бывает несколько.
const MAX_PER_KIND: usize = 5;

/// Все декларативные привязки процедуры `function_name`: формы, подписки,
/// перехваты расширений. Готовые записи для ответа `get_callers`.
pub fn declarative_bindings(storage: &Storage, function_name: &str) -> Vec<Value> {
    bindings_where(storage, function_name, None)
}

/// Те же привязки; `accept` — отбор по файлу привязки. Он действует до ограничения
/// [`MAX_PER_KIND`]: после него запрос по одному модулю терял всё, что не попало в первые.
pub fn bindings_where(
    storage: &Storage,
    function_name: &str,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    if function_name.is_empty() {
        return Vec::new();
    }
    let conn = storage.conn();
    let mut out = crate::form_bindings::form_bindings_where(storage, function_name, accept);
    out.extend(subscription_bindings(conn, function_name, None, accept));
    out.extend(override_bindings(conn, function_name, accept));
    out.extend(convention_bindings(conn, function_name, accept));
    out
}

/// Оставить первые [`MAX_PER_KIND`] записей, а об остальных сказать строкой с их числом.
/// `total` — сколько их всего; сами записи после первых можно не собирать.
fn cap_kind(mut rows: Vec<Value>, total: usize, kind: &str, what: &str, hint: &str) -> Vec<Value> {
    if total > MAX_PER_KIND {
        rows.truncate(MAX_PER_KIND);
        rows.push(json!({
            "kind": kind,
            "caller": format!("{what} больше: показаны первые {MAX_PER_KIND} из {total}"),
            "total": total,
            "hint": hint,
        }));
    }
    rows
}

const ONE_MODULE_HINT: &str = "Нужный модуль — тот же вызов с path_glob на его файл.";

/// Те же привязки, но только у процедуры, объявленной в файле `path`: по дереву
/// вызовов вверх идут от конкретного определения, а не от имени (#151).
pub fn bindings_of_definition(storage: &Storage, function_name: &str, path: &str) -> Vec<Value> {
    let conn = storage.conn();
    let mut out = crate::form_bindings::form_bindings_of_module(storage, function_name, path);
    out.extend(subscription_bindings(conn, function_name, Some(path), None));
    // Сама процедура — перехватчик, либо её перехватывает расширение.
    let own = storage
        .get_file_id_by_path(path)
        .ok()
        .flatten()
        .and_then(|file| storage.functions_in_file(file, function_name).ok());
    for id in own.into_iter().flatten() {
        let target = conn.query_row(
            "SELECT override_target FROM functions WHERE id = ?1 AND override_type IS NOT NULL",
            [id],
            |r| r.get::<_, Option<String>>(0),
        );
        if let Ok(target) = target {
            out.push(json!({
                "caller": override_label(target.as_deref()),
                "kind": "extension_override",
                "callee": function_name,
                "path": path,
            }));
        }
    }
    out.extend(
        function_overrides(storage, function_name, path)
            .iter()
            .map(|o| {
                let (name, kind) = (o["name"].as_str(), o["override_type"].as_str());
                json!({
                    "caller": override_target_label(name.unwrap_or_default(), kind),
                    "kind": "extension_override_target",
                    "callee": function_name,
                    "path": o["path"],
                })
            }),
    );
    if let Some(desc) = crate::platform_conventions::convention(path, function_name) {
        out.push(convention_binding(function_name, path, desc));
    }
    out
}

/// Написания имени процедуры в модулях — массивом JSON для `json_each`. Встроенный
/// язык регистр не различает: имя в запросе и в объявлении бывает разным.
pub(crate) fn spellings_json(conn: &Connection, function_name: &str) -> String {
    let names = code_index_core::storage::bsl_spellings(conn, "function", function_name);
    json!(names.unwrap_or_default()).to_string()
}

fn convention_binding(function_name: &str, path: &str, desc: &str) -> Value {
    json!({
        "caller": format!("Платформа вызывает по соглашению: {desc}"),
        "kind": "platform_convention",
        "callee": function_name,
        "path": path,
        "note": "Вызова в коде нет и быть не может — привязка держится на имени процедуры и виде модуля.",
    })
}

fn override_label(target: Option<&str>) -> String {
    format!(
        "Перехват расширением: платформа зовёт базовую процедуру «{}», исполняется эта",
        target.unwrap_or_default()
    )
}

fn override_target_label(ext_proc: &str, otype: Option<&str>) -> String {
    format!(
        "Процедура перехвачена расширением: «{ext_proc}» ({})",
        otype.unwrap_or("вид не указан")
    )
}

/// Обработчики, которые платформа зовёт по соглашению об имени, — их привязки
/// не записаны нигде: ни в описании формы, ни в подписке.
///
/// Главный случай — `ОбработкаПроведения` документа: `get_callers` по ней
/// отвечал «вызывающих нет», хотя зовёт её платформа при каждом проведении.
/// Описание берётся из [`crate::platform_conventions`], вид модуля — из пути
/// файла: одно и то же имя в модуле объекта и в общем модуле значит разное.
fn convention_bindings(
    conn: &Connection,
    function_name: &str,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    let names = spellings_json(conn, function_name);
    let sql = "SELECT fl.path FROM functions fn JOIN files fl ON fl.id = fn.file_id \
               WHERE fn.name IN (SELECT value FROM json_each(?1)) ORDER BY fl.path";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![names], |r| r.get::<_, String>(0)) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = Vec::new();
    let mut total = 0usize;
    for path in rows
        .flatten()
        .filter(|path| accept.is_none_or(|accept| accept(path)))
    {
        if let Some(desc) = crate::platform_conventions::convention(&path, function_name) {
            total += 1;
            if out.len() < MAX_PER_KIND {
                out.push(convention_binding(function_name, &path, desc));
            }
        }
    }
    cap_kind(
        out,
        total,
        "platform_convention",
        "Обработчиков платформы с этим именем",
        ONE_MODULE_HINT,
    )
}

/// Подписки на события, обработчиком которых назначена эта процедура.
///
/// Модуль-обработчик берётся из самой подписки, поэтому привязка точная: имя
/// процедуры в другом модуле не даёт ложного срабатывания. `only` — оставить
/// подписки с обработчиком в этом файле.
fn subscription_bindings(
    conn: &Connection,
    function_name: &str,
    only: Option<&str>,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    let sql = "SELECT s.event, s.handler_module, s.sources_json \
               FROM event_subscriptions s \
               WHERE s.repo = ?1 AND length(s.handler_proc) = length(?2) \
                 AND lower(s.handler_proc) = lower(?2) \
               ORDER BY s.event, s.handler_module";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![REPO_DEFAULT, function_name], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = Vec::new();
    for (event, handler_module, sources_json) in rows.flatten() {
        // Модуль обработчика может быть записан и как `CommonModule.Имя`, и как
        // голое `Имя`; в `metadata_modules` общий модуль значится во
        // множественном числе.
        let bare = handler_module
            .strip_prefix("CommonModule.")
            .unwrap_or(&handler_module);
        let candidates = [format!("CommonModules.{bare}"), handler_module.clone()];
        let mut path: Option<String> = None;
        let mut confirmed = false;
        for cand in &candidates {
            // Модуль бывает и в основе, и в расширениях: берём копию, где процедура
            // объявлена, при равенстве — основу. Порядок строк в таблице зависит от
            // очерёдности правок и выбор определять не должен (#163).
            let found: Option<(String, bool)> = conn
                .query_row(
                    "SELECT mm.code_path, EXISTS ( \
                         SELECT 1 FROM functions fn JOIN files fl ON fl.id = fn.file_id \
                         WHERE fl.path = mm.code_path AND lower(fn.name) = lower(?4)) AS has_proc \
                     FROM metadata_modules mm \
                     WHERE mm.repo = ?1 AND mm.module_type = 'Module' AND mm.object_name = ?2 \
                       AND mm.code_path IS NOT NULL AND (?3 IS NULL OR mm.code_path = ?3) \
                     ORDER BY has_proc DESC, mm.extension_name, mm.code_path LIMIT 1",
                    params![REPO_DEFAULT, cand, only, function_name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            let Some((p, has_proc)) = found else { continue };
            path = Some(p);
            confirmed = has_proc;
            if confirmed {
                break;
            }
        }
        if only.is_some() && path.is_none()
            || accept.is_some_and(|accept| !path.as_deref().is_some_and(accept))
        {
            continue;
        }
        let sources: Value = sources_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let mut rec = json!({
            "caller": format!("Подписка на событие «{event}» (платформа вызывает процедуру сама)"),
            "kind": "subscription",
            "callee": function_name,
            "event": event,
            "module": handler_module,
            "sources": sources,
        });
        if let Some(p) = path {
            rec["path"] = json!(p);
            if !confirmed {
                rec["note"] = json!(
                    "Процедура с таким именем в модуле-обработчике не найдена — \
                     проверьте имя в подписке (возможно, модуль не в выгрузке)."
                );
            }
        } else {
            rec["note"] = json!("Модуль-обработчик не найден в индексе.");
        }
        out.push(rec);
    }
    let total = out.len();
    cap_kind(
        out,
        total,
        "subscription",
        &format!("Подписок на процедуру «{function_name}»"),
        "Полный список — в таблице event_subscriptions (bsl_sql).",
    )
}

/// Перехваты расширением — в обе стороны.
///
/// Спрашивают и про процедуру расширения («что она перехватывает»), и про
/// процедуру основной конфигурации («не перехвачена ли она»). Второй вопрос
/// важнее при правке: перехваченную процедуру недостаточно изменить в основной
/// конфигурации — расширение подменит её исполнение.
fn override_bindings(
    conn: &Connection,
    function_name: &str,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    let accepted = |path: &str| accept.is_none_or(|accept| accept(path));
    let (mut own, mut targets): (Vec<Value>, Vec<Value>) = Default::default();

    // Сторона 1: сама процедура — перехватчик.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT f.override_target, f.override_type, fl.path \
         FROM functions f JOIN files fl ON fl.id = f.file_id \
         WHERE f.name IN (SELECT value FROM json_each(?1)) AND f.override_type IS NOT NULL \
         ORDER BY fl.path, f.line_start",
    ) {
        let names = spellings_json(conn, function_name);
        if let Ok(rows) = stmt.query_map(params![names], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (target, otype, path) in rows.flatten().filter(|row| accepted(&row.2)) {
                own.push(json!({
                    "caller": override_label(target.as_deref()),
                    "kind": "extension_override",
                    "callee": function_name,
                    "override_target": target,
                    "override_type": otype,
                    "path": path,
                }));
            }
        }
    }

    // Сторона 2: процедуру основной конфигурации перехватывают.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT f.name, f.override_type, fl.path \
         FROM functions f JOIN files fl ON fl.id = f.file_id \
         WHERE f.override_type IS NOT NULL \
           AND length(f.override_target) = length(?1) AND lower(f.override_target) = lower(?1) \
         ORDER BY fl.path, f.line_start",
    ) {
        if let Ok(rows) = stmt.query_map(params![function_name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (ext_proc, otype, path) in rows.flatten().filter(|row| accepted(&row.2)) {
                targets.push(json!({
                    "caller": override_target_label(&ext_proc, otype.as_deref()),
                    "kind": "extension_override_target",
                    "callee": function_name,
                    "extension_proc": ext_proc,
                    "override_type": otype,
                    "path": path,
                }));
            }
        }
    }

    let (own_total, targets_total) = (own.len(), targets.len());
    let mut out = cap_kind(
        own,
        own_total,
        "extension_override",
        "Перехватчиков с этим именем",
        ONE_MODULE_HINT,
    );
    out.extend(cap_kind(
        targets,
        targets_total,
        "extension_override_target",
        &format!("Перехватов процедуры «{function_name}»"),
        ONE_MODULE_HINT,
    ));
    out
}

/// Принадлежит ли модуль основной конфигурации. Имя области пусто только у корня
/// и `base/`; у `src/cf` это путь. Из одноимённых модулей разных областей основа —
/// тот, что в области с пустым именем, а без неё — единственный вне расширений.
/// Если таких несколько, основа неизвестна. Модуль, который есть только в одной
/// области, принадлежит ей самой, даже если это расширение.
fn is_base_module(conn: &rusqlite::Connection, full_name: &str, path: &str) -> bool {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT COALESCE(extension_name, ''), COALESCE(code_path = ?3, 0)
         FROM metadata_modules WHERE repo = ?1 AND full_name = ?2",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![REPO_DEFAULT, full_name, path], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
    }) else {
        return false;
    };
    let mut areas: Vec<(String, bool)> = rows.flatten().collect();
    if areas.len() > 1 {
        let has_root = areas.iter().any(|(area, _)| area.is_empty());
        areas.retain(|(area, _)| match has_root {
            true => area.is_empty(),
            false => !crate::tools::is_extension(area),
        });
    }
    matches!(areas[..], [(_, true)])
}

/// Metadata identifies the same module in the base and extension exports.
/// Matching the procedure name alone would also attach overrides to homonyms.
/// Порядок соединения задан: от модуля `path` к процедурам того же модуля в
/// расширениях. От имени процедуры запрос перебирал все модули расширений, у частых
/// имён это десятки миллисекунд.
pub fn function_overrides(storage: &Storage, name: &str, path: &str) -> Vec<Value> {
    let sql = "SELECT f.name, f.override_type, fl.path, f.line_start, base.full_name \
               FROM metadata_modules base \
               CROSS JOIN metadata_modules ext ON ext.repo = base.repo \
                   AND ext.full_name = base.full_name AND ext.extension_name > '' \
                   AND ext.extension_name IS NOT base.extension_name \
               CROSS JOIN files fl ON fl.path = ext.code_path \
               CROSS JOIN functions f ON f.file_id = fl.id \
                   AND +f.override_type IS NOT NULL \
                   AND length(f.override_target) = length(?2) \
                   AND lower(f.override_target) = lower(?2) \
               WHERE base.repo = ?1 AND base.code_path = ?3 \
               ORDER BY fl.path, f.line_start LIMIT ?4";
    let Ok(mut stmt) = storage.conn().prepare_cached(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(
        // Одна лишняя строка показывает вызывающему, что перехватов больше пяти.
        params![REPO_DEFAULT, name, path, MAX_PER_KIND as i64 + 1],
        |row| {
            let item = json!({
                "name": row.get::<_, String>(0)?,
                "override_type": row.get::<_, String>(1)?,
                "path": row.get::<_, String>(2)?,
                "line_start": row.get::<_, i64>(3)?,
            });
            Ok((row.get::<_, String>(4)?, item))
        },
    ) else {
        return Vec::new();
    };
    let (modules, overrides): (Vec<String>, Vec<Value>) = rows.flatten().unzip();
    match modules.first() {
        Some(module) if is_base_module(storage.conn(), module, path) => overrides,
        _ => Vec::new(),
    }
}

/// Путь того же модуля в основной конфигурации для модуля расширения `path`.
/// `None`: `path` не из расширения или основа не определяется однозначно.
pub(crate) fn base_module_path(conn: &Connection, path: &str) -> rusqlite::Result<Option<String>> {
    let mut copies_of = conn.prepare_cached(
        "SELECT base.code_path, base.full_name FROM metadata_modules ext
         JOIN metadata_modules base ON base.repo = ext.repo AND base.full_name = ext.full_name
             AND base.code_path <> ext.code_path
         WHERE ext.repo = ?1 AND ext.code_path = ?2 AND ext.extension_name > ''",
    )?;
    let copies = copies_of
        .query_map(params![REPO_DEFAULT, path], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    Ok(copies
        .into_iter()
        .find(|(code_path, full_name)| is_base_module(conn, full_name, code_path))
        .map(|(code_path, _)| code_path))
}

/// Исходный метод `target` для перехватчика из модуля `path`: `(путь, имя)`.
/// Ищется в том же модуле основной конфигурации. `None`: модуль или метод не
/// определяется однозначно.
pub(crate) fn override_origin(
    conn: &Connection,
    path: &str,
    target: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    let Some(origin) = base_module_path(conn, path)? else {
        return Ok(None);
    };
    let mut methods_of = conn.prepare_cached(
        "SELECT p.name FROM files f JOIN functions p ON p.file_id = f.id
         WHERE f.path = ?1 AND p.override_type IS NULL",
    )?;
    let key = crate::tools::name_key(target);
    let mut names = methods_of
        .query_map([&origin], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    names.retain(|name| crate::tools::name_key(name) == key);
    Ok(match names.pop() {
        Some(name) if names.is_empty() => Some((origin, name)),
        _ => None,
    })
}

/// Регламентное задание хранит квалифицированный MethodName в паспорте объекта.
pub fn scheduled_job_bindings(storage: &Storage, path: &str, name: &str) -> Vec<Value> {
    let conn = storage.conn();
    let (object, full_name): (String, String) = match conn.query_row(
        "SELECT object_name, full_name FROM metadata_modules
         WHERE repo = ?1 AND code_path = ?2 AND module_type = 'Module'
           AND (object_name LIKE 'CommonModules.%' OR object_name LIKE 'CommonModule.%')
         ORDER BY object_name LIMIT 1",
        params![REPO_DEFAULT, path],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ) {
        Ok(found) => found,
        Err(_) => return Vec::new(),
    };
    let Some((_, module)) = object.split_once('.') else {
        return Vec::new();
    };
    let Ok(mut statement) = conn.prepare_cached(
        "SELECT full_name, json_extract(attributes_json, '$.properties.MethodName')
         FROM metadata_objects
         WHERE repo = ?1 AND meta_type = 'ScheduledJob' AND json_valid(attributes_json)
         ORDER BY full_name",
    ) else {
        return Vec::new();
    };
    let Ok(jobs) = statement.query_map([REPO_DEFAULT], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return Vec::new();
    };
    let qualified = format!("{module}.{name}").to_lowercase();
    let bindings: Vec<Value> = jobs
        .flatten()
        .filter_map(|(job, target)| {
            let target = target.to_lowercase();
            let target = ["commonmodule.", "commonmodules.", "общиймодуль."]
                .iter()
                .find_map(|prefix| target.strip_prefix(prefix))?;
            (target == qualified)
                .then(|| json!({"kind": "scheduled_job", "caller": job, "path": path}))
        })
        .collect();
    if bindings.is_empty() || !is_base_module(conn, &full_name, path) {
        return Vec::new();
    }
    bindings
}

/// Привязка сервиса существует, когда дескриптор того же модуля явно называет обработчик.
pub fn service_bindings(storage: &Storage, path: &str, name: &str) -> Option<Value> {
    let (parent, _) = path.rsplit_once('/')?;
    let (dir, descriptor) = if let Some(dir) = parent.strip_suffix("/Ext") {
        (dir, format!("{dir}.xml"))
    } else {
        let (_, object) = parent.rsplit_once('/')?;
        (parent, format!("{parent}/{object}.mdo"))
    };
    let (category_dir, object) = dir.rsplit_once('/')?;
    let category = category_dir.rsplit('/').next()?;
    let (kind, tag) = match category {
        "HTTPServices" => ("http_service", b"Handler".as_slice()),
        "WebServices" => ("web_service", b"ProcedureName".as_slice()),
        _ => return None,
    };
    let file_id = storage.get_file_id_by_path(&descriptor).ok()??;
    let text = storage
        .read_text_content(file_id)
        .ok()
        .flatten()
        .or_else(|| {
            storage
                .read_file_content(file_id)
                .ok()
                .flatten()
                .and_then(|(text, _)| text)
        })?;
    if !descriptor_names_handler(&text, tag, name) {
        return None;
    }
    Some(json!({
        "kind": kind, "caller": format!("{category}.{object}"), "path": path, "descriptor": descriptor
    }))
}

fn descriptor_names_handler(xml: &str, handler_tag: &[u8], name: &str) -> bool {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(xml);
    let name = name.to_lowercase();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element))
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(handler_tag) =>
            {
                if reader.read_text(element.name()).is_ok_and(|handler| {
                    handler
                        .decode()
                        .is_ok_and(|text| text.trim().to_lowercase() == name)
                }) {
                    return true;
                }
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_handlers_are_read_from_explicit_descriptor_elements() {
        let http = "<HTTPMethod><Properties><Handler>Ответить</Handler></Properties></HTTPMethod>";
        let web = "<Operation><Properties><ProcedureName>Выполнить</ProcedureName></Properties></Operation>";
        assert!(descriptor_names_handler(http, b"Handler", "ответить"));
        assert!(descriptor_names_handler(web, b"ProcedureName", "Выполнить"));
        assert!(!descriptor_names_handler(
            http,
            b"ProcedureName",
            "Ответить"
        ));
        assert!(!descriptor_names_handler(
            web,
            b"ProcedureName",
            "ЧужойМетод"
        ));
    }
    use code_index_core::storage::Storage;
    use tempfile::TempDir;

    fn fresh_storage(tmp: &TempDir) -> Storage {
        let db_path = tmp.path().join("index.db");
        let storage = Storage::open_file(&db_path).unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        storage
    }

    #[test]
    fn subscription_and_override_bindings_are_reported() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        let conn = storage.conn();
        conn.execute_batch(
            "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                 (1, 'CommonModules/М/Ext/Module.bsl', 'h1', 'bsl', 3),
                 (2, 'extensions/Расш/CommonModules/Р/Ext/Module.bsl', 'h2', 'bsl', 3);
             INSERT INTO functions (file_id, name, line_start, line_end, override_type, override_target) VALUES
                 (1, 'П', 1, 3, NULL, NULL),
                 (2, 'Расш_П', 1, 3, 'Вместо', 'П');
             INSERT INTO metadata_modules
                 (repo, full_name, object_name, module_type, object_id, property_id, code_path) VALUES
                 ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u1', 'p1',
                  'CommonModules/М/Ext/Module.bsl');
             INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) VALUES
                 ('default', 'Sub', 'ПриЗаписи', 'CommonModule.М', 'П', '[\"cfg:DocumentRef.X\"]');",
        )
        .unwrap();

        // Спрашиваем про обработчик подписки: он же — перехваченная процедура.
        let recs = declarative_bindings(&storage, "П");
        let sub = recs
            .iter()
            .find(|r| r["kind"] == "subscription")
            .expect("подписка обязана найтись по имени обработчика");
        assert_eq!(sub["event"], "ПриЗаписи");
        assert_eq!(sub["module"], "CommonModule.М");
        assert_eq!(sub["path"], "CommonModules/М/Ext/Module.bsl");
        assert_eq!(sub["sources"][0], "cfg:DocumentRef.X");
        assert!(
            recs.iter()
                .any(|r| r["kind"] == "extension_override_target"),
            "перехват процедуры расширением обязан быть виден"
        );

        // Спрашиваем про процедуру расширения: что она перехватывает.
        let ext = declarative_bindings(&storage, "Расш_П");
        let ovr = ext
            .iter()
            .find(|r| r["kind"] == "extension_override")
            .expect("перехватчик обязан находиться по своему имени");
        assert_eq!(ovr["override_target"], "П");
        assert_eq!(ovr["override_type"], "Вместо");

        // Регистр имени в запросе не важен (#234).
        let kinds = |name: &str| -> Vec<Value> {
            let found = declarative_bindings(&storage, name);
            found.iter().map(|r| r["kind"].clone()).collect()
        };
        assert_eq!(kinds("п"), kinds("П"));
        assert_eq!(kinds("РАСШ_п"), kinds("Расш_П"));
    }

    /// Событие формы и соглашение платформы находятся и по имени в другом регистре.
    #[test]
    fn form_and_convention_bindings_ignore_case() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        storage
            .conn()
            .execute_batch(
                "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                     (1, 'Catalogs/Т/Forms/Ф/Ext/Form/Module.bsl', 'h1', 'bsl', 3),
                     (2, 'Documents/Д/Ext/ObjectModule.bsl', 'h2', 'bsl', 3);
                 INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                     (1, 'ВЫБОРтовара', 1, 3), (2, 'ОбработкаПРОВЕДЕНИЯ', 1, 3);
                 INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) VALUES
                     ('default', 'Catalogs.Т', 'Ф', '[{\"event\":\"Выбор\",\"handler\":\"ВыборТовара\"}]');",
            )
            .unwrap();
        for (name, kind) in [
            ("выборТовара", "form_binding"),
            ("ВЫБОРтовара", "form_binding"),
            ("ОбработкаПроведения", "platform_convention"),
        ] {
            let found = declarative_bindings(&storage, name);
            assert_eq!(found.len(), 1, "{name}: {found:?}");
            assert_eq!(found[0]["kind"], kind, "{name}");
        }
    }

    /// Привязки определения не смешиваются с привязками одноимённых процедур
    /// других модулей (#151), копия модуля в расширении подписку не прячет.
    #[test]
    fn bindings_of_definition_ignore_namesakes() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        let form = |name: &str| format!("Catalogs/Т/Forms/{name}/Ext/Form/Module.bsl");
        let module = |name: &str| format!("base/CommonModules/{name}/Ext/Module.bsl");
        let mut sql = String::from(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) VALUES
                 ('default', 'Catalogs.Т', 'А', '[{\"event\":\"OnOpen\",\"handler\":\"П\"}]'),
                 ('default', 'Catalogs.Т', 'Б', '[{\"event\":\"OnClose\",\"handler\":\"П\"}]');
             INSERT INTO metadata_modules
                 (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name) VALUES
                 ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u1', 'p', 'ext/CommonModules/М/Ext/Module.bsl', 'ext'),
                 ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u2', 'p', 'base/CommonModules/М/Ext/Module.bsl', ''),
                 ('default', 'CommonModules.Н.Module', 'CommonModules.Н', 'Module', 'u3', 'p', 'base/CommonModules/Н/Ext/Module.bsl', '');
             INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc) VALUES
                 ('default', 'S1', 'ПриЗаписи', 'CommonModule.М', 'П'),
                 ('default', 'S2', 'ПередУдалением', 'CommonModule.Н', 'П');",
        );
        for (id, path) in [form("А"), form("Б"), module("М"), module("Н")]
            .iter()
            .enumerate()
        {
            sql.push_str(&format!(
                "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES ({id}, '{path}', 'h', 'bsl', 3);
                 INSERT INTO functions (file_id, name, line_start, line_end) VALUES ({id}, 'П', 1, 3);"
            ));
        }
        storage.conn().execute_batch(&sql).unwrap();
        for (path, event) in [
            (form("А"), "OnOpen"),
            (form("Б"), "OnClose"),
            (module("М"), "ПриЗаписи"),
            (module("Н"), "ПередУдалением"),
        ] {
            let found = bindings_of_definition(&storage, "П", &path);
            assert_eq!(found.len(), 1, "{path}: {found:?}");
            assert_eq!(found[0]["event"], event, "{path}");
        }
    }

    #[test]
    fn function_overrides_match_the_base_module() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        storage
            .conn()
            .execute_batch(
                "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                     (1, 'extension/CommonModules/A/Ext/Module.bsl', 'hash', 'bsl', 3);
                 INSERT INTO functions (file_id, name, line_start, override_type, override_target) VALUES
                     (1, 'ReplaceTarget', 2, 'Вместо', 'Target');
                 INSERT INTO metadata_modules
                     (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name) VALUES
                     ('default', 'CommonModules.A.Module', 'CommonModules.A', 'Module', 'u1', 'p1', 'base/CommonModules/A/Ext/Module.bsl', NULL),
                     ('default', 'CommonModules.B.Module', 'CommonModules.B', 'Module', 'u2', 'p2', 'base/CommonModules/B/Ext/Module.bsl', ''),
                     ('default', 'CommonModules.A.Module', 'CommonModules.A', 'Module', 'u3', 'p1', 'extension/CommonModules/A/Ext/Module.bsl', 'extension');",
            )
            .unwrap();
        let overrides =
            function_overrides(&storage, "Target", "base/CommonModules/A/Ext/Module.bsl");
        assert_eq!(
            overrides,
            vec![json!({
                "name": "ReplaceTarget",
                "override_type": "Вместо",
                "path": "extension/CommonModules/A/Ext/Module.bsl",
                "line_start": 2,
            })]
        );
        assert!(
            function_overrides(&storage, "Target", "base/CommonModules/B/Ext/Module.bsl")
                .is_empty()
        );
        // Запрос идёт от модуля по его пути: без индекса это просмотр таблицы.
        let indexed = storage.conn().query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_mm_code_path'",
            [],
            |r| r.get::<_, i64>(0),
        );
        assert_eq!(indexed.unwrap(), 1);
        // Расширение в папке с произвольным именем не становится основой само себе.
        assert!(function_overrides(
            &storage,
            "Target",
            "extension/CommonModules/A/Ext/Module.bsl"
        )
        .is_empty());
    }

    /// Основа в подкаталоге (`src/cf`) имеет непустое имя области: перехваты и
    /// регламентные задания обязаны находиться и у неё.
    #[test]
    fn base_in_a_subfolder_has_overrides_and_scheduled_jobs() {
        for (base, extension) in [
            ("src/cf", "src/cfe/Расш"),
            ("cf", "cfe/Расш"),
            ("", "extensions/Расш"),
        ] {
            let tmp = TempDir::new().unwrap();
            let storage = fresh_storage(&tmp);
            let module = |area: &str| {
                format!("{area}/CommonModules/М/Ext/Module.bsl")
                    .trim_start_matches('/')
                    .to_string()
            };
            let other = format!("{extension}2");
            let (base_path, extension_path) = (module(base), module(extension));
            let other_path = module(&other);
            storage
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                         (1, '{base_path}', 'h1', 'bsl', 3),
                         (2, '{extension_path}', 'h2', 'bsl', 3),
                         (3, '{other_path}', 'h3', 'bsl', 3);
                     INSERT INTO functions (file_id, name, line_start, override_type, override_target) VALUES
                         (1, 'Цель', 1, NULL, NULL),
                         (2, 'Расш_Цель', 2, 'Вместо', 'Цель'),
                         (3, 'Другое_Цель', 2, 'После', 'Цель');
                     INSERT INTO metadata_modules
                         (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name) VALUES
                         ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u1', 'p1', '{base_path}', '{base}'),
                         ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u2', 'p1', '{extension_path}', '{extension}'),
                         ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u3', 'p1', '{other_path}', '{other}');
                     INSERT INTO metadata_objects (repo, full_name, meta_type, name, attributes_json) VALUES
                         ('default', 'ScheduledJob.Задание', 'ScheduledJob', 'Задание',
                          '{{\"properties\":{{\"MethodName\":\"CommonModule.М.Цель\"}}}}');"
                ))
                .unwrap();
            let overrides = function_overrides(&storage, "Цель", &base_path);
            let names: Vec<_> = overrides.iter().map(|o| o["name"].as_str()).collect();
            assert_eq!(names, [Some("Расш_Цель"), Some("Другое_Цель")], "{base}");
            // Модуль расширения не основа ни себе, ни другому расширению.
            assert!(
                function_overrides(&storage, "Цель", &extension_path).is_empty(),
                "{base}"
            );
            let jobs = scheduled_job_bindings(&storage, &base_path, "Цель");
            assert_eq!(jobs.len(), 1, "{base}: {jobs:?}");
            assert_eq!(jobs[0]["caller"], "ScheduledJob.Задание", "{base}");
            assert!(
                scheduled_job_bindings(&storage, &extension_path, "Цель").is_empty(),
                "{base}: задание вызывает метод основы, а не заимствованной копии"
            );
        }
    }

    /// Одноимённый модуль в нескольких областях: чужие перехваты и задания не
    /// приписываются, а собственный модуль расширения свои задания показывает.
    #[test]
    fn bindings_belong_to_the_right_area() {
        // Области с модулем `М` → номера областей, где видны перехват и задание.
        for (areas, overridden, scheduled) in [
            (&["", "other", "extensions/Р"][..], &[0][..], &[0][..]),
            (&["cf1", "cf2", "cfe/Р"], &[], &[]),
            (&["cf", "cfe/А", "cfe/Р"], &[0], &[0]),
            (&["cfe/А", "cfe/Р"], &[], &[]),
            (&["cfe/Р"], &[], &[0]),
            // Расширение узнаётся по целому сегменту пути без учёта регистра.
            (&["Conf", "x/Extensions/Р"], &[0], &[0]),
            (&["cfexport", "CFE/Р"], &[0], &[0]),
        ] {
            let tmp = TempDir::new().unwrap();
            let storage = fresh_storage(&tmp);
            let conn = storage.conn();
            let paths: Vec<String> = areas
                .iter()
                .map(|area| format!("{area}/CommonModules/М/Ext/Module.bsl"))
                .collect();
            for (id, (area, path)) in areas.iter().zip(&paths).enumerate() {
                conn.execute(
                    "INSERT INTO files (id, path, content_hash, language) VALUES (?1, ?2, '', 'bsl')",
                    params![id as i64, path],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO metadata_modules (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name)
                     VALUES ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', ?1, 'p', ?2, ?3)",
                    params![id.to_string(), path, area],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO functions (file_id, name, line_start, override_type, override_target)
                 VALUES (?1, 'Р_Цель', 1, 'Вместо', 'Цель')",
                [areas.len() as i64 - 1],
            )
            .unwrap();
            conn.execute_batch(
                r#"INSERT INTO metadata_objects (repo, full_name, meta_type, name, attributes_json) VALUES
                     ('default', 'ScheduledJob.З', 'ScheduledJob', 'З', '{"properties":{"MethodName":"CommonModule.М.Цель"}}');"#,
            )
            .unwrap();
            let found = |bindings: &dyn Fn(&str) -> Vec<Value>| -> Vec<usize> {
                (0..paths.len())
                    .filter(|&i| !bindings(&paths[i]).is_empty())
                    .collect()
            };
            assert_eq!(
                found(&|path| function_overrides(&storage, "Цель", path)),
                overridden,
                "перехваты: {areas:?}"
            );
            assert_eq!(
                found(&|path| scheduled_job_bindings(&storage, path, "Цель")),
                scheduled,
                "задания: {areas:?}"
            );
        }
    }

    #[test]
    fn unknown_procedure_has_no_bindings() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        assert!(declarative_bindings(&storage, "НетТакой").is_empty());
        assert!(declarative_bindings(&storage, "").is_empty());
    }

    #[test]
    fn platform_convention_handler_is_reported() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        let conn = storage.conn();
        conn.execute_batch(
            "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                 (1, 'base/Documents/Реализация/Ext/ObjectModule.bsl', 'h3', 'bsl', 3);
             INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                 (1, 'ОбработкаПроведения', 1, 3);",
        )
        .unwrap();

        let recs = declarative_bindings(&storage, "ОбработкаПроведения");
        let conv = recs
            .iter()
            .find(|r| r["kind"] == "platform_convention")
            .expect("обработчик проведения обязан опознаваться как точка входа платформы");
        assert!(conv["caller"]
            .as_str()
            .unwrap_or_default()
            .contains("проведение"));
        assert_eq!(
            conv["path"],
            "base/Documents/Реализация/Ext/ObjectModule.bsl"
        );
    }

    /// Те же привязки в раскладке 1C:EDT (модуль без `Ext/`) и у общей формы.
    #[test]
    fn platform_convention_handler_is_reported_for_edt_and_common_form() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        let conn = storage.conn();
        conn.execute_batch(
            "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                 (1, 'src/Documents/Реализация/ObjectModule.bsl', 'h1', 'bsl', 3),
                 (2, 'base/CommonForms/ВыборПериода/Ext/Form/Module.bsl', 'h2', 'bsl', 3);
             INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                 (1, 'ОбработкаПроведения', 1, 3),
                 (2, 'ОбработкаОповещения', 1, 3);",
        )
        .unwrap();

        for (name, path) in [
            (
                "ОбработкаПроведения",
                "src/Documents/Реализация/ObjectModule.bsl",
            ),
            (
                "ОбработкаОповещения",
                "base/CommonForms/ВыборПериода/Ext/Form/Module.bsl",
            ),
        ] {
            let recs = declarative_bindings(&storage, name);
            let conv = recs
                .iter()
                .find(|r| r["kind"] == "platform_convention")
                .unwrap_or_else(|| panic!("{name}: обработчик платформы не опознан"));
            assert_eq!(conv["path"], path);
        }
    }

    /// Привязок больше пяти: сказано, сколько всего, а отбор по файлу находит любую.
    #[test]
    fn path_filter_works_before_the_cap() {
        let tmp = TempDir::new().unwrap();
        let storage = fresh_storage(&tmp);
        let mut sql = String::new();
        for i in 1..=8 {
            sql += &format!(
                "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
                     ({i}, 'base/Documents/Д{i}/Ext/ObjectModule.bsl', 'h', 'bsl', 3),
                     ({i}0, 'extensions/Р/Documents/Д{i}/Ext/ObjectModule.bsl', 'h', 'bsl', 3),
                     ({i}00, 'base/Documents/Д{i}/Forms/Ф/Ext/Form/Module.bsl', 'h', 'bsl', 3),
                     ({i}000, 'base/Documents/Д{i}/Forms/Ф/Ext/Form.xml', 'h', 'xml_1c', 3);
                 INSERT INTO functions (file_id, name, line_start, line_end, override_type, override_target) VALUES
                     ({i}, 'ОбработкаПроведения', 1, 3, NULL, NULL),
                     ({i}0, 'Р_ОбработкаПроведения', 1, 3, 'После', 'ОбработкаПроведения'),
                     ({i}00, 'ТоварВыбран', 1, 3, NULL, NULL);
                 INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) VALUES
                     ('default', 'Documents.Д{i}', 'Ф', '[{{\"event\":\"Выбор\",\"handler\":\"ТоварВыбран\"}}]');"
            );
        }
        storage.conn().execute_batch(&sql).unwrap();
        let kind = |rows: &[Value], kind: &str| -> Vec<Value> {
            rows.iter().filter(|r| r["kind"] == kind).cloned().collect()
        };
        let base = "base/Documents/Д8/Ext/ObjectModule.bsl";
        let ext = "extensions/Р/Documents/Д8/Ext/ObjectModule.bsl";
        let form = "base/Documents/Д8/Forms/Ф/Ext/Form.xml";
        for (name, binding, path) in [
            ("ОбработкаПроведения", "platform_convention", base),
            ("ОбработкаПроведения", "extension_override_target", ext),
            ("Р_ОбработкаПроведения", "extension_override", ext),
            ("ТоварВыбран", "form_binding", form),
        ] {
            let all = kind(&declarative_bindings(&storage, name), binding);
            if binding != "extension_override" && binding != "form_binding" {
                assert_eq!(all.len(), MAX_PER_KIND + 1, "{binding}: {all:?}");
            }
            if binding != "form_binding" {
                assert_eq!(all.last().unwrap()["total"], 8, "{binding}");
            }
            let one = bindings_where(&storage, name, Some(&|p: &str| p == path));
            assert_eq!(one.len(), 1, "{binding}: {one:?}");
            assert_eq!(one[0]["kind"], binding);
            assert_eq!(one[0]["path"], path);
        }
    }
}
