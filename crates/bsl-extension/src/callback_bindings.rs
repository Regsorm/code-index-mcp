//! Где код передал платформе имя процедуры: `ОписаниеОповещения` и
//! `ПодключитьОбработчикОжидания` (#251).
//!
//! Это привязка, а не вызов: в граф она не входит и на `find_path` не влияет.
//! Место ищется в полнотекстовом индексе при запросе, таблиц для этого нет.

use std::collections::HashMap;

use anyhow::Result;
use code_index_core::storage::{bsl_spellings, Storage};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use crate::index_extras::{
    callbacks, closed_modules, is_any_form, is_ordinary_form, CallbackOwner, REPO_DEFAULT,
};
use crate::tools::name_key;

/// Слова, рядом с которыми стоит имя обработчика.
const BEFORE: [&str; 5] = [
    "ОписаниеОповещения",
    "NotifyDescription",
    "CallbackDescription",
    "ПодключитьОбработчикОжидания",
    "AttachIdleHandler",
];
/// Имя, объявленное в стольких модулях, — событие платформы, а не обработчик ошибки.
const WIDESPREAD: i64 = 200;

/// Объявлено ли имя (`names` — его написания, массив JSON) в стольких модулях.
pub(crate) fn is_widespread(conn: &rusqlite::Connection, names: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT COUNT(*) FROM (SELECT 1 FROM functions \
         WHERE name IN (SELECT value FROM json_each(?1)) LIMIT ?2)",
    )?
    .query_row(params![names, WIDESPREAD + 1], |r| r.get::<_, i64>(0))
    .map(|found| found > WIDESPREAD)
}

/// Столько тел дешевле прочитать подряд, чем искать в индексе фразы: у `ЭтотОбъект`
/// и частых имён списки мест на десятки тысяч тел.
const FEW: usize = 64;
/// Обработчик ошибки стоит четвёртым, перед своим модулем: этим или общим.
const AFTER: [&str; 4] = ["ЭтотОбъект", "ЭтаФорма", "ThisObject", "ThisForm"];

/// Место, строка, вызывающая, файл определения с именем, как оно объявлено, и признак
/// обработчика ожидания.
type Found = (String, usize, String, (String, String), bool);

/// Есть ли в тексте строка `"имя"`. Без неё разбирать тело незачем, а разбор — самая
/// долгая часть поиска.
fn has_literal(body: &str, name: &str) -> bool {
    // В другом регистре и в NFD имя занимает не больше чем втрое больше байтов.
    body.split('"')
        .any(|text| text.len() <= name.len() * 3 && name_key(text) == name)
}

pub(crate) fn callback_bindings(storage: &Storage, name: &str) -> Vec<Value> {
    collect(storage, name).unwrap_or_else(|e| {
        tracing::debug!(%e, "callback bindings of {name}");
        Vec::new()
    })
}

fn collect(storage: &Storage, name: &str) -> Result<Vec<Value>> {
    let conn = storage.conn();
    let wanted = name_key(name);
    if wanted.is_empty() || wanted.contains(['.', '"', ':', '#']) {
        return Ok(Vec::new());
    }
    let spellings = bsl_spellings(conn, "function", name)?;
    if spellings.is_empty() {
        return Ok(Vec::new());
    }
    // Общие модули, где процедура экспортная.
    let mut modules: HashMap<String, Vec<(String, &str)>> = HashMap::new();
    let mut exports = conn.prepare_cached(
        "SELECT path, owner FROM exported_procs \
         WHERE repo = ?1 AND name = ?2 AND kind = 'common' AND owner IS NOT NULL",
    )?;
    for spelling in &spellings {
        let mut rows = exports.query(params![REPO_DEFAULT, spelling])?;
        while let Some(row) = rows.next()? {
            let owner = name_key(row.get_ref(1)?.as_str()?);
            let module = (row.get(0)?, spelling.as_str());
            modules.entry(owner).or_default().push(module);
        }
    }
    // Объявление в своём файле ищется у найденных мест: у имени события их тысячи.
    let mut definition = conn.prepare_cached(
        "SELECT p.name FROM functions p JOIN files f ON f.id = p.file_id \
         WHERE f.path = ?1 AND f.language = 'bsl' AND +p.name IN (SELECT value FROM json_each(?2)) \
         LIMIT 1",
    )?;
    let names = serde_json::to_string(&spellings)?;
    let mut own_name = |path: &str| -> Result<Option<String>> {
        Ok(definition
            .query_row([path, names.as_str()], |r| r.get(0))
            .optional()?)
    };
    let any = |phrases: Vec<String>| phrases.join(" OR ");
    let mut search = conn
        .prepare_cached("SELECT rowid FROM fts_functions WHERE fts_functions MATCH ?1 LIMIT ?2")?;
    let mut bodies_with = |query: &str, limit: i64| {
        search
            .query_map(params![query, limit], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
    };
    // Имя и слово в одном теле, в любом порядке: привязку ищет разбор тела.
    let words = any(BEFORE.map(|w| format!("body : {w}")).to_vec());
    let near = format!("({words}) AND body : \"{name}\"");
    // Фраза ищется для каждого модуля отдельно: чем их больше, тем выгоднее прочитать тела.
    let few = FEW + FEW / 2 * modules.len();
    let mut ids = bodies_with(&near, few as i64 + 1)?;
    if ids.len() > few {
        let before = any(BEFORE.map(|w| format!("body : \"{w} {name}\"")).to_vec());
        // Имя перед своим модулем стоит и в обычных вызовах (`Метод(ЭтотОбъект)`): таких
        // тел тысячи, а обработчик ошибки в них — только рядом с описанием оповещения.
        let own: &[&str] = if is_widespread(conn, &names)? {
            &[]
        } else {
            &AFTER
        };
        let owners = own
            .iter()
            .copied()
            .chain(modules.keys().map(String::as_str));
        let after = any(owners.map(|w| format!("body : \"{name} {w}\"")).collect());
        let query = if after.is_empty() {
            before
        } else {
            let notify = any(BEFORE[..3].iter().map(|w| format!("body : {w}")).collect());
            format!("{before} OR (({after}) AND ({notify}))")
        };
        ids = bodies_with(&query, -1)?;
    }
    let mut bodies = conn.prepare_cached(
        "SELECT fi.path, f.name, f.line_start, f.body FROM functions f \
         JOIN files fi ON fi.id = f.file_id WHERE f.id = ?1 AND fi.language = 'bsl'",
    )?;
    let mut found: Vec<Found> = Vec::new();
    let mut closed = None;
    for id in ids {
        let mut rows = bodies.query([id])?;
        let Some(row) = rows.next()? else { continue };
        let path = row.get_ref(0)?.as_str()?;
        let start: i64 = row.get(2)?;
        let body = row.get_ref(3)?.as_str()?;
        if !has_literal(body, &wanted) {
            continue;
        }
        for callback in callbacks(body) {
            if callback.procedure != wanted {
                continue;
            }
            let named = |owner: &str| match modules.get(owner).map(Vec::as_slice) {
                Some([(module, name)]) => Some((module.clone(), name.to_string())),
                _ => None,
            };
            let mut own = || own_name(path).map(|n| n.map(|name| (path.to_owned(), name)));
            let target = match &callback.owner {
                // В обычной форме `ЭтотОбъект` — не форма, а её объект.
                CallbackOwner::ThisObject if is_ordinary_form(conn, path)? => None,
                // `ЭтаФорма` вне формы — чужая форма в параметре.
                CallbackOwner::ThisForm if !is_any_form(path) => None,
                CallbackOwner::ThisObject | CallbackOwner::ThisForm => own()?,
                CallbackOwner::Named(owner) => named(owner),
            };
            // Без своей процедуры обработчик ожидания берётся из глобального модуля.
            let target = match target {
                None if callback.idle => {
                    if closed.is_none() {
                        closed = Some(closed_modules(conn)?);
                    }
                    let closed = closed.as_ref();
                    let mut global = modules
                        .values()
                        .flatten()
                        .filter(|(m, _)| closed.is_some_and(|c| !c.contains(m)));
                    global
                        .next()
                        .filter(|_| global.next().is_none())
                        .map(|(module, name)| (module.clone(), name.to_string()))
                }
                target => target,
            };
            if let Some(target) = target {
                let line = usize::try_from(start)? + callback.line;
                found.push((path.to_owned(), line, row.get(1)?, target, callback.idle));
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found
        .into_iter()
        .map(|(path, line, caller, (target, callee), idle)| {
            let by = if idle {
                "ПодключитьОбработчикОжидания"
            } else {
                "ОписаниеОповещения"
            };
            json!({
                "caller": caller,
                "kind": "callback_registration",
                "callee": callee,
                "line": line,
                "path": path,
                "registered_by": by,
                "callee_path": target,
            })
        })
        .collect())
}

#[test]
fn literal_is_found_in_any_case_and_only_whole() {
    let body = "О = Новый ОписаниеОповещения(\"ПослеВыбора\", ЭтотОбъект); // Другое()";
    assert!(has_literal(body, "послевыбора"));
    assert!(has_literal("Ждать(\"И\u{306}од\", 1)", &name_key("ЙОД")));
    for other in ["выбора", "после", "другое", "ждать"] {
        assert!(!has_literal(body, other), "{other}");
    }
}
