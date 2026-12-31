//! Справочник экспортных процедур конфигурации (`exported_procs`).
//!
//! Чтобы понять, куда ведёт вызов из изменившегося модуля, мало самого
//! модуля: в коде 1С вызов записан как `Модуль.Метод` либо просто `Метод`, и
//! адрес выводится только знанием всей конфигурации — в каком модуле имя
//! объявлено экспортным и не объявлено ли оно ещё где-то.
//!
//! Раньше это знание собиралось заново на КАЖДЫЙ пакет изменений: временные
//! таблицы строились полным перебором всех процедур с условием
//! `args LIKE '%) Экспорт%'` — экспортность нигде не хранилась, а поиск
//! подстроки индексом не ускорить. На типовой торговой конфигурации это 9,4
//! секунды на пакет независимо от того, изменился один файл или тысяча.
//!
//! Теперь справочник постоянный: собирается целиком при полном пересборе
//! графа и ведётся пофайлово при точечных обновлениях.

use std::collections::HashSet;

use anyhow::Result;
use rusqlite::params;
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Условие экспортности в тексте сигнатуры. Отдельного признака у процедуры
/// нет, поэтому экспортность определяется по ключевому слову после списка
/// параметров — так же, как это делалось во временных таблицах до появления
/// справочника.
const EXPORT_MARK: &str = "%) Экспорт%";

/// Вид модуля по его пути и данные для адресации вызова.
///
/// * `common`  — общий модуль: `.../CommonModules/<Имя>/Ext/Module.bsl`,
///   вызов вида `ОбщегоНазначения.Метод`; `owner` = имя общего модуля.
/// * `manager` — модуль менеджера: `.../<Папка>/<Объект>/[Ext/]ManagerModule.bsl`,
///   вызов вида `Справочники.Контрагенты.Метод`; `owner` = объект,
///   `folder` = папка типа. Принимаются обе раскладки — Конфигуратора (с `Ext`)
///   и 1C:EDT (без него).
/// * `other`   — прочие модули; участвуют только в проверке «это имя
///   где-нибудь экспортно» (отсев платформенного балласта).
///
/// `owner` приводится к NFC: папки, созданные на macOS, бывают в NFD, а в коде
/// имена собранные.
pub(crate) fn classify_module(path: &str) -> (&'static str, Option<String>, Option<String>) {
    if let Some(owner) = common_module_name(path) {
        return ("common", Some(owner.nfc().collect()), None);
    }
    let Some(dir) = path.strip_suffix("/ManagerModule.bsl") else {
        return ("other", None, None);
    };
    let is_folder = |folder: &str| {
        ALL_OBJECT_FOLDERS
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(folder))
    };
    let mut parts = dir.rsplit('/');
    let manager = match (parts.next(), parts.next(), parts.next()) {
        (Some("Ext"), Some(object), Some(folder)) if is_folder(folder) => Some((object, folder)),
        (Some(object), Some(folder), _) if is_folder(folder) => Some((object, folder)),
        _ => None,
    };
    match manager {
        Some((object, folder)) => (
            "manager",
            Some(object.nfc().collect()),
            Some(folder.to_owned()),
        ),
        None => ("other", None, None),
    }
}

/// Общий модуль находится в хвосте пути (Конфигуратор или EDT).
pub(crate) fn common_module_name(path: &str) -> Option<&str> {
    let mut parts = path.strip_suffix("/Module.bsl")?.rsplit('/');
    let common = |folder: &str| folder.eq_ignore_ascii_case("CommonModules");
    match (parts.next()?, parts.next()?, parts.next()) {
        ("Ext", name, Some(folder)) if common(folder) => Some(name),
        (name, folder, _) if common(folder) => Some(name),
        _ => None,
    }
}

/// Собрать справочник заново по всей конфигурации. Зовётся при полном
/// пересборе графа — там всё равно читается вся таблица процедур.
///
/// Транзакцией НЕ управляет: вызывающий уже ведёт свою, а вложенные
/// `BEGIN`/`COMMIT` в SQLite рвут её (внешний `COMMIT` потом падает с
/// «нет активной транзакции»).
pub(crate) fn rebuild_exported_procs(conn: &rusqlite::Connection) -> Result<usize> {
    let rows: Vec<(String, String)> = {
        let mut st = conn.prepare(
            "SELECT fl.path, fn.name FROM functions fn JOIN files fl ON fl.id = fn.file_id \
             WHERE fn.name IS NOT NULL AND fn.name != '' AND fn.args LIKE ?1",
        )?;
        let v = st
            .query_map(params![EXPORT_MARK], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        v
    };

    conn.execute(
        "DELETE FROM exported_procs WHERE repo = ?1",
        params![REPO_DEFAULT],
    )?;
    {
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO exported_procs (repo, path, name, kind, owner, folder) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (path, name) in &rows {
            let (kind, owner, folder) = classify_module(path);
            ins.execute(params![REPO_DEFAULT, path, name, kind, owner, folder])?;
        }
    }
    Ok(rows.len())
}

#[derive(Eq, Hash, PartialEq)]
struct Export {
    name: String,
    kind: String,
    owner: Option<String>,
    folder: Option<String>,
}

/// Что изменила правка файла в справочнике экспортных процедур.
#[derive(Default)]
pub(crate) struct ExportChanges {
    /// Квалифицированные вызовы, у которых изменилась цель.
    pub(crate) calls: HashSet<String>,
    /// Имена, ставшие или переставшие быть экспортными в этом файле.
    pub(crate) names: HashSet<String>,
    /// Модуль менеджера с подтверждённым неизменным набором экспортов.
    pub(crate) unchanged_manager: bool,
}

/// Обновить справочник по одному файлу. Для удалённого файла строк в `functions` уже нет,
/// но прежние объявления ещё можно прочитать из справочника.
pub(crate) fn update_exported_procs_for_file(
    conn: &rusqlite::Connection,
    rel_path: &str,
) -> Result<ExportChanges> {
    let (kind, owner, folder) = classify_module(rel_path);
    let current: HashSet<Export> = {
        let mut st = conn.prepare_cached(
            "SELECT fn.name FROM functions fn JOIN files fl ON fl.id = fn.file_id \
             WHERE fl.path = ?1 AND fn.name IS NOT NULL AND fn.name != '' AND fn.args LIKE ?2",
        )?;
        let rows = st.query_map(params![rel_path, EXPORT_MARK], |r| {
            Ok(Export {
                name: r.get(0)?,
                kind: kind.to_owned(),
                owner: owner.clone(),
                folder: folder.clone(),
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let previous: HashSet<Export> = {
        let mut st = conn.prepare_cached(
            "SELECT name, kind, owner, folder FROM exported_procs WHERE repo = ?1 AND path = ?2",
        )?;
        let rows = st.query_map(params![REPO_DEFAULT, rel_path], |r| {
            Ok(Export {
                name: r.get(0)?,
                kind: r.get(1)?,
                owner: r.get(2)?,
                folder: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if current == previous {
        // Пустой набор не доказывает, что файл существовал, поэтому модуль
        // менеджера без экспортов пересчитываем с запасом.
        return Ok(ExportChanges {
            unchanged_manager: kind == "manager" && !current.is_empty(),
            ..ExportChanges::default()
        });
    }

    let mut del = conn
        .prepare_cached("DELETE FROM exported_procs WHERE repo = ?1 AND path = ?2 AND name = ?3")?;
    for old in previous.difference(&current) {
        del.execute(params![REPO_DEFAULT, rel_path, old.name])?;
    }
    let mut ins = conn.prepare_cached(
        "INSERT OR IGNORE INTO exported_procs (repo, path, name, kind, owner, folder) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for new in current.difference(&previous) {
        ins.execute(params![
            REPO_DEFAULT,
            rel_path,
            new.name,
            new.kind,
            new.owner,
            new.folder
        ])?;
    }

    let mut affected = HashSet::new();
    let mut names = HashSet::new();
    let collections = crate::code_usages::collection_folder_pairs();
    for export in previous.symmetric_difference(&current) {
        names.insert(export.name.clone());
        match (
            export.kind.as_str(),
            export.owner.as_deref(),
            export.folder.as_deref(),
        ) {
            ("common", Some(owner), _) => {
                affected.insert(format!("{owner}.{}", export.name));
            }
            ("manager", Some(owner), Some(folder)) => {
                affected.extend(
                    collections
                        .iter()
                        .filter(|(_, mapped)| *mapped == folder)
                        .map(|(name, _)| format!("{name}.{owner}.{}", export.name)),
                );
            }
            _ => {}
        }
    }
    Ok(ExportChanges {
        calls: affected,
        names,
        unchanged_manager: false,
    })
}

/// Пуст ли справочник. База, проиндексированная прежней версией, справочника
/// не имеет — тогда точечный резолв не сработает и нужен полный пересбор.
pub(crate) fn exported_procs_empty(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM exported_procs WHERE repo = ?1 LIMIT 1",
        params![REPO_DEFAULT],
        |_| Ok(()),
    )
    .is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn вид_модуля_определяется_по_пути() {
        assert_eq!(
            classify_module("base/CommonModules/ОбщегоНазначения/Ext/Module.bsl"),
            ("common", Some("ОбщегоНазначения".to_string()), None)
        );
        // Раскладка 1C:EDT — без каталога Ext.
        assert_eq!(
            classify_module("src/CommonModules/ОбщегоНазначения/Module.bsl"),
            ("common", Some("ОбщегоНазначения".to_string()), None)
        );
        assert_eq!(
            classify_module("base/Catalogs/Контрагенты/Ext/ManagerModule.bsl"),
            (
                "manager",
                Some("Контрагенты".to_string()),
                Some("Catalogs".to_string())
            )
        );
        assert_eq!(
            classify_module("src/Documents/ЗаказКлиента/ManagerModule.bsl"),
            (
                "manager",
                Some("ЗаказКлиента".to_string()),
                Some("Documents".to_string())
            )
        );
        // Модуль формы — ни общий, ни менеджера.
        assert_eq!(
            classify_module("base/Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form/Module.bsl"),
            ("other", None, None)
        );
    }
}
