// Привязки обработчиков форм — «вызыватели», которых нет в графе вызовов кода.
//
// Процедура-обработчик объявлена в модуле формы, но в коде её никто не
// вызывает: платформа выполняет её сама по записи в описании формы
// (`<Event name="BeforeWriteAtServer">ПередЗаписьюНаСервере1</Event>`).
// Поэтому `get_callers` по такой процедуре честно отдавал ноль рёбер, а
// читалось это как «нигде не используется» — и дальше как «индекс отстал».
//
// Связь ищется ПО ФАЙЛУ МОДУЛЯ, а не по имени обработчика: имена вроде
// `ПриОткрытии` встречаются в сотнях форм, и поиск по имени в `handlers_json`
// дал бы чужие формы (плюс полный скан таблицы на каждый вызов).

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use code_index_core::storage::Storage;

/// Декларативные привязки процедуры: записи для ответа `get_callers`.
///
/// Процедура адресуется ИМЕНЕМ, а не путём. Отсюда две ветки:
///
/// - имя носит ОДНА процедура — отдаём её привязки целиком, это точный ответ;
/// - имя носят несколько (у обработчиков форм имя обычно совпадает с именем
///   события: `ПриОткрытии` — это тысячи разных процедур) — поимённый список
///   был бы бесполезен и огромен, поэтому отдаём одну запись: сколько таких
///   процедур и как спросить про нужную форму.
pub fn form_bindings(storage: &Storage, function_name: &str) -> Vec<Value> {
    form_bindings_where(storage, function_name, None)
}

/// Те же привязки; `accept` — отбор по файлу описания формы.
pub(crate) fn form_bindings_where(
    storage: &Storage,
    function_name: &str,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    if function_name.is_empty() {
        return Vec::new();
    }
    let conn = storage.conn();
    let mut confirmed = confirmed_bindings(conn, function_name, accept);
    match confirmed.len() {
        0 => Vec::new(),
        1 => confirmed.remove(0).1,
        // Отличить «одна процедура» от «несколько» — всё, что нужно; поэтому
        // обход и остановлен на второй. Точного числа привязок мы не считали
        // и не называем: у горячего имени это тысячи разборов описаний форм.
        _ => vec![ambiguous_name(&confirmed[0].0, function_name)],
    }
}

/// Привязки процедуры, объявленной в модуле формы `module_path`.
pub(crate) fn form_bindings_of_module(
    storage: &Storage,
    function_name: &str,
    module_path: &str,
) -> Vec<Value> {
    FormLocation::from_module_path(module_path)
        .map(|form| form.stored(storage.conn()))
        .map(|form| bindings_of_form(storage.conn(), &form, function_name))
        .unwrap_or_default()
}

/// Формы, где процедура с таким именем ДЕЙСТВИТЕЛЬНО назначена обработчиком.
///
/// Одноимённые процедуры в модулях форм — ещё не привязка: имя может просто
/// повторяться (локальная функция с именем процедуры общего модуля). Поэтому
/// каждый кандидат сверяется с описанием его формы. Обход прекращается на
/// второй подтверждённой: дальше ответ всё равно один и тот же. `accept` — отбор по
/// файлу описания формы, до этой остановки.
fn confirmed_bindings(
    conn: &Connection,
    function_name: &str,
    accept: Option<&dyn Fn(&str) -> bool>,
) -> Vec<(FormLocation, Vec<Value>)> {
    let sql = "SELECT f.path FROM functions fn \
               JOIN files f ON f.id = fn.file_id \
               WHERE fn.name IN (SELECT value FROM json_each(?1)) \
                 AND (f.path LIKE '%/Forms/%' OR f.path LIKE '%/CommonForms/%' \
                      OR f.path LIKE 'CommonForms/%') \
               ORDER BY f.path";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let names = crate::declarative_bindings::spellings_json(conn, function_name);
    let Ok(rows) = stmt.query_map(params![names], |r| r.get::<_, String>(0)) else {
        return Vec::new();
    };
    let mut out: Vec<(FormLocation, Vec<Value>)> = Vec::new();
    for path in rows.flatten() {
        let Some(form) = FormLocation::from_module_path(&path) else {
            continue;
        };
        if accept.is_some_and(|accept| !accept(&form.descriptor_path)) {
            continue;
        }
        let form = form.stored(conn);
        let bindings = bindings_of_form(conn, &form, function_name);
        if bindings.is_empty() {
            continue;
        }
        out.push((form, bindings));
        if out.len() > 1 {
            break;
        }
    }
    out
}

/// Имя принадлежит не одной процедуре: вместо списка — куда идти дальше.
/// Форма в примере — первая найденная, она приведена как образец вызова,
/// а не как ответ.
fn ambiguous_name(example: &FormLocation, function_name: &str) -> Value {
    json!({
        "kind": "form_binding_ambiguous",
        "callee": function_name,
        "caller": format!(
            "Обработчик формы: имя «{}» носит не одна процедура — они в разных формах, \
             у каждой своя привязка",
            function_name
        ),
        "hint": format!(
            "Поимённый список не отдаём: он ничего не говорит о нужной вам процедуре. \
             Спросите обработчики КОНКРЕТНОЙ формы — образец вызова, форма в нём взята \
             для примера: get_form_handlers(owner_full_name='{}', form_name='{}')",
            example.owner_full_name, example.form_name
        ),
    })
}

/// Форма, которой принадлежит модуль: владелец в формате папки выгрузки
/// (`Catalogs.Контрагенты` — именно так лежит в `metadata_forms`), имя формы
/// и путь к файлу описания.
struct FormLocation {
    owner_full_name: String,
    form_name: String,
    descriptor_path: String,
}

impl FormLocation {
    /// Разбор пути модуля формы. Поддержаны обе раскладки выгрузки:
    ///
    /// - конфигуратор: `<...>/Catalogs/X/Forms/Y/Ext/Form/Module.bsl`
    ///   → описание `<...>/Catalogs/X/Forms/Y/Ext/Form.xml`
    /// - EDT: `<...>/Catalogs/X/Forms/Y/Module.bsl`
    ///   → описание `<...>/Catalogs/X/Forms/Y/Form.form`
    ///
    /// Всё остальное (модуль объекта, общий модуль, модуль команды) — `None`.
    fn from_module_path(path: &str) -> Option<Self> {
        let parts: Vec<&str> = path.split('/').collect();
        let (dir, edt) = form_dir(&parts)?;
        let root = dir.join("/");
        let descriptor_path = if path.ends_with("/Ext/Form.bin") {
            // У обычной формы модуль и описание — один файл.
            path.to_string()
        } else if edt {
            format!("{}/Form.form", root)
        } else {
            format!("{}/Ext/Form.xml", root)
        };
        let (owner_full_name, form_name) = match dir {
            // Общая форма: владельца вида-объекта у неё нет — владелец и есть
            // папка вида, а имя формы совпадает с именем объекта: ровно так эта
            // форма записана в `metadata_forms` (`CommonForms.<Имя>` / `<Имя>`).
            [.., "CommonForms", name] => (format!("CommonForms.{}", name), *name),
            // Нужны папка вида-объекта и сам объект слева от `Forms`.
            [.., folder, object, "Forms", form_name] => {
                (format!("{}.{}", folder, object), *form_name)
            }
            _ => return None,
        };
        Some(Self {
            owner_full_name,
            form_name: form_name.to_string(),
            descriptor_path,
        })
    }

    /// Владелец, под которым форма записана в индексе. У внешних обработок и отчётов
    /// имя своё, по пути модуля его не узнать, поэтому форма ищется по файлу описания.
    fn stored(mut self, conn: &Connection) -> Self {
        // Обычная форма записана под именем из пути: один поиск по ключу.
        let listed = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM metadata_forms \
                 WHERE repo = 'default' AND owner_full_name = ?1 AND form_name = ?2 \
                   AND (COALESCE(source_paths_json, '[]') = '[]' OR EXISTS \
                       (SELECT 1 FROM json_each(source_paths_json) WHERE value = ?3)))",
            )
            .and_then(|mut stmt| {
                stmt.query_row(
                    params![
                        &self.owner_full_name,
                        &self.form_name,
                        &self.descriptor_path
                    ],
                    |r| r.get(0),
                )
            });
        if listed.unwrap_or(true) {
            return self;
        }
        let owner = crate::tools::external_form_owner(conn, &self.form_name, &self.descriptor_path);
        if let Some(owner) = owner {
            self.owner_full_name = owner;
        }
        self
    }
}

/// Папка формы по сегментам пути её модуля и признак раскладки 1C:EDT.
///
/// Разбор идёт с конца пути: имя формы — последний сегмент папки, перед ним
/// `Forms` (форма объекта) или `CommonForms` (общая форма). Первое вхождение
/// `Forms` в путь искать нельзя — так называют и объекты, и папки над выгрузкой.
pub(crate) fn form_dir<'a>(parts: &'a [&'a str]) -> Option<(&'a [&'a str], bool)> {
    let (dir, edt) = match parts {
        [dir @ .., "Ext", "Form", "Module.bsl"] | [dir @ .., "Ext", "Form.bin"] => (dir, false),
        // У формы EDT собственное имя тоже может быть `Ext`, а объект — называться
        // как вид: `src/Catalogs/Bots/Forms/Ext/Module.bsl`. Слева от объекта тогда
        // папка вида, а у модуля Конфигуратора — каталог выгрузки.
        [.., "src", kind, "CommonModules" | "HTTPServices" | "WebServices" | "IntegrationServices" | "Bots", "Forms", "Ext", "Module.bsl"]
            if is_object_folder(kind) =>
        {
            (&parts[..parts.len() - 1], true)
        }
        // Бот и сервис интеграции до исправления формой считались всегда: так
        // остаются проект EDT, проиндексированный от `src`, и таблица внешнего
        // источника (`.../Tables/Bots/Forms/Ext/Module.bsl`).
        [.., kind, "IntegrationServices" | "Bots", "Forms", "Ext", "Module.bsl"]
            if is_object_folder(kind)
                || matches!(*kind, "Tables" | "Cubes" | "DimensionTables") =>
        {
            (&parts[..parts.len() - 1], true)
        }
        // Конфигуратор так выгружает общий модуль, сервис или бот, названный как
        // папка форм, в том числе когда выгрузка лежит в `src/<каталог>`.
        [.., "CommonModules" | "HTTPServices" | "WebServices" | "IntegrationServices" | "Bots", "Forms" | "CommonForms", "Ext", "Module.bsl"] =>
        {
            return None;
        }
        [.., "src", _, _, "Forms", _, "Module.bsl"] => (&parts[..parts.len() - 1], true),
        [dir @ .., "Module.bsl"] => (dir, true),
        _ => return None,
    };
    matches!(dir, [.., "Forms" | "CommonForms", _]).then_some((dir, edt))
}

fn is_object_folder(name: &str) -> bool {
    crate::index_extras::ALL_OBJECT_FOLDERS
        .iter()
        .any(|(folder, _)| *folder == name)
}

/// Путь — модуль формы объекта или общей формы, в раскладке Конфигуратора или
/// 1C:EDT. То же правило, по которому форму ищет [`form_bindings`]; владелец
/// слева от `Forms` здесь не нужен (внешняя обработка в корне репозитория).
pub(crate) fn is_form_module_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    form_dir(&parts).is_some()
}

/// Обработчики формы, назначенные на процедуру с этим именем.
fn bindings_of_form(conn: &Connection, form: &FormLocation, function_name: &str) -> Vec<Value> {
    let handlers_json: Option<String> = conn
        .query_row(
            "SELECT handlers_json FROM metadata_forms \
             WHERE repo = ? AND owner_full_name = ? AND form_name = ?",
            params!["default", &form.owner_full_name, &form.form_name],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    let Some(handlers) = handlers_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Vec::new();
    };
    let Some(handlers) = handlers.as_array() else {
        return Vec::new();
    };

    // Имена в 1С регистронезависимы; ASCII-сравнение кириллицу не покрывает.
    let wanted = function_name.to_lowercase();
    // Путь описания даём только если файл реально в индексе: он уходит в
    // dependent_files, и выдуманный путь сломал бы сброс кэша по файлу.
    let descriptor = descriptor_if_indexed(conn, &form.descriptor_path);

    handlers
        .iter()
        .filter(|h| {
            h.get("source_path")
                .and_then(Value::as_str)
                .is_none_or(|path| path == form.descriptor_path)
                && h.get("handler")
                    .and_then(|v| v.as_str())
                    .is_some_and(|name| name.to_lowercase() == wanted)
        })
        .map(|h| {
            let event = h.get("event").and_then(|v| v.as_str()).unwrap_or("");
            let element = h.get("element").and_then(|v| v.as_str());
            // Вид привязки: событие формы или команда формы. Платформа зовёт
            // процедуру в обоих случаях, но имя у команды своё — и в ответе это
            // должно читаться, иначе «событие ЗаполнитьБилеты» сбивает с толку.
            let binding = match h.get("kind").and_then(|v| v.as_str()) {
                Some("command") => "command",
                _ => "event",
            };
            let mut rec = json!({
                "kind": "form_binding",
                "binding": binding,
                "caller": caller_label(form, event, element, binding),
                "callee": h.get("handler").cloned().unwrap_or(Value::Null),
                "event": event,
            });
            if let Some(el) = element {
                rec["element"] = json!(el);
            }
            if let Some(path) = descriptor.as_deref() {
                rec["path"] = json!(path);
            }
            rec
        })
        .collect()
}

/// Человекочитаемое «кто вызывает»: форма, вид привязки и — если обработчик
/// назначен элементу, а не самой форме — имя элемента.
fn caller_label(form: &FormLocation, event: &str, element: Option<&str>, binding: &str) -> String {
    let what = if binding == "command" {
        "команда"
    } else {
        "событие"
    };
    match element {
        Some(el) => format!(
            "Форма {}/{}, элемент {}, {} {}",
            form.owner_full_name, form.form_name, el, what, event
        ),
        None => format!(
            "Форма {}/{}, {} {}",
            form.owner_full_name, form.form_name, what, event
        ),
    }
}

fn descriptor_if_indexed(conn: &Connection, path: &str) -> Option<String> {
    conn.query_row("SELECT 1 FROM files WHERE path = ?1", params![path], |_| {
        Ok(())
    })
    .ok()
    .map(|_| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configurator_module_path_resolves_to_form_xml() {
        let loc = FormLocation::from_module_path(
            "base/Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
        )
        .expect("модуль формы конфигуратора должен разбираться");
        assert_eq!(loc.owner_full_name, "Catalogs.Контрагенты");
        assert_eq!(loc.form_name, "ФормаЭлемента");
        assert_eq!(
            loc.descriptor_path,
            "base/Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form.xml"
        );
    }

    /// Форма внешней обработки записана под своим именем, а по пути модуля получается
    /// имя папки. Одноимённая форма конфигурации остаётся за конфигурацией.
    #[test]
    fn external_form_is_found_by_its_descriptor() {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in crate::schema::SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        for (owner, path) in [
            ("ExternalReports.Полив", "ext/Полив/Forms/Ф/Ext/Form.xml"),
            (
                "ExternalDataProcessors.Чистка (epf/2)",
                "epf/2/DataProcessors/Чистка/Forms/Ф/Ext/Form.xml",
            ),
            (
                "DataProcessors.Чистка",
                "base/DataProcessors/Чистка/Forms/Ф/Ext/Form.xml",
            ),
        ] {
            conn.execute(
                "INSERT INTO metadata_forms \
                 (repo, owner_full_name, form_name, handlers_json, source_paths_json) \
                 VALUES ('default', ?1, 'Ф', '[{\"event\":\"OnOpen\",\"handler\":\"Открыть\"}]', ?2)",
                params![owner, json!([path]).to_string()],
            )
            .unwrap();
        }
        for (module, owner) in [
            (
                "ext/Полив/Forms/Ф/Ext/Form/Module.bsl",
                "ExternalReports.Полив",
            ),
            (
                "epf/2/DataProcessors/Чистка/Forms/Ф/Ext/Form/Module.bsl",
                "ExternalDataProcessors.Чистка (epf/2)",
            ),
            (
                "base/DataProcessors/Чистка/Forms/Ф/Ext/Form/Module.bsl",
                "DataProcessors.Чистка",
            ),
        ] {
            let form = FormLocation::from_module_path(module)
                .unwrap()
                .stored(&conn);
            assert_eq!(form.owner_full_name, owner, "{module}");
            assert_eq!(bindings_of_form(&conn, &form, "Открыть").len(), 1);
        }
    }

    #[test]
    fn edt_module_path_resolves_to_form_file() {
        let loc =
            FormLocation::from_module_path("src/Documents/Заказ/Forms/ФормаДокумента/Module.bsl")
                .expect("модуль формы EDT должен разбираться");
        assert_eq!(loc.owner_full_name, "Documents.Заказ");
        assert_eq!(
            loc.descriptor_path,
            "src/Documents/Заказ/Forms/ФормаДокумента/Form.form"
        );
    }

    #[test]
    fn non_form_modules_are_rejected() {
        // Модуль объекта, общий модуль и модуль команды формой не являются.
        assert!(
            FormLocation::from_module_path("base/Catalogs/Контрагенты/Ext/ObjectModule.bsl")
                .is_none()
        );
        assert!(FormLocation::from_module_path(
            "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl"
        )
        .is_none());
        assert!(FormLocation::from_module_path(
            "base/Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form/Command/Module.bsl"
        )
        .is_none());
    }

    /// Общая форма: владельца вида-объекта у неё нет, владелец — сама папка
    /// вида, а имя формы совпадает с именем объекта.
    #[test]
    fn common_form_module_path_resolves() {
        let loc =
            FormLocation::from_module_path("base/CommonForms/ОбщаяФормаВыбора/Ext/Form/Module.bsl")
                .expect("модуль общей формы должен разбираться");
        assert_eq!(loc.owner_full_name, "CommonForms.ОбщаяФормаВыбора");
        assert_eq!(loc.form_name, "ОбщаяФормаВыбора");
        assert_eq!(
            loc.descriptor_path,
            "base/CommonForms/ОбщаяФормаВыбора/Ext/Form.xml"
        );
        // Общий модуль общей формой не становится.
        assert!(
            FormLocation::from_module_path("base/CommonModules/Общее/Ext/Module.bsl").is_none()
        );
    }

    /// Команда формы в ответе называется командой, а не событием.
    #[test]
    fn command_binding_label_says_command() {
        let form = FormLocation {
            owner_full_name: "Documents.X".to_string(),
            form_name: "ФормаДокумента".to_string(),
            descriptor_path: "base/Documents/X/Forms/ФормаДокумента/Ext/Form.xml".to_string(),
        };
        assert_eq!(
            caller_label(&form, "Заполнить", None, "command"),
            "Форма Documents.X/ФормаДокумента, команда Заполнить"
        );
        assert_eq!(
            caller_label(&form, "ПриОткрытии", None, "event"),
            "Форма Documents.X/ФормаДокумента, событие ПриОткрытии"
        );
        assert_eq!(
            caller_label(&form, "ПриИзменении", Some("Сумма"), "event"),
            "Форма Documents.X/ФормаДокумента, элемент Сумма, событие ПриИзменении"
        );
    }

    #[test]
    fn forms_at_root_without_owner_are_rejected() {
        // Без папки вида-объекта и объекта слева владельца не собрать.
        assert!(FormLocation::from_module_path("Forms/Ф/Module.bsl").is_none());
        // Но модулем формы такой путь остаётся: так лежит форма внешней обработки,
        // выгруженной в корень репозитория.
        assert!(is_form_module_path("Forms/Ф/Module.bsl"));
        assert!(is_form_module_path(
            "Загрузка/Forms/Форма/Ext/Form/Module.bsl"
        ));
    }

    /// `Forms` и `CommonForms` бывают именами объектов: форму определяет хвост
    /// пути, а не первое вхождение сегмента.
    #[test]
    fn object_named_like_forms_folder_is_parsed_by_path_tail() {
        let loc = FormLocation::from_module_path(
            "base/Catalogs/Forms/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
        )
        .expect("форма справочника с именем Forms");
        assert_eq!(loc.owner_full_name, "Catalogs.Forms");
        assert_eq!(loc.form_name, "ФормаЭлемента");
        assert_eq!(
            loc.descriptor_path,
            "base/Catalogs/Forms/Forms/ФормаЭлемента/Ext/Form.xml"
        );
        let loc =
            FormLocation::from_module_path("src/Catalogs/CommonForms/Forms/ФормаСписка/Module.bsl")
                .expect("форма справочника с именем CommonForms");
        assert_eq!(loc.owner_full_name, "Catalogs.CommonForms");
        assert_eq!(loc.form_name, "ФормаСписка");
        // Общий модуль с именем `Forms` — не форма `Ext` в раскладке EDT.
        assert!(!is_form_module_path(
            "base/CommonModules/Forms/Ext/Module.bsl"
        ));
    }

    #[test]
    fn edt_form_named_ext_retains_its_descriptor() {
        for (root, owner) in [
            ("src/Catalogs/Products/Forms/Ext", "Catalogs.Products"),
            ("src/CommonForms/Ext", "CommonForms.Ext"),
            ("src/Catalogs/Bots/Forms/Ext", "Catalogs.Bots"),
            (
                "src/Catalogs/CommonModules/Forms/Ext",
                "Catalogs.CommonModules",
            ),
            (
                "src/Catalogs/HTTPServices/Forms/Ext",
                "Catalogs.HTTPServices",
            ),
            ("src/Catalogs/WebServices/Forms/Ext", "Catalogs.WebServices"),
            (
                "src/Catalogs/IntegrationServices/Forms/Ext",
                "Catalogs.IntegrationServices",
            ),
            // Проект EDT, проиндексированный от каталога `src`.
            ("Catalogs/Products/Forms/Ext", "Catalogs.Products"),
            ("Catalogs/Bots/Forms/Ext", "Catalogs.Bots"),
            (
                "Catalogs/IntegrationServices/Forms/Ext",
                "Catalogs.IntegrationServices",
            ),
            // Таблица внешнего источника данных.
            (
                "src/ExternalDataSources/Shop/Tables/Bots/Forms/Ext",
                "Tables.Bots",
            ),
            (
                "ExternalDataSources/Shop/Tables/IntegrationServices/Forms/Ext",
                "Tables.IntegrationServices",
            ),
        ] {
            let path = format!("{root}/Module.bsl");
            let loc = FormLocation::from_module_path(&path).expect("EDT form named Ext");
            assert_eq!(loc.owner_full_name, owner);
            assert_eq!(loc.form_name, "Ext");
            assert_eq!(loc.descriptor_path, format!("{root}/Form.form"));
            assert!(is_form_module_path(&path));
        }
        assert!(is_form_module_path("Forms/Ext/Module.bsl"));
        for path in [
            // Как в v1.19.12: без `src` перед папкой вида общий модуль и сервисы
            // с именем папки форм остаются модулями Конфигуратора.
            "Catalogs/CommonModules/Forms/Ext/Module.bsl",
            "Tables/HTTPServices/Forms/Ext/Module.bsl",
            "CommonModules/Forms/Ext/Module.bsl",
            "Bots/Forms/Ext/Module.bsl",
            "IntegrationServices/CommonForms/Ext/Module.bsl",
            "base/CommonModules/Forms/Ext/Module.bsl",
            "base/HTTPServices/CommonForms/Ext/Module.bsl",
            "base/WebServices/Forms/Ext/Module.bsl",
            "base/Bots/Forms/Ext/Module.bsl",
            "base/IntegrationServices/CommonForms/Ext/Module.bsl",
            "src/cf/CommonModules/Forms/Ext/Module.bsl",
            "src/cf/HTTPServices/Forms/Ext/Module.bsl",
            "src/cf/Bots/Forms/Ext/Module.bsl",
            "src/cf/IntegrationServices/Forms/Ext/Module.bsl",
        ] {
            assert!(FormLocation::from_module_path(path).is_none(), "{path}");
            assert!(!is_form_module_path(path), "{path}");
        }
    }
}
