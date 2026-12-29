// MCP-tool `get_role_rights` — права ролей на объект и состав прав роли.
//
// Отвечает на два встречных вопроса по таблице `role_rights`:
//   * «какие роли имеют права на объект и какие именно» (задан `object`) →
//     поле `roles`;
//   * «что разрешено роли» (задан `role`) → поле `objects`.
//
// Появился по итогам замера 28.08.2026: вопрос про права ролей агент решал
// перебором — листал каталог Roles и читал Rights.xml по кускам (27-33 хода).
// Универсальный `bsl_sql` эти данные отдаёт одним запросом, но модель к нему
// не шла: она уверенно берёт ИМЕНОВАННЫЕ инструменты под конкретный вопрос
// (get_form_handlers, get_register_writers) и не опознаёт произвольный SQL как
// ответ на прикладной вопрос. Поэтому права вынесены в отдельный tool.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

/// Потолок строк выборки. Права — короткие строки, поэтому потолок высокий;
/// защита от роли «Полные права», где объектов тысячи.
const CAP: i64 = 4000;
const DEFAULT_PAGE_SIZE: i64 = 50;
const MAX_PAGE_SIZE: i64 = 100;
const OBJECT_KEYS: [&str; 4] = ["object", "object_name", "full_name", "name"];
const ROLE_OBJECT_TYPES: &[(&str, &str)] = &[
    ("Конфигурация", "Configuration"),
    ("ОбщаяКоманда", "CommonCommand"),
    ("Подсистема", "Subsystem"),
    ("ОбщаяФорма", "CommonForm"),
    ("ОбщийРеквизит", "CommonAttribute"),
    ("РегламентноеЗадание", "ScheduledJob"),
    ("ПараметрСеанса", "SessionParameter"),
    ("HTTPСервис", "HTTPService"),
    ("ВебСервис", "WebService"),
    // Так тип называет платформа: `WebСервис.<Имя>.Операция.<Имя>`.
    ("WebСервис", "WebService"),
    ("ОбщийМодуль", "CommonModule"),
    ("ОпределяемыйТип", "DefinedType"),
    ("Роль", "Role"),
    ("Форма", "Form"),
    ("Команда", "Command"),
];

/// Виды подчинённых объектов в именах прав (`Catalog.X.Attribute.Y`,
/// `Catalog.X.TabularSection.Y.Attribute.Z`): русское имя → как в `Rights.xml`.
/// `Команда` и `Подсистема` уже есть в [`ROLE_OBJECT_TYPES`].
const ROLE_CHILD_KINDS: &[(&str, &str)] = &[
    ("Реквизит", "Attribute"),
    ("СтандартныйРеквизит", "StandardAttribute"),
    ("ТабличнаяЧасть", "TabularSection"),
    ("Измерение", "Dimension"),
    ("Ресурс", "Resource"),
    ("Операция", "Operation"),
    ("ШаблонURL", "URLTemplate"),
    ("Метод", "Method"),
];

/// Английское имя по русскому или английскому в любом регистре.
fn english_name(table: &'static [(&str, &str)], word: &str) -> Option<&'static str> {
    let folded = word.to_lowercase();
    table.iter().find_map(|&(ru, en)| {
        (ru.to_lowercase() == folded || en.eq_ignore_ascii_case(word)).then_some(en)
    })
}

fn role_object_prefix(prefix: &str) -> Option<&'static str> {
    crate::code_usages::canonical_meta_type(prefix)
        .or_else(|| english_name(ROLE_OBJECT_TYPES, prefix))
}

/// Вид подчинённого объекта: `Реквизит` → `Attribute`, `Команда` → `Command`.
fn role_child_kind(kind: &str) -> Option<&'static str> {
    english_name(ROLE_CHILD_KINDS, kind).or_else(|| role_object_prefix(kind))
}

pub struct GetRoleRightsTool;

impl IndexTool for GetRoleRightsTool {
    fn name(&self) -> &str {
        "get_role_rights"
    }

    fn description(&self) -> &str {
        "Права ролей 1С. Вопрос «какие роли имеют права на объект и \
         какие именно» — задай object ('Catalog.Организации'): вернутся роли со \
         списком прав каждой. Вопрос «что разрешено роли» — задай role \
         ('ПолныеПрава' либо 'Role.ПолныеПрава'): вернутся объекты с правами. \
         Заданы оба — в objects остаются права роли на этот объект и его \
         подчинённые (реквизиты, команды). \
         Для большой роли задай limit и передавай objects_next_offset как offset. \
         Данные берутся из индекса (таблица role_rights) — листать каталог Roles \
         и читать файлы Rights.xml по кускам НЕ нужно, это тот же ответ ценой \
         десятков вызовов. Имена прав — как в конфигурации (Read, Insert, Update, \
         View, Edit и т.д.). Ответ показывает RLS, явные запреты и настройки прав по умолчанию. \
         Это сведения из определений ролей. Ответ несёт счётчики (roles_count/objects_count) \
         и признак обрезки. object_found/role_found=false — имени нет ни в перечне \
         метаданных (подчинённое имя — среди членов владельца), ни в правах ролей \
         (вероятна опечатка, см. did_you_mean); пустой список при found=true — явных \
         прав нет. For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "metadata",
            summary: "Права ролей на объект или все права роли",
            example: json!({"object": "Document.SalesOrder"}),
        })
    }

    fn input_schema(&self) -> Value {
        let mut properties = json!({
            "repo": { "type": "string", "description": "Алиас репозитория" },
            "role": {
                "type": "string",
                "description": "Имя роли: 'ПолныеПрава', 'Role.ПолныеПрава' или 'Роль.ПолныеПрава'; регистр не важен"
            },
            "limit": {
                "type": "integer", "minimum": 1, "maximum": MAX_PAGE_SIZE,
                "description": "Размер страницы объектов при запросе по role"
            },
            "offset": {
                "type": "integer", "minimum": 0,
                "description": format!("Смещение страницы при запросе по role. Если задан только offset, размер страницы — {DEFAULT_PAGE_SIZE}")
            }
        });
        properties[OBJECT_KEYS[0]] = json!({
            "type": "string",
            "description": "Объект конфигурации: 'Catalog.Организации', 'Document.ЗаказКлиента', 'AccumulationRegister.ТоварыНаСкладах'; подчинённый объект — 'Catalog.Организации.Attribute.ИНН' или 'Справочник.Организации.Реквизит.ИНН'"
        });
        for alias in &OBJECT_KEYS[1..] {
            properties[*alias] = json!({"type": "string", "description": "Синоним object"});
        }
        json!({
            "type": "object",
            "properties": properties,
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
            let object = object_arg(&args);
            let role = role_arg(&args);
            let page = match role_page_args(&args, role.is_some()) {
                Ok(page) => page,
                Err(error) => return crate::tools::wrap_error(json!({ "error": error })),
            };

            if object.is_none() && role.is_none() {
                return crate::tools::wrap_error(json!({
                    "error": "укажите 'object' (права каких ролей на объект) либо 'role' (что разрешено роли)"
                }));
            }

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();
            let _snapshot = match conn.unchecked_transaction() {
                Ok(snapshot) => snapshot,
                Err(e) => return crate::tools::wrap_error(json!({"error": e.to_string()})),
            };
            let detail_index = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'role_rights_flags')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
                && storage.data_version()
                    >= code_index_core::storage::schema::ROLES_AND_EVENTS_SINCE;

            // Ключ объекта, если вместе с ролью задан и он: права роли тогда
            // отбираются по нему (#170).
            let mut only_object = String::new();
            let mut payload = serde_json::Map::new();
            payload.insert("rights_details_indexed".into(), json!(detail_index));

            if let Some(obj) = object {
                // Имя приводим к записи из конфигурации: SQLite не сворачивает
                // регистр кириллицы, иначе 'catalog.организации' дал бы пустоту.
                let resolved = crate::tools::resolve_object_name(conn, &obj);
                let obj = resolved.clone().unwrap_or(obj);
                let object_key = obj.to_lowercase();
                only_object.clone_from(&object_key);
                // Вместе с ролью смещение относится к её объектам.
                let rights_offset = if page.is_none() {
                    crate::tools::offset_arg(&args)
                } else {
                    0
                };
                // Смещение считается ролями: страница не разрезает права одной роли.
                let mut rows = match select_pairs(
                    conn,
                    "SELECT role_name, right_name FROM role_rights \
                     WHERE repo = ?1 AND object_name_key = ?2 AND (?4 = 0 OR role_name IN ( \
                         SELECT DISTINCT role_name FROM role_rights \
                         WHERE repo = ?1 AND object_name_key = ?2 \
                         ORDER BY role_name LIMIT -1 OFFSET ?4)) \
                     GROUP BY role_name, right_name ORDER BY role_name, right_name \
                     LIMIT ?3",
                    params!["default", object_key, CAP + 1, rights_offset as i64],
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        return crate::tools::wrap_error(json!({
                            "error": format!("database error (object): {}", e)
                        }))
                    }
                };
                let prefix = obj.split('.').next().unwrap_or_default();
                if rows.is_empty() && resolved.is_none() && role_object_prefix(prefix).is_none() {
                    let additional: Vec<_> = ROLE_OBJECT_TYPES
                        .iter()
                        .map(|(ru, en)| format!("{ru}/{en}"))
                        .collect();
                    return crate::tools::wrap_error(json!({
                        "error": format!("Неизвестный тип объекта '{prefix}'"),
                        "hint": "Укажите тип и имя через точку. Основные типы: Catalog/Справочник, Document/Документ, Report/Отчет. Имя из индекса можно проверить через get_object_structure.",
                        "supported_prefix_examples": additional,
                    }));
                }
                let truncated = rows.len() as i64 > CAP;
                if truncated {
                    // Роль, чьи права оборвал предел, целиком придёт со следующей страницей.
                    let cut = rows[CAP as usize].0.clone();
                    if rows[0].0 != cut {
                        rows.retain(|(role, _)| *role != cut);
                    }
                }
                // Подчинённое имя (`Catalog.X.Attribute.Y`) проверяется по
                // владельцу: строки перечня у реквизита нет, а явных прав может
                // не быть вовсе.
                let parts: Vec<&str> = obj.split('.').collect();
                let owner = (parts.len() > 2).then(|| parts[..2].join("."));
                let owner_resolved = owner
                    .as_deref()
                    .and_then(|o| crate::tools::resolve_object_name(conn, o));
                let member_found = resolved.is_none()
                    && owner_resolved
                        .as_deref()
                        .is_some_and(|o| owner_member_exists(conn, o, &parts[2..]));
                // Имя известно, если оно есть в перечне, у владельца либо в
                // правах ролей.
                let object_found = resolved.is_some()
                    || member_found
                    || !rows.is_empty()
                    || (detail_index
                        && conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM role_rights_details \
                                 WHERE repo = 'default' AND object_name_key = ?1)",
                                [&object_key],
                                |row| row.get::<_, bool>(0),
                            )
                            .unwrap_or(false));
                payload.insert("object_found".into(), json!(object_found));
                let grouped = group(rows, CAP as usize);
                let roles = build_rights_entries(
                    "role",
                    grouped,
                    detail_index,
                    conn,
                    &object_key,
                    ("", None),
                );
                let roles = match roles {
                    Ok((rows, denied, defaults, details_truncated)) => {
                        if detail_index {
                            payload.insert("explicit_denials".into(), json!(denied));
                            // Настройки для новых объектов к неизвестному имени
                            // не относятся: они выдали бы права выдуманному объекту.
                            if object_found {
                                payload.insert(
                                    "roles_with_new_object_defaults".into(),
                                    json!(defaults),
                                );
                            }
                            if details_truncated {
                                payload.insert("rights_details_truncated".into(), json!(true));
                            }
                            payload.insert("access_scope".into(), json!("Явные записи Rights.xml и настройки ролей. Итоговый доступ зависит от правил платформы, расширений и RLS."));
                        }
                        rows
                    }
                    Err(e) => return crate::tools::wrap_error(json!({"error": e.to_string()})),
                };
                payload.insert("object".into(), json!(obj));
                let roles_shown = roles.len();
                payload.insert("roles_count".into(), json!(roles_shown));
                payload.insert("roles".into(), json!(roles));
                if truncated {
                    payload.insert("roles_truncated".into(), json!(true));
                    payload.insert(
                        "page".into(),
                        page_block(
                            rights_offset,
                            roles_shown,
                            Some(rights_offset + roles_shown),
                        ),
                    );
                } else if rights_offset > 0 {
                    payload.insert("page".into(), page_block(rights_offset, roles_shown, None));
                }
                // Права этого объекта могли остаться в роли, файл прав которой
                // разобран не до конца (#138): список ролей выше тогда неполон.
                let broken = crate::index_extras::parse_issues(
                    conn,
                    crate::index_extras::ISSUE_RIGHTS,
                    None,
                );
                if !broken.is_empty() {
                    payload.insert("roles_parse_incomplete_count".into(), json!(broken.len()));
                    payload.insert(
                        "roles_parse_incomplete".into(),
                        crate::index_extras::parse_issues_json(
                            &broken[..broken.len().min(PARSE_ISSUES_SHOWN)],
                            Some("role"),
                        ),
                    );
                }
                if !object_found {
                    // Подчинённое имя: сообщаем, есть ли владелец, и похожие
                    // имена подбираем по владельцу.
                    let owner_found = owner.as_ref().map(|_| owner_resolved.is_some());
                    if let Some(found) = owner_found {
                        payload.insert("owner_found".into(), json!(found));
                    }
                    let lookup = match (&owner, owner_found) {
                        (Some(o), Some(false)) => o.as_str(),
                        (Some(_), _) => "",
                        _ => obj.as_str(),
                    };
                    if !lookup.is_empty() {
                        payload.insert(
                            "did_you_mean".into(),
                            json!(crate::tools::similar_object_names(conn, lookup)),
                        );
                    }
                    payload.insert(
                        "hint".into(),
                        json!(format!(
                            "Имени '{obj}' нет ни в перечне метаданных (у подчинённого \
                             имени — среди членов владельца), ни в правах ролей: проверьте \
                             тип и имя (похожие — в did_you_mean). Настройки прав по \
                             умолчанию к неизвестному имени не применяются."
                        )),
                    );
                } else if roles.is_empty() {
                    payload.insert(
                        "hint".into(),
                        json!(
                            "Для объекта нет явных разрешений в индексе. Проверьте имя через get_object_structure и настройки прав по умолчанию."
                        ),
                    );
                }
            }

            if let Some(role_name) = role {
                let role_name = canonical_role_name(conn, &role_name);
                let summary =
                    match role_object_rights(conn, &role_name, &only_object, detail_index, page) {
                        Ok(summary) => summary,
                        Err(e) => {
                            return crate::tools::wrap_error(json!({
                                "error": format!("database error (role): {}", e)
                            }))
                        }
                    };
                if detail_index {
                    payload.insert("role_explicit_denials".into(), json!(summary.denied));
                    if summary.details_truncated {
                        payload.insert("role_rights_details_truncated".into(), json!(true));
                    }
                    match role_flags(conn, &role_name) {
                        Ok(Some(flags)) => payload.extend(flags),
                        Ok(None) => {}
                        Err(e) => return crate::tools::wrap_error(json!({"error": e.to_string()})),
                    }
                }
                // Файл прав роли разобран не до конца (#138): права ниже — только
                // до места ошибки, а не все и не «прав нет».
                let broken = crate::index_extras::parse_issues(
                    conn,
                    crate::index_extras::ISSUE_RIGHTS,
                    Some(&role_name),
                );
                if !broken.is_empty() {
                    payload.insert(
                        "parse_incomplete".into(),
                        crate::index_extras::parse_issues_json(&broken, None),
                    );
                }
                // Роль известна, если она есть в перечне либо в правах.
                let role_found = !broken.is_empty()
                    || crate::tools::resolve_object_name(conn, &format!("Role.{role_name}"))
                        .is_some()
                    || conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM role_rights \
                                 WHERE repo = 'default' AND role_name = ?1)",
                            [&role_name],
                            |row| row.get::<_, bool>(0),
                        )
                        .unwrap_or(false)
                    || !summary.denied.is_empty();
                payload.insert("role_found".into(), json!(role_found));
                payload.insert("role".into(), json!(role_name));
                payload.insert("objects_count".into(), json!(summary.objects.len()));
                if summary.truncated {
                    payload.insert("objects_truncated".into(), json!(true));
                    if page.is_none() {
                        // Последний объект мог попасть в ответ не со всеми правами,
                        // поэтому страницы начинаются сначала.
                        payload.insert(
                            "page".into(),
                            code_index_core::mcp::page::first(
                                None,
                                json!({"limit": MAX_PAGE_SIZE}),
                            ),
                        );
                    }
                }
                if let Some(page) = page {
                    let shown = summary.objects.len();
                    let offset = page.offset.max(0) as usize;
                    if summary.has_more || offset > 0 {
                        let next = summary.has_more.then_some(offset + shown);
                        payload.insert("page".into(), page_block(offset, shown, next));
                    }
                    payload.insert("objects_has_more".into(), json!(summary.has_more));
                    if summary.has_more {
                        let next_offset = page.offset.saturating_add(summary.objects.len() as i64);
                        payload.insert("objects_next_offset".into(), json!(next_offset));
                    }
                }
                if !role_found {
                    let similar: Vec<String> =
                        crate::tools::similar_object_names(conn, &format!("Role.{role_name}"))
                            .into_iter()
                            .filter_map(|n| n.strip_prefix("Role.").map(str::to_string))
                            .collect();
                    payload.insert("role_did_you_mean".into(), json!(similar));
                    let text = format!(
                        "Роли '{role_name}' нет ни в перечне метаданных, ни в правах: \
                         проверьте имя (похожие — в role_did_you_mean)."
                    );
                    // Подсказку по объекту из того же вызова не затираем.
                    let hint = match payload.get("hint").and_then(Value::as_str) {
                        Some(previous) => format!("{previous} {text}"),
                        None => text,
                    };
                    payload.insert("hint".into(), json!(hint));
                } else if !broken.is_empty() {
                    payload.insert(
                        "hint".into(),
                        json!(
                            "Файл прав роли разобран не до конца (см. parse_incomplete): \
                             объекты ниже — только права до места ошибки. Исправьте файл; \
                             после переиндексации признак снимется."
                        ),
                    );
                } else if summary.objects.is_empty()
                    && page.is_none_or(|page| page.offset == 0)
                    && only_object.is_empty()
                    && !payload.contains_key("set_for_new_objects")
                {
                    // Пустой ответ без объяснения агент читает как «прав нет»,
                    // хотя обычная причина — роли с таким именем в конфигурации
                    // нет. По объекту такая подсказка есть, по роли не было.
                    payload.insert(
                        "hint".into(),
                        json!(
                            "У роли нет явных разрешений в индексе. Проверьте наличие и имя роли через get_object_structure."
                        ),
                    );
                }
                payload.insert("objects".into(), json!(summary.objects));
            }

            if ["roles", "objects"].iter().all(|key| {
                payload
                    .get(*key)
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            }) {
                if let Some(hint) = code_index_core::mcp::tools::empty_index_hint(&storage) {
                    payload.insert("hint".into(), json!(hint));
                }
            }
            let response =
                crate::tools::wrap_with_meta("get_role_rights", Value::Object(payload), Vec::new());
            // A sampled array would no longer match the advertised next offset.
            if page.is_some() && response.get("response_truncated") == Some(&Value::Bool(true)) {
                return crate::tools::wrap_error(json!({
                    "error": "Страница прав роли превышает лимит размера ответа.",
                    "hint": "Уменьшите limit или запрашивайте object отдельно."
                }));
            }
            response
        })
    }
}

/// Имя объекта — СТРОГО по имени ключа. Общий помощник `tools::object_value`
/// здесь не годится: он игнорирует имя ключа и берёт значение первого
/// неслужебного параметра, а у этого инструмента значимых параметра два. С ним
/// запрос по роли подхватывал имя роли ещё и как объект: отрабатывала лишняя
/// ветка — напрасный запрос к базе и подсказка про ненайденный объект рядом с
/// успешным ответом по роли.
/// Сколько ролей с неполным разбором прав показывать в ответе по объекту.
const PARSE_ISSUES_SHOWN: usize = 20;

fn object_arg(args: &Value) -> Option<String> {
    OBJECT_KEYS
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let name = crate::code_usages::normalize_object_ref(s);
            let mut parts: Vec<_> = name.split('.').collect();
            if let Some(prefix) = role_object_prefix(parts[0]) {
                parts[0] = prefix;
            }
            // Дальше имена чередуются с видами подчинённых объектов:
            // `Справочник.X.ТабличнаяЧасть.Y.Реквизит.Z`, вложенные подсистемы.
            for part in parts.iter_mut().skip(2).step_by(2) {
                if let Some(kind) = role_child_kind(part) {
                    *part = kind;
                }
            }
            parts.join(".")
        })
}

/// Имя роли; префикс `Role.` / `Роль.` необязателен, регистр префикса не важен.
fn role_arg(args: &Value) -> Option<String> {
    args.get("role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.split_once('.') {
            Some((prefix, name)) if crate::tools::english_kind(prefix) == Some("Role") => name,
            _ => s,
        })
        .map(str::to_string)
}

/// Имя роли так, как оно записано в конфигурации: `базовыеправабсп` →
/// `БазовыеПраваБСП`. Права хранятся под именем роли без ключа в нижнем
/// регистре, а SQLite кириллицу не сворачивает: с иным регистром запрос
/// отвечал «у роли нет разрешений». Роль — объект перечня метаданных, поэтому
/// канон берётся там же, где у остальных объектов; роль, которой в перечне
/// нет, ищется как передана.
fn canonical_role_name(conn: &Connection, role: &str) -> String {
    crate::tools::resolve_object_name(conn, &format!("Role.{role}"))
        .and_then(|full_name| full_name.strip_prefix("Role.").map(str::to_string))
        .unwrap_or_else(|| role.to_string())
}

fn page_block(offset: usize, shown: usize, next: Option<usize>) -> Value {
    code_index_core::mcp::page::block(offset, shown, None, next, json!({}))
}

#[derive(Clone, Copy)]
struct RolePage {
    limit: i64,
    offset: i64,
}

fn role_page_args(args: &Value, by_role: bool) -> Result<Option<RolePage>, &'static str> {
    // Клиент присылает `null` вместо отсутствующего параметра.
    let given = |name: &str| args.get(name).filter(|value| !value.is_null());
    let (limit, offset) = (given("limit"), given("offset"));
    if limit.is_none() && offset.is_none() {
        return Ok(None);
    }
    if !by_role {
        // По объекту листается список ролей, размер страницы у него постоянный.
        return if limit.is_some() {
            Err("Параметр limit применяется только при запросе по role.")
        } else {
            Ok(None)
        };
    }
    let limit = limit
        .map(|value| {
            value
                .as_i64()
                .filter(|value| (1..=MAX_PAGE_SIZE).contains(value))
                .ok_or("limit должен быть целым числом от 1 до 100.")
        })
        .transpose()?
        .unwrap_or(DEFAULT_PAGE_SIZE);
    let offset = offset
        .map(|value| {
            value
                .as_i64()
                .filter(|value| *value >= 0)
                .ok_or("offset должен быть неотрицательным целым числом.")
        })
        .transpose()?
        .unwrap_or(0);
    Ok(Some(RolePage { limit, offset }))
}

#[derive(Default)]
struct RoleSummary {
    objects: Vec<Value>,
    denied: Vec<Value>,
    truncated: bool,
    details_truncated: bool,
    has_more: bool,
}

/// Отбор строк роли по объекту вместе с его подчинёнными (`Catalog.X`,
/// `Catalog.X.Attribute.Y`). Без объекта отбора нет, но параметр остаётся в
/// запросе: число параметров у запроса одно и то же.
fn object_filter(param: u8, object_key: &str) -> String {
    if object_key.is_empty() {
        return format!(" AND ?{param} = ''");
    }
    format!(
        " AND (object_name_key = ?{param} \
          OR substr(object_name_key, 1, length(?{param}) + 1) = ?{param} || '.')"
    )
}

fn role_object_rights(
    conn: &Connection,
    role: &str,
    object_key: &str,
    with_details: bool,
    page: Option<RolePage>,
) -> rusqlite::Result<RoleSummary> {
    // Page distinct object names, including those with only explicit denials.
    // Fetch rights and details for the same ordered window.
    let (page_names, has_more) = if let Some(page) = page {
        let filter = object_filter(4, object_key);
        let query = if with_details {
            format!(
                "SELECT object_name FROM role_rights WHERE repo = 'default' AND role_name = ?1{filter}
                 UNION
                 SELECT object_name FROM role_rights_details WHERE repo = 'default' AND role_name = ?1{filter}
                 ORDER BY object_name LIMIT ?2 OFFSET ?3"
            )
        } else {
            format!(
                "SELECT DISTINCT object_name FROM role_rights WHERE repo = 'default' AND role_name = ?1{filter}
                 ORDER BY object_name LIMIT ?2 OFFSET ?3"
            )
        };
        let mut stmt = conn.prepare(&query)?;
        let mut names = stmt
            .query_map(
                params![role, page.limit + 1, page.offset, object_key],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if names.is_empty() {
            return Ok(RoleSummary::default());
        }
        let has_more = names.len() as i64 > page.limit;
        names.truncate(page.limit as usize);
        (Some(names), has_more)
    } else {
        (None, false)
    };
    let bounds = page_names
        .as_ref()
        .and_then(|names| names.first().zip(names.last()))
        .map(|(first, last)| (first.as_str(), last.as_str()));
    let rows = if let Some((first, last)) = bounds {
        select_pairs(
            conn,
            &format!(
                "SELECT object_name, right_name FROM role_rights
                 WHERE repo = 'default' AND role_name = ?1 AND object_name BETWEEN ?2 AND ?3{}
                 ORDER BY object_name, right_name LIMIT ?4",
                object_filter(5, object_key)
            ),
            params![role, first, last, CAP + 1, object_key],
        )?
    } else {
        select_pairs(
            conn,
            &format!(
                "SELECT object_name, right_name FROM role_rights
                 WHERE repo = 'default' AND role_name = ?1{}
                 ORDER BY object_name, right_name LIMIT ?2",
                object_filter(3, object_key)
            ),
            params![role, CAP + 1, object_key],
        )?
    };
    let truncated = rows.len() as i64 > CAP;
    let mut granted = group(rows, CAP as usize);
    if let Some(names) = &page_names {
        let mut rights = BTreeMap::from_iter(granted);
        granted = names
            .iter()
            .map(|name| (name.clone(), rights.remove(name).unwrap_or_default()))
            .collect();
    }
    let (objects, denied, _, details_truncated) = build_rights_entries(
        "object",
        granted,
        with_details,
        conn,
        role,
        (object_key, bounds),
    )?;
    Ok(RoleSummary {
        objects,
        denied,
        truncated,
        details_truncated,
        has_more,
    })
}

/// Выбрать пары (ключ, право) по готовому запросу с параметрами repo/ключ/потолок.
/// Берём CAP+1 строк, чтобы отличить «ровно потолок» от «есть ещё».
fn select_pairs(
    conn: &rusqlite::Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(bindings, |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn role_flags(
    conn: &Connection,
    role: &str,
) -> rusqlite::Result<Option<serde_json::Map<String, Value>>> {
    conn.query_row(
        "SELECT set_for_new_objects, set_for_attributes_by_default, independent_rights_of_child_objects
         FROM role_rights_flags WHERE repo = 'default' AND role_name = ?1", [role],
        |r| Ok(serde_json::Map::from_iter([
            ("set_for_new_objects".into(), json!(r.get::<_, bool>(0)?)),
            ("set_for_attributes_by_default".into(), json!(r.get::<_, bool>(1)?)),
            ("independent_rights_of_child_objects".into(), json!(r.get::<_, bool>(2)?)),
        ])),
    ).optional()
}

type SummaryRows = (Vec<Value>, Vec<Value>, Vec<String>, bool);

fn build_rights_entries(
    key: &str,
    granted: Vec<(String, Vec<String>)>,
    with_details: bool,
    conn: &Connection,
    lookup: &str,
    (object_key, bounds): (&str, Option<(&str, &str)>),
) -> rusqlite::Result<SummaryRows> {
    let by_object = key == "role";
    let mut restricted = BTreeMap::<String, Vec<String>>::new();
    let mut denied = BTreeMap::<String, Vec<String>>::new();
    let mut defaults = Vec::new();
    let mut truncated = false;
    if with_details {
        let query = match (by_object, bounds) {
            (true, _) => {
                "SELECT DISTINCT role_name, right_name, granted FROM role_rights_details
                          WHERE repo = 'default' AND object_name_key = ?1 ORDER BY 1, 2, 3 LIMIT ?2"
                    .to_string()
            }
            (false, None) => format!(
                "SELECT object_name, right_name, granted FROM role_rights_details
                 WHERE repo = 'default' AND role_name = ?1{} ORDER BY 1, 2, 3 LIMIT ?2",
                object_filter(3, object_key)
            ),
            (false, Some(_)) => format!(
                "SELECT object_name, right_name, granted FROM role_rights_details
                 WHERE repo = 'default' AND role_name = ?1 AND object_name BETWEEN ?3 AND ?4{}
                 ORDER BY 1, 2, 3 LIMIT ?2",
                object_filter(5, object_key)
            ),
        };
        let mut stmt = conn.prepare(&query)?;
        let mut rows = match (by_object, bounds) {
            (true, _) => stmt.query(params![lookup, CAP + 1])?,
            (false, None) => stmt.query(params![lookup, CAP + 1, object_key])?,
            (false, Some((first, last))) => {
                stmt.query(params![lookup, CAP + 1, first, last, object_key])?
            }
        };
        let mut count = 0;
        while let Some(row) = rows.next()? {
            if count == CAP {
                truncated = true;
                break;
            }
            let dest = if row.get::<_, bool>(2)? {
                &mut restricted
            } else {
                &mut denied
            };
            dest.entry(row.get(0)?).or_default().push(row.get(1)?);
            count += 1;
        }
        if by_object {
            let mut stmt = conn.prepare(
                "SELECT role_name FROM role_rights_flags WHERE repo = 'default' AND set_for_new_objects
                 ORDER BY role_name LIMIT ?1",
            )?;
            defaults = stmt
                .query_map([CAP + 1], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            truncated |= defaults.len() > CAP as usize;
            defaults.truncate(CAP as usize);
        }
    }
    let granted = granted
        .into_iter()
        .map(|(name, rights)| {
            let mut value = json!({ (key): name, "rights": rights });
            if let Some(rights) = restricted.remove(&name) {
                value["restricted_rights"] = json!(rights);
            }
            value
        })
        .collect();
    let denied = denied
        .into_iter()
        .map(|(name, rights)| json!({ (key): name, "rights": rights }))
        .collect();
    Ok((granted, denied, defaults, truncated))
}

/// Член `member` (`[Attribute, Y]`, `[TabularSection, T]`,
/// `[TabularSection, T, Attribute, Y]`, а также `AddressingAttribute`,
/// `Dimension`, `Resource`, `Command`) есть у владельца `owner` по его
/// `attributes_json`. Имена сравниваются без учёта регистра. Вид, которого в `attributes_json` нет
/// (`StandardAttribute` и др.), и владелец без структуры дают `false`:
/// такое имя известно, только если по нему есть права.
fn owner_member_exists(conn: &Connection, owner: &str, member: &[&str]) -> bool {
    let json: Option<String> = conn
        .query_row(
            "SELECT attributes_json FROM metadata_objects \
             WHERE repo = 'default' AND full_name = ?1",
            [owner],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    let Some(structure) = json.and_then(|j| serde_json::from_str::<Value>(&j).ok()) else {
        return false;
    };
    let find = |node: &Value, kind: &str, name: &str| -> Option<Value> {
        let section = match kind {
            "Attribute" => "attributes",
            "AddressingAttribute" => "addressing_attributes",
            "Dimension" => "dimensions",
            "Resource" => "resources",
            "TabularSection" => "tabular_sections",
            "Command" => "commands",
            _ => return None,
        };
        let key = crate::tools::name_key(name);
        node.get(section)?
            .as_array()?
            .iter()
            .find(|item| {
                item.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| crate::tools::name_key(n) == key)
            })
            .cloned()
    };
    match member {
        [kind, name] => find(&structure, kind, name).is_some(),
        ["TabularSection", table, "Attribute", name] => {
            let table = find(&structure, "TabularSection", table);
            table.is_some_and(|t| find(&t, "Attribute", name).is_some())
        }
        _ => false,
    }
}

/// Схлопнуть пары в «ключ → список прав», не больше `cap` строк на входе.
fn group(rows: Vec<(String, String)>, cap: usize) -> Vec<(String, Vec<String>)> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, right) in rows.into_iter().take(cap) {
        map.entry(key).or_default().push(right);
    }
    map.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn запрос_по_роли_не_считает_роль_объектом() {
        let args = json!({ "repo": "ut", "role": "ПолныеПрава" });
        assert_eq!(object_arg(&args), None);
        assert_eq!(role_arg(&args).as_deref(), Some("ПолныеПрава"));
    }

    #[test]
    fn запрос_по_объекту_читается_по_имени_ключа() {
        let args = json!({ "repo": "ut", "object": "Catalog.Организации" });
        assert_eq!(object_arg(&args).as_deref(), Some("Catalog.Организации"));
        assert_eq!(role_arg(&args), None);
    }

    #[test]
    fn синонимы_ключа_объекта_принимаются() {
        for key in ["object", "object_name", "full_name", "name"] {
            let args = json!({ "repo": "ut", key: "Catalog.Организации" });
            assert_eq!(
                object_arg(&args).as_deref(),
                Some("Catalog.Организации"),
                "ключ {key}"
            );
        }
    }

    #[test]
    fn префикс_role_необязателен_и_пустые_значения_отбрасываются() {
        assert_eq!(
            role_arg(&json!({ "role": "Role.ПолныеПрава" })).as_deref(),
            Some("ПолныеПрава")
        );
        assert_eq!(role_arg(&json!({ "role": "   " })), None);
        assert_eq!(object_arg(&json!({ "object": "" })), None);
    }

    #[test]
    fn role_paging_is_optional_and_validated() {
        assert!(role_page_args(&json!({}), true).unwrap().is_none());
        let page = role_page_args(&json!({ "offset": 5 }), true)
            .unwrap()
            .unwrap();
        assert_eq!((page.limit, page.offset), (DEFAULT_PAGE_SIZE, 5));
        for invalid in [
            json!({"limit": 0}),
            json!({"limit": 101}),
            json!({"offset": -1}),
            json!({"offset": "1"}),
        ] {
            assert!(role_page_args(&invalid, true).is_err());
        }
        assert!(role_page_args(&json!({ "limit": 1 }), false).is_err());
        // `null` — то же, что отсутствие параметра, и для роли, и для объекта.
        let empty = json!({"limit": null, "offset": null});
        assert!(role_page_args(&empty, true).unwrap().is_none());
        assert!(role_page_args(&empty, false).unwrap().is_none());
    }

    #[test]
    fn role_pages_keep_each_objects_grants_restrictions_and_denials_together() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE role_rights(repo TEXT, role_name TEXT, object_name TEXT, right_name TEXT);
             CREATE TABLE role_rights_details(repo TEXT, role_name TEXT, object_name TEXT, right_name TEXT, granted INTEGER);
             INSERT INTO role_rights VALUES
                ('default', 'Clerk', 'Catalog.Z', 'Read'),
                ('default', 'Clerk', 'Catalog.A', 'Read'),
                ('default', 'Clerk', 'Catalog.A', 'Insert'),
                ('default', 'OtherRole', 'Catalog.B', 'Read');
             INSERT INTO role_rights_details VALUES
                ('default', 'Clerk', 'Catalog.A', 'Read', 1),
                ('default', 'Clerk', 'Catalog.A', 'Delete', 0),
                ('default', 'Clerk', 'Catalog.M', 'Read', 0);",
        )
        .unwrap();
        let page = |offset| {
            role_object_rights(
                &conn,
                "Clerk",
                "",
                true,
                Some(RolePage { limit: 1, offset }),
            )
            .unwrap()
        };
        let first = page(0);
        assert!(first.has_more);
        assert_eq!(
            first.objects,
            vec![json!({
                "object": "Catalog.A", "rights": ["Insert", "Read"], "restricted_rights": ["Read"]
            })]
        );
        assert_eq!(
            first.denied,
            vec![json!({ "object": "Catalog.A", "rights": ["Delete"] })]
        );
        let second = page(1);
        assert!(second.has_more);
        assert_eq!(
            second.objects,
            vec![json!({ "object": "Catalog.M", "rights": [] })]
        );
        assert_eq!(
            second.denied,
            vec![json!({ "object": "Catalog.M", "rights": ["Read"] })]
        );
        let last = page(2);
        assert!(!last.has_more && last.denied.is_empty());
        assert_eq!(
            last.objects,
            vec![json!({ "object": "Catalog.Z", "rights": ["Read"] })]
        );
        let outside = page(i64::MAX);
        assert!(outside.objects.is_empty() && outside.denied.is_empty() && !outside.has_more);
        let old_index = role_object_rights(
            &conn,
            "Clerk",
            "",
            false,
            Some(RolePage {
                limit: 1,
                offset: 1,
            }),
        )
        .unwrap();
        assert_eq!(old_index.objects, last.objects);
        assert!(old_index.denied.is_empty() && !old_index.has_more);
        let unpaged = role_object_rights(&conn, "Clerk", "", true, None).unwrap();
        assert_eq!(unpaged.objects, [first.objects, last.objects].concat());
        assert_eq!(unpaged.denied, [first.denied, second.denied].concat());
    }

    #[test]
    fn реквизит_адресации_известен_по_структуре_задачи() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE metadata_objects (repo TEXT, full_name TEXT, attributes_json TEXT);
               INSERT INTO metadata_objects VALUES ('default', 'Task.З',
                 '{"attributes":[{"name":"Автор"}],"addressing_attributes":[{"name":"Исполнитель"}]}');"#,
        )
        .unwrap();
        for (kind, name, found) in [
            ("AddressingAttribute", "исполнитель", true),
            ("AddressingAttribute", "Автор", false),
            ("Attribute", "Исполнитель", false),
        ] {
            assert_eq!(
                owner_member_exists(&conn, "Task.З", &[kind, name]),
                found,
                "{kind}.{name}"
            );
        }
    }

    #[test]
    fn префикс_роли_русский_и_в_любом_регистре() {
        for role in ["Роль.ПолныеПрава", "роль.ПолныеПрава", "ROLE.ПолныеПрава"]
        {
            assert_eq!(
                role_arg(&json!({ "role": role })).as_deref(),
                Some("ПолныеПрава"),
                "{role}"
            );
        }
        // Чужой префикс к имени роли не относится — остаётся как передан.
        assert_eq!(
            role_arg(&json!({ "role": "Справочник.Организации" })).as_deref(),
            Some("Справочник.Организации")
        );
    }

    #[test]
    fn русский_вид_подчинённого_объекта_приводится_к_английскому() {
        for (input, expected) in [
            (
                "Справочник.Организации.Реквизит.ИНН",
                "Catalog.Организации.Attribute.ИНН",
            ),
            (
                "Справочник.Номенклатура.ТабличнаяЧасть.Цены.Реквизит.Цена",
                "Catalog.Номенклатура.TabularSection.Цены.Attribute.Цена",
            ),
            (
                "РегистрСведений.КурсыВалют.Измерение.Валюта",
                "InformationRegister.КурсыВалют.Dimension.Валюта",
            ),
            (
                "РегистрСведений.КурсыВалют.Ресурс.Курс",
                "InformationRegister.КурсыВалют.Resource.Курс",
            ),
            (
                "Документ.ЗаказКлиента.Команда.Печать",
                "Document.ЗаказКлиента.Command.Печать",
            ),
            (
                "WebСервис.Обмен.Операция.Получить",
                "WebService.Обмен.Operation.Получить",
            ),
            (
                "HTTPСервис.Обмен.ШаблонURL.Данные.Метод.Получить",
                "HTTPService.Обмен.URLTemplate.Данные.Method.Получить",
            ),
            (
                "Подсистема.Продажи.Подсистема.Опт",
                "Subsystem.Продажи.Subsystem.Опт",
            ),
            // Имя, совпавшее с названием вида, остаётся именем.
            (
                "Справочник.Реквизит.Реквизит.Команда",
                "Catalog.Реквизит.Attribute.Команда",
            ),
        ] {
            assert_eq!(
                object_arg(&json!({ "object": input })).as_deref(),
                Some(expected),
                "{input}"
            );
        }
    }
}
