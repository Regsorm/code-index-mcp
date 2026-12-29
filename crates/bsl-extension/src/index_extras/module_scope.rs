//! Можно ли вызвать процедуру без имени модуля.
//!
//! Голый вызов `Метод()` в модуле 1С видит только свой модуль, тот же модуль
//! основы, модуль объекта своей формы, глобальные общие модули и модули
//! приложения. Процедура с таким именем в другом месте — тёзка: обычно за ней
//! стоит функция платформы (`Состояние`, `ПолучитьМакет`).
//!
//! Признак `Global` лежит в описании общего модуля, поэтому перечень заведомо
//! неглобальных модулей хранится в `module_variable_state`. Модуль без описания
//! в перечень не входит: о нём ничего не известно, и адрес вызова остаётся.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use code_index_core::indexer::form_bin::is_bsl_module;
use rayon::prelude::*;
use rusqlite::params;

use super::*;

const CLOSED_MODULE: &str = "closed_module";
/// Значение «Тип формы» в `Form.json` и вид записи в `module_variable_state`.
const FORM_KINDS: [(char, &str); 2] = [('0', "ordinary_form"), ('1', "managed_form")];

/// Видна ли процедура модуля `target` из модуля `caller` без имени модуля.
/// Свой модуль и модуль основы проверяют правила (а) и (а2).
pub(crate) fn reachable_by_name(closed: &HashSet<String>, caller: &str, target: &str) -> bool {
    let bsl = is_bsl_module(Path::new(target));
    if !bsl || !is_bsl_module(Path::new(caller)) {
        return bsl == is_bsl_module(Path::new(caller));
    }
    if common_module_name(target).is_some() {
        return !closed.contains(target);
    }
    !belongs_to_object(target)
        || form_owner_object_module_candidates(caller)
            .iter()
            .any(|own| own == target)
}

/// Модуль объекта, формы, команды или сервиса: его процедуры зовут через объект.
fn belongs_to_object(path: &str) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    let service = |folder: &str| {
        matches!(
            folder,
            "HTTPServices" | "WebServices" | "IntegrationServices" | "Bots"
        )
    };
    crate::form_bindings::form_dir(&parts).is_some()
        || match parts.as_slice() {
            [.., folder, _, "Ext", "Module.bsl"] if service(folder) => true,
            [.., folder, _, "Module.bsl"] => service(folder),
            [.., file] => {
                file.ends_with(".obj.bsl")
                    || matches!(
                        *file,
                        "ObjectModule.bsl"
                            | "ManagerModule.bsl"
                            | "RecordSetModule.bsl"
                            | "ValueManagerModule.bsl"
                            | "CommandModule.bsl"
                            | "SessionModule.bsl"
                    )
            }
            [] => false,
        }
}

pub(crate) fn closed_modules(conn: &rusqlite::Connection) -> Result<HashSet<String>> {
    load_state(conn, CLOSED_MODULE)
}

/// Описание общего модуля: путь и признак раскладки 1C:EDT.
fn descriptor_of(module: &str) -> Option<(String, bool)> {
    let name = common_module_name(module)?;
    let dir = module.strip_suffix("/Module.bsl")?;
    let configurator = dir
        .strip_suffix("/Ext")
        .filter(|own| own.rsplit('/').next() == Some(name));
    Some(match configurator {
        Some(own) => (format!("{own}.xml"), false),
        None => (format!("{dir}/{name}.mdo"), true),
    })
}

/// Общий модуль, к которому относится файл: сам модуль или его описание.
fn module_of(path: &str) -> Option<String> {
    if common_module_name(path).is_some() {
        return Some(path.to_owned());
    }
    let module = match path.strip_suffix(".xml") {
        Some(own) => format!("{own}/Ext/Module.bsl"),
        None => {
            let (dir, name) = path.strip_suffix(".mdo")?.rsplit_once('/')?;
            (dir.rsplit('/').next() == Some(name)).then(|| format!("{dir}/Module.bsl"))?
        }
    };
    common_module_name(&module).is_some().then_some(module)
}

/// Описание модуля говорит, что он не глобальный. EDT пишет только `true`:
/// нет признака — модуль не глобальный, если он не заимствован.
fn is_closed(repo_root: &Path, module: &str) -> bool {
    let Some((descriptor, edt)) = descriptor_of(module) else {
        return false;
    };
    let Some(text) = equivalent_path(&repo_root.join(descriptor))
        .and_then(|path| crate::xml::read_text(path).ok())
    else {
        return false;
    };
    let tag = if edt { "<global>" } else { "<Global>" };
    // У заимствованного модуля EDT в блоке `<extension>` стоит `<global>Checked`.
    let own = match (
        text.split_once("<extension"),
        text.split_once("</extension>"),
    ) {
        (Some((before, _)), Some((_, after))) if edt => format!("{before}{after}"),
        _ => text.clone(),
    };
    match own.split_once(tag) {
        Some((_, rest)) => rest.split('<').next().map(str::trim) != Some("true"),
        None => edt && own.contains("CommonModule>") && !own.contains("<objectBelonging>Adopted<"),
    }
}

/// Вид формы внешней обработки по `Form.json` рядом с её модулем.
fn form_kind(repo_root: &Path, module: &str) -> Option<&'static str> {
    let dir = module.strip_suffix("/Form.obj.bsl")?;
    let path = equivalent_path(&repo_root.join(format!("{dir}/Form.json")))?;
    let text = crate::xml::read_text(path).ok()?;
    let (_, value) = text.rsplit_once("\"Тип формы\"")?;
    let value = value
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '"'))
        .chars()
        .next()?;
    FORM_KINDS
        .iter()
        .find(|(digit, _)| *digit == value)
        .map(|(_, kind)| *kind)
}

/// Обычная ли форма внешней обработки, если это сказано в её описании.
pub(crate) fn is_ordinary_by_description(
    conn: &rusqlite::Connection,
    module: &str,
) -> Result<Option<bool>> {
    let mut known = conn.prepare_cached(
        "SELECT 1 FROM module_variable_state WHERE repo = ?1 AND kind = ?2 AND key = ?3",
    )?;
    for (digit, kind) in FORM_KINDS {
        if known.exists(params![REPO_DEFAULT, kind, module])? {
            return Ok(Some(digit == '0'));
        }
    }
    Ok(None)
}

/// Обновить виды форм по файлам пачки. Возвращает модули, у которых вид сменился:
/// их вызовы через `ЭтотОбъект` пересчитываются.
pub(crate) fn refresh_form_kinds<'a>(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Result<Vec<String>> {
    let modules: BTreeSet<String> = files
        .filter_map(|path| {
            let path = rel_path(repo_root, path);
            let dir = path
                .strip_suffix("/Form.json")
                .or_else(|| path.strip_suffix("/Form.obj.bsl"))?;
            Some(format!("{dir}/Form.obj.bsl"))
        })
        .collect();
    let mut changed = Vec::new();
    for module in modules {
        let indexed = conn
            .prepare_cached("SELECT 1 FROM files WHERE path = ?1")?
            .exists([&module])?;
        let now = form_kind(repo_root, &module).filter(|_| indexed);
        let mut rows = 0;
        for (_, kind) in FORM_KINDS {
            let sql = if now == Some(kind) {
                "INSERT OR IGNORE INTO module_variable_state (repo, kind, key) VALUES (?1, ?2, ?3)"
            } else {
                "DELETE FROM module_variable_state WHERE repo = ?1 AND kind = ?2 AND key = ?3"
            };
            rows += conn.execute(sql, params![REPO_DEFAULT, kind, module])?;
        }
        if rows > 0 && indexed {
            changed.push(module);
        }
    }
    Ok(changed)
}

/// Собрать перечни заново: полный проход, до построения графа.
pub(crate) fn index_module_scope(repo_root: &Path, conn: &rusqlite::Connection) -> Result<()> {
    let paths = |pattern: &str| -> Result<Vec<String>> {
        Ok(conn
            .prepare("SELECT path FROM files WHERE language = 'bsl' AND path LIKE ?1")?
            .query_map([pattern], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let closed: HashSet<String> = paths("%/Module.bsl")?
        .into_par_iter()
        .filter(|path| is_closed(repo_root, path))
        .collect();
    let forms: Vec<(&str, String)> = paths("%/Form.obj.bsl")?
        .into_par_iter()
        .filter_map(|path| Some((form_kind(repo_root, &path)?, path)))
        .collect();
    let _ = conn.execute("ROLLBACK", []);
    let tx = conn.unchecked_transaction()?;
    save_state(&tx, CLOSED_MODULE, &closed)?;
    for (_, kind) in FORM_KINDS {
        let own = forms.iter().filter(|(k, _)| *k == kind);
        save_state(&tx, kind, &own.map(|(_, path)| path.clone()).collect())?;
    }
    tx.commit()?;
    Ok(())
}

/// Обновить перечень по файлам пачки. Возвращает модули, у которых признак
/// сменился: вызовы их процедур без имени модуля пересчитываются.
pub(crate) fn refresh_closed_modules<'a>(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Result<Vec<String>> {
    let modules: BTreeSet<String> = files
        .filter_map(|path| module_of(&rel_path(repo_root, path)))
        .collect();
    let mut changed = Vec::new();
    for module in modules {
        let indexed = conn
            .prepare_cached("SELECT 1 FROM files WHERE path = ?1")?
            .exists([&module])?;
        let sql = if indexed && is_closed(repo_root, &module) {
            "INSERT OR IGNORE INTO module_variable_state (repo, kind, key) VALUES (?1, ?2, ?3)"
        } else {
            "DELETE FROM module_variable_state WHERE repo = ?1 AND kind = ?2 AND key = ?3"
        };
        if conn.execute(sql, params![REPO_DEFAULT, CLOSED_MODULE, module])? > 0 {
            changed.push(module);
        }
    }
    Ok(changed)
}

#[test]
fn descriptor_and_module_paths_match_in_both_layouts() {
    for (module, descriptor) in [
        (
            "base/CommonModules/М/Ext/Module.bsl",
            "base/CommonModules/М.xml",
        ),
        (
            "p/src/CommonModules/М/Module.bsl",
            "p/src/CommonModules/М/М.mdo",
        ),
        (
            "p/src/CommonModules/Ext/Module.bsl",
            "p/src/CommonModules/Ext/Ext.mdo",
        ),
    ] {
        assert_eq!(descriptor_of(module).unwrap().0, descriptor);
        assert_eq!(module_of(descriptor).as_deref(), Some(module));
        assert_eq!(module_of(module).as_deref(), Some(module));
    }
    for other in [
        "base/Catalogs/М.xml",
        "p/src/Catalogs/М/М.mdo",
        "base/CommonModules/М/Ext/Module.xml",
    ] {
        assert_eq!(module_of(other), None, "{other}");
    }
}

#[test]
fn procedures_of_objects_are_not_reachable_by_name() {
    let closed = HashSet::from(["CommonModules/Закрытый/Ext/Module.bsl".to_owned()]);
    let see = |caller: &str, target: &str| reachable_by_name(&closed, caller, target);
    let caller = "Catalogs/Т/Ext/ObjectModule.bsl";
    for target in [
        "CommonModules/Закрытый/Ext/Module.bsl",
        "HTTPServices/С/Ext/Module.bsl",
        "src/WebServices/С/Module.bsl",
        "Catalogs/Д/Ext/ManagerModule.bsl",
        "Catalogs/Д/Forms/Ф/Ext/Form/Module.bsl",
        "src/Catalogs/Д/Forms/Ф/Module.bsl",
        "CommonForms/Ф/Ext/Form.bin",
        "External/О/ExternalDataProcessor.obj.bsl",
        "Ext/SessionModule.bsl",
        "tools/build.py",
    ] {
        assert!(!see(caller, target), "{target}");
    }
    for target in [
        "CommonModules/Глобальный/Ext/Module.bsl",
        "Ext/ManagedApplicationModule.bsl",
        "Ext/OrdinaryApplicationModule.bsl",
        "Ext/ExternalConnectionModule.bsl",
        "разрозненный.bsl",
    ] {
        assert!(see(caller, target), "{target}");
    }
    // Обычная форма видит процедуры своего объекта, но не чужого.
    for (form, own) in [
        (
            "Catalogs/Д/Forms/Ф/Ext/Form.bin",
            "Catalogs/Д/Ext/ObjectModule.bsl",
        ),
        (
            "External/О/Form/Ф/Form.obj.bsl",
            "External/О/ExternalDataProcessor.obj.bsl",
        ),
    ] {
        assert!(see(form, own), "{form}");
        assert!(!see(form, "Catalogs/Х/Ext/ObjectModule.bsl"), "{form}");
    }
    assert!(see("a.py", "b.py"));
}
