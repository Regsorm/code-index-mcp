//! Чьи вызовы пересчитывать, когда изменился ДРУГОЙ модуль (#163).
//!
//! Адрес вызова зависит не только от вызывающего файла: имя могло стать
//! неоднозначным, метод — появиться, исчезнуть, потерять `Экспорт`. Полный проход
//! выбирает адрес по правилам [`resolve_and_prune_edges`]; здесь для каждого
//! из них находятся вызовы, на которые правка модуля могла повлиять. Отбор с
//! запасом: точный ответ даёт само правило.

use anyhow::Result;
use code_index_core::indexer::form_bin::is_bsl_module;
use code_index_core::storage::{bsl_prefix_spellings, bsl_spellings};
use rusqlite::params;
use std::collections::{BTreeSet, HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Процедура вне пачки: `(путь файла, имя)`.
pub(crate) type Caller = (String, String);

/// Больше стольких зависимых процедур дешевле пересобрать граф целиком.
pub(crate) const MAX_DEPENDENTS: usize = 20_000;

/// Состояние модулей пачки до обновления надстройки. Снимается первым: таблицы,
/// из которых оно читается, дальше перезаписываются.
#[derive(Default)]
pub(crate) struct ModulesBefore {
    /// Имена модулей (`metadata_modules.full_name`).
    pub(crate) names: HashSet<String>,
    /// Имена процедур по файлам — как записаны.
    procs: HashMap<String, HashSet<String>>,
}

impl ModulesBefore {
    pub(crate) fn load(conn: &rusqlite::Connection, batch: &[String]) -> Result<Self> {
        let mut out = Self {
            names: module_names(conn, batch)?,
            procs: HashMap::new(),
        };
        // Функции файла ядро уже переписало. Прежний набор помнят слова процедур:
        // строка там есть у каждой процедуры, у которой из имени выделилось слово.
        let mut terms = conn.prepare(
            "SELECT proc_key FROM procedure_enrichment \
             WHERE repo = ?1 AND proc_key >= ?2 AND proc_key < ?3",
        )?;
        let mut exports =
            conn.prepare("SELECT name FROM exported_procs WHERE repo = ?1 AND path = ?2")?;
        // У кода на других языках слов нет. Прежние функции файла видны по его
        // рёбрам: кто вызывал и на кого внутри файла указывали.
        let mut callers = conn
            .prepare("SELECT caller FROM direct_edge_files WHERE repo = ?1 AND source_file = ?2")?;
        let mut callees = conn.prepare(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE repo = ?1 AND caller_proc_key >= ?2 AND caller_proc_key < ?3 \
               AND callee_proc_key IS NOT NULL",
        )?;
        for path in batch {
            let prefix = format!("{path}::");
            let mut procs = HashSet::new();
            let mut rows = terms.query(params![REPO_DEFAULT, &prefix, format!("{path}:;")])?;
            while let Some(row) = rows.next()? {
                if let Some(name) = row.get_ref(0)?.as_str()?.strip_prefix(&prefix) {
                    procs.insert(name.to_owned());
                }
            }
            let mut rows = exports.query(params![REPO_DEFAULT, path])?;
            while let Some(row) = rows.next()? {
                procs.insert(row.get(0)?);
            }
            if !is_bsl_module(std::path::Path::new(path)) {
                let mut rows = callers.query(params![REPO_DEFAULT, path])?;
                while let Some(row) = rows.next()? {
                    procs.insert(row.get(0)?);
                }
                let mut rows =
                    callees.query(params![REPO_DEFAULT, &prefix, format!("{path}:;")])?;
                while let Some(row) = rows.next()? {
                    if let Some(name) = row.get_ref(0)?.as_str()?.strip_prefix(&prefix) {
                        procs.insert(name.to_owned());
                    }
                }
            }
            out.procs.insert(path.clone(), procs);
        }
        Ok(out)
    }

    /// Добавить состояние других модулей.
    pub(crate) fn merge(&mut self, other: Self) {
        self.names.extend(other.names);
        self.procs.extend(other.procs);
    }

    fn procs_of(&self, path: &str) -> Option<&HashSet<String>> {
        self.procs.get(path)
    }
}

/// Имена процедур, появившихся или исчезнувших в файлах пачки: имя → на сколько
/// выросло число файлов с ним (в нижнем регистре).
fn definition_changes(
    conn: &rusqlite::Connection,
    batch: &[String],
    before: &ModulesBefore,
) -> Result<(HashMap<String, i64>, HashSet<String>)> {
    let mut stmt = conn.prepare(
        "SELECT p.name FROM files f JOIN functions p ON p.file_id = f.id \
         WHERE f.path = ?1 AND p.name IS NOT NULL AND p.name != ''",
    )?;
    let mut delta: HashMap<String, i64> = HashMap::new();
    let mut touched = HashSet::new();
    let empty = HashSet::new();
    for path in batch {
        let now: HashSet<String> = stmt
            .query_map([path], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let old = before.procs_of(path).unwrap_or(&empty);
        for name in now.difference(old) {
            *delta.entry(name.to_lowercase()).or_default() += 1;
            touched.insert(path.clone());
        }
        for name in old.difference(&now) {
            *delta.entry(name.to_lowercase()).or_default() -= 1;
            touched.insert(path.clone());
        }
    }
    Ok((delta, touched))
}

const COUNT_EXPORTS: &str =
    "SELECT count(*) FROM exported_procs WHERE repo = 'default' AND name = ?1";

/// Число определений имени без учёта регистра.
fn count_named(conn: &rusqlite::Connection, column: &str, sql: &str, name: &str) -> Result<i64> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut total = 0;
    for spelling in bsl_spellings(conn, column, name)? {
        total += stmt.query_row([spelling], |r| r.get::<_, i64>(0))?;
    }
    Ok(total)
}

/// Вызовы голого имени: уникальный экспорт, единственное определение, класс
/// платформенных функций и отсев. `delta` — изменение числа определений,
/// `exports` — изменение числа экспортов (в нижнем регистре).
fn bare_name_dependents(
    conn: &rusqlite::Connection,
    delta: &HashMap<String, i64>,
    exports: &HashMap<String, i64>,
    out: &mut BTreeSet<Caller>,
) -> Result<()> {
    let platform: HashSet<String> = crate::platform_globals::platform_globals_lower()
        .into_iter()
        .collect();
    let names: BTreeSet<&String> = delta.keys().chain(exports.keys()).collect();
    for name in names {
        let many = |now: i64, change: i64| now >= 2 && now - change >= 2;
        let exported = count_named(conn, "export", COUNT_EXPORTS, name)?;
        let defined = || {
            count_named(
                conn,
                "function",
                "SELECT count(DISTINCT file_id) FROM functions WHERE name = ?1",
                name,
            )
        };
        let change = delta.get(name).copied().unwrap_or_default();
        // Исход не меняется, если имя и было, и осталось неоднозначным либо его
        // единственный экспорт — прежний.
        let unchanged = match exports.get(name) {
            Some(&e) => many(exported, e) && many(defined()?, change),
            None => exported == 1 || many(defined()?, change),
        };
        if unchanged && !platform.contains(name) {
            continue;
        }
        bare_callers(conn, name, out)?;
    }
    Ok(())
}

/// Кто зовёт `name` без имени модуля. Своя процедура важнее любой чужой: такие
/// вызовы правка другого модуля не затрагивает.
fn bare_callers(conn: &rusqlite::Connection, name: &str, out: &mut BTreeSet<Caller>) -> Result<()> {
    let mut callers = conn.prepare_cached(
        "SELECT DISTINCT f.path, c.caller FROM calls c JOIN files f ON f.id = c.file_id \
         WHERE c.callee = ?1 AND c.caller IS NOT NULL AND NOT EXISTS ( \
             SELECT 1 FROM functions p WHERE p.file_id = c.file_id AND +p.name = ?1)",
    )?;
    for spelling in bsl_spellings(conn, "callee", name)? {
        let rows = callers.query_map([&spelling], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for row in rows {
            out.insert(row?);
        }
    }
    Ok(())
}

/// Вызовы `Имя.Метод` и `Модуль<Имя>.Метод`, когда общий модуль `Имя` появился или
/// исчез: от его наличия зависят отсев и правило для форм.
fn module_presence_dependents(
    conn: &rusqlite::Connection,
    batch: &[String],
    before: &ModulesBefore,
    out: &mut BTreeSet<Caller>,
) -> Result<()> {
    let mut exists = conn.prepare("SELECT 1 FROM files WHERE path = ?1")?;
    let mut callers = conn.prepare(
        "SELECT DISTINCT f.path, c.caller FROM calls c JOIN files f ON f.id = c.file_id \
         WHERE c.callee >= ?1 AND c.callee < ?2 AND c.caller IS NOT NULL",
    )?;
    for path in batch {
        let Some(owner) = common_module_name(path) else {
            continue;
        };
        let owner: String = owner.nfc().collect();
        // Перечню модулей верить нельзя: полный проход снимает его с диска и видит
        // файл, которого ядро ещё не записало, а граф строится по базе.
        let known = before.procs_of(path).is_some_and(|p| !p.is_empty());
        if known && exists.exists([path])? {
            continue;
        }
        for prefix in ["", "Модуль", "Module"] {
            let receiver = format!("{prefix}{owner}.");
            for start in bsl_prefix_spellings(conn, "callee", &receiver)? {
                // Двоичный диапазон: за точкой сразу идёт косая черта.
                let end = format!("{}/", start.trim_end_matches('.'));
                let rows =
                    callers.query_map(params![start, end], |r| Ok((r.get(0)?, r.get(1)?)))?;
                for row in rows {
                    out.insert(row?);
                }
            }
        }
    }
    Ok(())
}

/// Вызовы из форм в модуль своего объекта (правило (д)): у модуля объекта из пачки
/// изменился набор экспортных процедур.
fn form_owner_dependents(
    conn: &rusqlite::Connection,
    exports_by_file: &HashMap<String, HashSet<String>>,
    out: &mut BTreeSet<Caller>,
) -> Result<()> {
    let mut callers = conn.prepare(
        "SELECT source_file, caller, callee FROM direct_edge_files \
         WHERE repo = ?1 AND source_file >= ?2 AND source_file < ?3 AND instr(callee, '.') > 0",
    )?;
    for (path, names) in exports_by_file {
        let (dir, forms) = if let Some(dir) = path
            .strip_suffix("/Ext/ObjectModule.bsl")
            .or_else(|| path.strip_suffix("/ObjectModule.bsl"))
        {
            (dir, "Forms")
        } else if let Some(dir) = path
            .strip_suffix("/ExternalDataProcessor.obj.bsl")
            .or_else(|| path.strip_suffix("/ExternalReport.obj.bsl"))
        {
            (dir, "Form")
        } else {
            continue;
        };
        let names: HashSet<String> = names.iter().map(|name| name.to_lowercase()).collect();
        let mut rows = callers.query(params![
            REPO_DEFAULT,
            format!("{dir}/{forms}/"),
            format!("{dir}/{forms}0")
        ])?;
        while let Some(row) = rows.next()? {
            let callee = row.get_ref(2)?.as_str()?;
            if callee
                .split_once('.')
                .is_some_and(|(_, method)| names.contains(&method.to_lowercase()))
            {
                out.insert((row.get(0)?, row.get(1)?));
            }
        }
    }
    Ok(())
}

/// Зависимые процедуры вне пачки. `None` — их слишком много или правка меняет общий
/// отсев: граф надо пересобрать целиком.
///
/// `affected` — полные имена квалифицированных вызовов, чья цель изменилась
/// ([`update_exported_procs_for_file`]), `exports_by_file` — имена, у которых в
/// файле изменилась экспортность, `rescoped` — общие модули, ставшие глобальными
/// или переставшие ими быть ([`refresh_closed_modules`]).
pub(crate) fn dependents_by_rule(
    conn: &rusqlite::Connection,
    batch: &[String],
    before: &ModulesBefore,
    affected: &HashSet<String>,
    exports_by_file: &HashMap<String, HashSet<String>>,
    rescoped: &[String],
) -> Result<Option<BTreeSet<Caller>>> {
    let mut exports: HashMap<String, i64> = HashMap::new();
    let mut is_exported =
        conn.prepare("SELECT 1 FROM exported_procs WHERE repo = ?1 AND path = ?2 AND name = ?3")?;
    let balast: HashSet<String> = PLATFORM_BALAST.iter().map(|n| n.to_lowercase()).collect();
    for (path, names) in exports_by_file {
        for name in names {
            let added = is_exported.exists(params![REPO_DEFAULT, path, name])?;
            // Имя из списка платформенного балласта отсев щадит, пока оно где-либо
            // экспортное: первый и последний такой экспорт касаются всего графа.
            if balast.contains(&name.to_lowercase()) {
                let now = count_named(conn, "export", COUNT_EXPORTS, name)?;
                if now == i64::from(added) {
                    tracing::info!("экспорт «{name}» меняет отсев вызовов — граф целиком");
                    return Ok(None);
                }
            }
            *exports.entry(name.to_lowercase()).or_default() += if added { 1 } else { -1 };
        }
    }
    let mut out = BTreeSet::new();
    let (delta, _) = definition_changes(conn, batch, before)?;
    bare_name_dependents(conn, &delta, &exports, &mut out)?;
    module_presence_dependents(conn, batch, before, &mut out)?;
    form_owner_dependents(conn, exports_by_file, &mut out)?;
    let mut exported =
        conn.prepare("SELECT name FROM exported_procs WHERE repo = ?1 AND path = ?2")?;
    for module in rescoped {
        for name in exported.query_map(params![REPO_DEFAULT, module], |r| r.get::<_, String>(0))? {
            bare_callers(conn, &name?, &mut out)?;
        }
    }
    // Индекс calls(callee) находит и вызовы, отброшенные из графа ранее.
    let mut callers = conn.prepare(
        "SELECT DISTINCT f.path, c.caller FROM calls c JOIN files f ON f.id = c.file_id \
         WHERE c.callee = ?1 AND c.caller IS NOT NULL",
    )?;
    for name in affected {
        for spelling in bsl_spellings(conn, "callee", name)? {
            let rows = callers.query_map([&spelling], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for row in rows {
                out.insert(row?);
            }
        }
        if out.len() > MAX_DEPENDENTS {
            return Ok(None);
        }
    }
    let batch: HashSet<&str> = batch.iter().map(String::as_str).collect();
    out.retain(|(file, _)| !batch.contains(file.as_str()));
    Ok((out.len() <= MAX_DEPENDENTS).then_some(out))
}

/// Файлы пачки, в которых появились или исчезли процедуры.
pub(crate) fn modules_with_changed_procs(
    conn: &rusqlite::Connection,
    batch: &[String],
    before: &ModulesBefore,
) -> Result<HashSet<String>> {
    Ok(definition_changes(conn, batch, before)?.1)
}
