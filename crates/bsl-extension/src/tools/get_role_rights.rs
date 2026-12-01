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

use code_index_core::extension::{IndexTool, ToolContext};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

/// Потолок строк выборки. Права — короткие строки, поэтому потолок высокий;
/// защита от роли «Полные права», где объектов тысячи.
const CAP: i64 = 4000;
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
    ("ОбщийМодуль", "CommonModule"),
    ("ОпределяемыйТип", "DefinedType"),
    ("Роль", "Role"),
    ("Форма", "Form"),
    ("Команда", "Command"),
];

fn role_object_prefix(prefix: &str) -> Option<&'static str> {
    let folded = prefix.to_lowercase();
    crate::code_usages::canonical_meta_type(prefix).or_else(|| {
        ROLE_OBJECT_TYPES.iter().find_map(|&(ru, en)| {
            (ru.to_lowercase() == folded || en.eq_ignore_ascii_case(prefix)).then_some(en)
        })
    })
}

pub struct GetRoleRightsTool;

impl IndexTool for GetRoleRightsTool {
    fn name(&self) -> &str {
        "get_role_rights"
    }

    fn description(&self) -> &str {
        "Права ролей 1С за ОДИН вызов. Вопрос «какие роли имеют права на объект и \
         какие именно» — задай object ('Catalog.Организации'): вернутся роли со \
         списком прав каждой. Вопрос «что разрешено роли» — задай role \
         ('ПолныеПрава' либо 'Role.ПолныеПрава'): вернутся объекты с правами. \
         Данные берутся из индекса (таблица role_rights) — листать каталог Roles \
         и читать файлы Rights.xml по кускам НЕ нужно, это тот же ответ ценой \
         десятков вызовов. Имена прав — как в конфигурации (Read, Insert, Update, \
         View, Edit и т.д.). Ответ показывает RLS, явные запреты и настройки прав по умолчанию. \
         Это сведения из определений ролей. Ответ несёт счётчики (roles_count/objects_count) \
         и признак обрезки. For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "object": {
                    "type": "string",
                    "description": "Объект конфигурации: 'Catalog.Организации', 'Document.ЗаказКлиента', 'AccumulationRegister.ТоварыНаСкладах'"
                },
                "role": {
                    "type": "string",
                    "description": "Имя роли: 'ПолныеПрава' или 'Role.ПолныеПрава'"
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
            let object = object_arg(&args);
            let role = role_arg(&args);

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
                && !storage.data_version_status().stale;

            let mut payload = serde_json::Map::new();
            payload.insert("rights_details_indexed".into(), json!(detail_index));

            if let Some(obj) = object {
                // Имя приводим к записи из конфигурации: SQLite не сворачивает
                // регистр кириллицы, иначе 'catalog.организации' дал бы пустоту.
                let resolved = crate::tools::resolve_object_name(conn, &obj);
                let obj = resolved.clone().unwrap_or(obj);
                let object_key = obj.to_lowercase();
                let rows = match select_pairs(
                    conn,
                    "SELECT role_name, right_name FROM role_rights \
                     WHERE repo = ?1 AND object_name_key = ?2 \
                     GROUP BY role_name, right_name ORDER BY role_name, right_name LIMIT ?3",
                    &object_key,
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
                let grouped = group(rows, CAP as usize);
                let roles = build_rights_entries("role", grouped, detail_index, conn, &object_key);
                let roles = match roles {
                    Ok((rows, denied, defaults, details_truncated)) => {
                        if detail_index {
                            payload.insert("explicit_denials".into(), json!(denied));
                            payload
                                .insert("roles_with_new_object_defaults".into(), json!(defaults));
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
                payload.insert("roles_count".into(), json!(roles.len()));
                payload.insert("roles".into(), json!(roles));
                if truncated {
                    payload.insert("roles_truncated".into(), json!(true));
                }
                if roles.is_empty() {
                    payload.insert(
                        "hint".into(),
                        json!(
                            "Для объекта нет явных разрешений в индексе. Проверьте имя через get_object_structure и настройки прав по умолчанию."
                        ),
                    );
                }
            }

            if let Some(role_name) = role {
                let rows = match select_pairs(
                    conn,
                    "SELECT object_name, right_name FROM role_rights \
                     WHERE repo = ?1 AND role_name = ?2 \
                     ORDER BY object_name, right_name LIMIT ?3",
                    &role_name,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        return crate::tools::wrap_error(json!({
                            "error": format!("database error (role): {}", e)
                        }))
                    }
                };
                let truncated = rows.len() as i64 > CAP;
                let grouped = group(rows, CAP as usize);
                let objects =
                    match build_rights_entries("object", grouped, detail_index, conn, &role_name) {
                        Ok((rows, denied, _, details_truncated)) => {
                            if detail_index {
                                payload.insert("role_explicit_denials".into(), json!(denied));
                                if details_truncated {
                                    payload.insert(
                                        "role_rights_details_truncated".into(),
                                        json!(true),
                                    );
                                }
                                match role_flags(conn, &role_name) {
                                    Ok(Some(flags)) => payload.extend(flags),
                                    Ok(None) => {}
                                    Err(e) => {
                                        return crate::tools::wrap_error(
                                            json!({"error": e.to_string()}),
                                        )
                                    }
                                }
                            }
                            rows
                        }
                        Err(e) => return crate::tools::wrap_error(json!({"error": e.to_string()})),
                    };
                payload.insert("role".into(), json!(role_name));
                payload.insert("objects_count".into(), json!(objects.len()));
                payload.insert("objects".into(), json!(objects));
                if truncated {
                    payload.insert("objects_truncated".into(), json!(true));
                }
                if objects.is_empty() && !payload.contains_key("set_for_new_objects") {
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
            }

            crate::tools::wrap_with_meta("get_role_rights", Value::Object(payload), Vec::new())
        })
    }
}

/// Имя объекта — СТРОГО по имени ключа. Общий помощник `tools::object_value`
/// здесь не годится: он игнорирует имя ключа и берёт значение первого
/// неслужебного параметра, а у этого инструмента значимых параметра два. С ним
/// запрос по роли подхватывал имя роли ещё и как объект: отрабатывала лишняя
/// ветка — напрасный запрос к базе и подсказка про ненайденный объект рядом с
/// успешным ответом по роли.
fn object_arg(args: &Value) -> Option<String> {
    ["object", "object_name", "full_name", "name"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let name = crate::code_usages::normalize_object_ref(s);
            let mut parts: Vec<_> = name.split('.').collect();
            if let Some(prefix) = role_object_prefix(parts[0]) {
                parts[0] = prefix;
                if prefix == "Subsystem" {
                    for part in parts.iter_mut().skip(2).step_by(2) {
                        if role_object_prefix(part) == Some("Subsystem") {
                            *part = "Subsystem";
                        }
                    }
                }
            }
            parts.join(".")
        })
}

/// Имя роли; префикс `Role.` необязателен.
fn role_arg(args: &Value) -> Option<String> {
    args.get("role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_start_matches("Role.").to_string())
}

/// Выбрать пары (ключ, право) по готовому запросу с параметрами repo/ключ/потолок.
/// Берём CAP+1 строк, чтобы отличить «ровно потолок» от «есть ещё».
fn select_pairs(
    conn: &rusqlite::Connection,
    sql: &str,
    key: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params!["default", key, CAP + 1], |r| {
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
) -> rusqlite::Result<SummaryRows> {
    let by_object = key == "role";
    let mut restricted = BTreeMap::<String, Vec<String>>::new();
    let mut denied = BTreeMap::<String, Vec<String>>::new();
    let mut defaults = Vec::new();
    let mut truncated = false;
    if with_details {
        let query = if by_object {
            "SELECT DISTINCT role_name, right_name, granted FROM role_rights_details
             WHERE repo = 'default' AND object_name_key = ?1 ORDER BY 1, 2, 3 LIMIT ?2"
        } else {
            "SELECT object_name, right_name, granted FROM role_rights_details
             WHERE repo = 'default' AND role_name = ?1 ORDER BY 1, 2, 3 LIMIT ?2"
        };
        let mut stmt = conn.prepare(query)?;
        let mut rows = stmt.query(params![lookup, CAP + 1])?;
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
}
