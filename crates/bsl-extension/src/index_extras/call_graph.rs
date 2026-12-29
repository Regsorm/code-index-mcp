//! Граф вызовов процедур 1С: сборка слоёв, резолв адресов вызываемых
//! процедур и отсев платформенного балласта.

use anyhow::Result;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::*;

// ───────────────────────── Инкрементальное обновление ─────────────────────
//
// Slice-rebuild графа вызовов и per-object/per-file апдейт XML-слоёв для
// файлов одного watcher-батча. Семантика идентична полному `run_index_extras`
// (см. тест эквивалентности в конце файла). Новых таблиц/колонок не вводит —
// все slice-функции дедуплицированы так же, как полное построение
// (`build_call_graph`), и `find_path_bsl`/`find_data_path` это не затрагивает.

/// Точечно обновить слой `direct` графа вызовов для ОДНОГО файла.
///
/// proc_call_graph дедуплицирован и не помнит источник ребра, поэтому
/// «прежние» рёбра файла берём из side-таблицы `direct_edge_files`, а
/// «текущие» — из core-таблицы `calls` (её базовый индексатор уже обновил
/// по этому файлу к моменту вызова). Трогаем только рёбра этого файла:
///   1) прежние рёбра файла, которых больше нет ни в одном файле
///      (проверка `calls` — она глобальна и актуальна), удаляем из графа;
///   2) текущие рёбра файла доинсертим (существующие отсекает UNIQUE).
///
/// Стоимость — O(рёбер одного файла), не зависит от размера графа.
pub(crate) fn update_call_graph_direct_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    abs_path: &Path,
) -> Result<()> {
    // rel-путь в формате files.path (forward slash, относительно корня репо).
    let rel = abs_path
        .strip_prefix(repo_root)
        .unwrap_or(abs_path)
        .to_string_lossy()
        .replace('\\', "/");

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;

    // Прежние рёбра файла (из side-карты).
    let old: Vec<(String, String)> = {
        let mut st = conn.prepare(
            "SELECT caller, callee FROM direct_edge_files \
             WHERE repo = ?1 AND source_file = ?2",
        )?;
        let v = st
            .query_map(params![REPO_DEFAULT, &rel], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        v
    };
    // Текущие рёбра файла (из calls; для удалённого файла — пусто, files-строки нет).
    let new: Vec<(String, String)> = {
        let mut st = conn.prepare(
            "SELECT DISTINCT c.caller, c.callee \
             FROM calls c JOIN files f ON f.id = c.file_id \
             WHERE f.path = ?1 AND c.caller IS NOT NULL AND c.callee IS NOT NULL",
        )?;
        let v = st
            .query_map(params![&rel], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        v
    };

    // Обновляем side-карту файла: снести прежние записи, записать текущие.
    conn.execute(
        "DELETE FROM direct_edge_files WHERE repo = ?1 AND source_file = ?2",
        params![REPO_DEFAULT, &rel],
    )?;
    {
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO direct_edge_files (repo, caller, callee, source_file) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (caller, callee) in &new {
            ins.execute(params![REPO_DEFAULT, caller, callee, &rel])?;
        }
    }

    // Рёбра файла снимаются ЦЕЛИКОМ — и `direct`, и `platform`; затем текущие
    // рёбра файла вставляются заново как `direct`. Ключ вызывателя привязан к
    // файлу (`<rel>::<caller>`), поэтому ребро принадлежит ровно этому файлу и
    // удаляется безусловно: прежняя проверка «файл всё ещё даёт это ребро»
    // (нужная для голых ключей, чтобы не снести ребро другого модуля) при
    // path-привязке не только лишняя, но и неверная — она удержала бы мёртвое
    // ребро файла, если одноимённую пару даёт другой модуль. И, что важнее,
    // она оставляла прежнюю пометку `platform` рядом со свежим `direct`, а
    // классификация переводит `direct` в `platform` и упирается в UNIQUE по
    // (caller, callee, call_type) — точечное обновление надстройки падало.
    {
        // По вызывающему, а не по паре: у вызова с несколькими адресами имя в графе
        // не то, что записано в коде.
        let mut del = conn.prepare(
            "DELETE FROM proc_call_graph \
             WHERE repo = ?1 AND caller_proc_key = ?2 AND call_type IN ('direct', 'platform')",
        )?;
        let callers: HashSet<&str> = old.iter().map(|e| e.0.as_str()).collect();
        for caller in callers {
            del.execute(params![REPO_DEFAULT, format!("{rel}::{caller}")])?;
        }
    }

    // Текущие рёбра файла → в граф (существующие отсекает UNIQUE без записи).
    // caller_proc_key привязан к файлу: `<rel>::<caller>` (как в build_call_graph).
    {
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO proc_call_graph \
             (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES (?1, ?2, ?3, 'direct')",
        )?;
        for (caller, callee) in &new {
            let caller_key = format!("{}::{}", rel, caller);
            ins.execute(params![REPO_DEFAULT, caller_key, callee])?;
        }
    }

    // callee_proc_key здесь НЕ резолвим: новые рёбра остаются с NULL-адресом,
    // а резолв рёбер пакета (resolve_and_prune_batch_edges) вызывающий делает
    // ОДИН раз после пофайлового цикла батча. Пофайловый резолв раньше
    // (build_common_module_methods + resolve_* + prune_* на КАЖДЫЙ .bsl) давал
    // квадратичную деградацию на bulk-батче: каждый файл заново сканировал весь
    // proc_call_graph и пересобирал tmp-карты общих модулей.
    conn.execute("COMMIT", [])?;
    // Строки на каждый файл здесь нет намеренно: на пачке в тысячи файлов она
    // раздувает журнал и ничего не добавляет — по ней всё равно смотрят итог
    // по пачке, а он печатается после цикла («граф вызовов, пофайловая часть»).
    Ok(())
}

/// Удаление одного не-direct слоя графа (`?2` — `subscription` / `form_event` /
/// `extension_override`). Условие `call_type <> 'direct'` в запросе обязательно:
/// частичный индекс `idx_pcg_call_type_nd` SQLite берёт, только если условие
/// индекса буквально есть в запросе; без него — просмотр всех рёбер графа
/// (замер на 614 тыс. рёбер: 3,3 с на холодной базе вместо 0,014 с).
pub(crate) const DELETE_CALL_LAYER_SQL: &str =
    "DELETE FROM proc_call_graph WHERE repo = ?1 AND call_type = ?2 AND call_type <> 'direct'";

/// Пересобрать слой `subscription` графа вызовов из таблицы
/// `event_subscriptions`. Идентично subscription-части `build_call_graph`.
pub(crate) fn rebuild_call_graph_subscription(conn: &rusqlite::Connection) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(DELETE_CALL_LAYER_SQL, params![REPO_DEFAULT, "subscription"])?;
    let n = conn.execute(
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT ?, 'event::' || event, handler_module || '.' || handler_proc, 'subscription' \
         FROM event_subscriptions \
         WHERE repo = ? AND handler_module != '' AND handler_proc != ''",
        params![REPO_DEFAULT, REPO_DEFAULT],
    )?;
    resolve_subscription_keys(conn)?;
    conn.execute("COMMIT", [])?;
    tracing::debug!("proc_call_graph subscription (slice-rebuild): {} рёбер", n);
    Ok(())
}

/// Пересобрать слой `form_event` графа вызовов из таблицы `metadata_forms`.
/// Идентично form_event-части `build_call_graph`.
pub(crate) fn rebuild_call_graph_form_event(conn: &rusqlite::Connection) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(DELETE_CALL_LAYER_SQL, params![REPO_DEFAULT, "form_event"])?;
    let form_count = insert_form_event_edges(conn, None)?;
    resolve_form_event_keys(conn)?;
    conn.execute("COMMIT", [])?;
    tracing::debug!(
        "proc_call_graph form_event (slice-rebuild): {} рёбер",
        form_count
    );
    Ok(())
}

/// Больше стольких форм слой дешевле пересобрать целиком.
const MAX_FORMS_POINTWISE: usize = 200;

/// Пересобрать рёбра `form_event` только перечисленных форм `(владелец, имя)`:
/// изменился их `Form.xml` или набор процедур их модуля (#163). Итог тот же, что у
/// [`rebuild_call_graph_form_event`].
pub(crate) fn refresh_form_event_edges(
    conn: &rusqlite::Connection,
    forms: &std::collections::BTreeSet<(String, String)>,
) -> Result<()> {
    if forms.is_empty() {
        return Ok(());
    }
    if forms.len() > MAX_FORMS_POINTWISE {
        return rebuild_call_graph_form_event(conn);
    }
    let _ = conn.execute("ROLLBACK", []);
    let tx = conn.unchecked_transaction()?;
    for (owner, form) in forms {
        // Двоичный диапазон: за вторым двоеточием сразу идёт точка с запятой.
        let (lo, hi) = (
            format!("form::{owner}::{form}::"),
            format!("form::{owner}::{form}:;"),
        );
        // Без унарного плюса планировщик взял бы индекс слоя целиком.
        tx.prepare_cached(
            "DELETE FROM proc_call_graph WHERE repo = ?1 AND caller_proc_key >= ?2 \
             AND caller_proc_key < ?3 AND +call_type = 'form_event'",
        )?
        .execute(params![REPO_DEFAULT, &lo, &hi])?;
        insert_form_event_edges(&tx, Some((owner, form)))?;

        let module = if owner.starts_with("CommonForms.") {
            owner.clone()
        } else {
            format!("{owner}.Form.{form}")
        };
        let mut keys: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        let mut procs = tx.prepare_cached(
            "SELECT DISTINCT fl.path, fn.name FROM metadata_modules mm \
             JOIN files fl ON fl.path = mm.code_path JOIN functions fn ON fn.file_id = fl.id \
             WHERE mm.repo = ?1 AND mm.object_name = ?2 AND mm.module_type = 'FormModule' \
               AND fn.name IS NOT NULL AND fn.name != ''",
        )?;
        let mut rows = procs.query(params![REPO_DEFAULT, &module])?;
        while let Some(row) = rows.next()? {
            let (path, name): (String, String) = (row.get(0)?, row.get(1)?);
            let key = format!("{path}::{name}");
            // Второе определение того же имени лишает его адреса.
            keys.entry(crate::tools::name_key(&name))
                .and_modify(|slot| *slot = None)
                .or_insert(Some(key));
        }
        let edges: Vec<(i64, String)> = tx
            .prepare_cached(
                "SELECT id, callee_proc_name FROM proc_call_graph \
                 WHERE repo = ?1 AND caller_proc_key >= ?2 AND caller_proc_key < ?3 \
                   AND +call_type = 'form_event' AND +callee_proc_key IS NULL \
                   AND instr(caller_proc_key, '::source=') = 0",
            )?
            .query_map(params![REPO_DEFAULT, &lo, &hi], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut update =
            tx.prepare_cached("UPDATE proc_call_graph SET callee_proc_key = ?2 WHERE id = ?1")?;
        let prefix = format!("{owner}::{form}::");
        for (id, callee) in edges {
            let handler = callee.strip_prefix(&prefix).unwrap_or_default();
            if let Some(Some(key)) = keys.get(&crate::tools::name_key(handler)) {
                update.execute(params![id, key])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Рёбра обработчиков форм: всех или одной `(владелец, имя)`.
fn insert_form_event_edges(
    conn: &rusqlite::Connection,
    only: Option<(&str, &str)>,
) -> Result<usize> {
    let rows: Vec<(String, String, String, Option<String>)> = {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT owner_full_name, form_name, handlers_json,
                    CASE WHEN source_paths_json LIKE '%/Form.form\"]'
                         THEN json_extract(source_paths_json, '$[0]') END \
             FROM metadata_forms WHERE repo = ?1{}",
            if only.is_some() {
                " AND owner_full_name = ?2 AND form_name = ?3"
            } else {
                ""
            }
        ))?;
        let mut args = vec![REPO_DEFAULT];
        args.extend(only.iter().flat_map(|(owner, form)| [*owner, *form]));
        let mapped = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        mapped
    };
    let mut form_count = 0usize;
    {
        let mut insert = conn.prepare_cached(
            "INSERT OR IGNORE INTO proc_call_graph \
             (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
             VALUES (?, ?, ?, ?, 'form_event')",
        )?;
        // Повтор процедуры с тем же именем адреса не меняет, как и в слое без
        // `source=`: иначе он пропадал бы, а набор имён модуля остался прежним.
        let mut target = conn.prepare_cached(
            "SELECT DISTINCT f.path || '::' || fn.name
             FROM files f JOIN functions fn ON f.id = fn.file_id
             WHERE f.path = ?1 AND lower(unicode_nfc(fn.name)) = ?2
             LIMIT 2",
        )?;
        for (owner, form_name, handlers_json, edt_descriptor) in rows {
            let parsed: Vec<serde_json::Value> =
                serde_json::from_str(&handlers_json).unwrap_or_default();
            for h in parsed {
                let event = h.get("event").and_then(|v| v.as_str()).unwrap_or("");
                let handler = h.get("handler").and_then(|v| v.as_str()).unwrap_or("");
                if event.is_empty() || handler.is_empty() {
                    continue;
                }
                let mut caller_key = format!("form::{owner}::{form_name}::{event}");
                let scoped = h
                    .get("source_path")
                    .and_then(|value| value.as_str())
                    .or(edt_descriptor.as_deref());
                let callee_key = if let Some(descriptor) = scoped {
                    caller_key.push_str("::source=");
                    caller_key.push_str(descriptor);
                    let module_path = if let Some(dir) = descriptor.strip_suffix("Form.form") {
                        format!("{dir}Module.bsl")
                    } else if descriptor.ends_with("/Form.bin") {
                        descriptor.to_owned()
                    } else {
                        let dir = descriptor.strip_suffix("Form.xml").unwrap_or(descriptor);
                        format!("{dir}Form/Module.bsl")
                    };
                    let mut keys =
                        target.query(params![module_path, crate::tools::name_key(handler)])?;
                    let key = keys
                        .next()?
                        .map(|row| row.get::<_, String>(0))
                        .transpose()?;
                    if keys.next()?.is_none() {
                        key
                    } else {
                        None
                    }
                } else {
                    None
                };
                let callee_name = format!("{}::{}::{}", owner, form_name, handler);
                insert.execute(params![REPO_DEFAULT, caller_key, callee_name, callee_key])?;
                form_count += 1;
            }
        }
    }
    Ok(form_count)
}

/// Слой `extension_override` из `functions.override_*`. Выборка идёт по частичному
/// индексу `idx_functions_override` (условие `override_type IS NOT NULL`), а не
/// просмотром всех функций конфигурации.
pub(crate) const EXTENSION_OVERRIDE_INSERT_SQL: &str = "INSERT OR IGNORE INTO proc_call_graph \
     (repo, caller_proc_key, callee_proc_name, call_type) \
     SELECT ?, f.override_target, f.name, 'extension_override' \
     FROM functions f \
     WHERE f.override_type IS NOT NULL AND f.override_target IS NOT NULL \
       AND f.override_target != '' AND f.name != ''";

/// Построить граф вызовов из заполненных metadata_forms,
/// event_subscriptions и core-таблицы `calls`. Удаляет старые ребра
/// этого репо и вставляет свежие — идемпотентно.
/// Полный пересбор слоя `extension_override` из `functions.override_*`.
/// Идентично subscription-/form_event-частям `build_call_graph`. Вызывается
/// инкрементально при изменении `.bsl` — override-данные живут в `functions`,
/// которую core-индексатор обновляет на правку модуля расширения.
pub(crate) fn rebuild_call_graph_extension_override(conn: &rusqlite::Connection) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        DELETE_CALL_LAYER_SQL,
        params![REPO_DEFAULT, "extension_override"],
    )?;
    conn.execute(EXTENSION_OVERRIDE_INSERT_SQL, params![REPO_DEFAULT])?;
    resolve_extension_override_keys(conn)?;
    resolve_proceed_call_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Этап 4f для слоя `form_event`: адрес обработчика — процедура модуля формы.
///
/// Синтетический `callee_proc_name` этого слоя — `<владелец>::<форма>::<обработчик>`,
/// а модуль формы лежит в `metadata_modules` под `object_name =
/// '<владелец>.Form.<форма>'` или `'CommonForms.<форма>'`. Карта строится один раз:
/// поштучный разбор строки на три части в SQL был бы и нечитаем, и дорог.
///
/// Правило «пустой адрес лучше ложного»: если имени в файле соответствует
/// больше одной процедуры, ребро остаётся без адреса. Регистр имени обработчика
/// не важен: в описании формы и в модуле он бывает разным.
fn resolve_form_event_keys(conn: &rusqlite::Connection) -> Result<()> {
    let t = std::time::Instant::now();
    conn.execute_batch(
        r#"
        DROP TABLE IF EXISTS tmp_nd_form;
        CREATE TEMP TABLE tmp_nd_form AS
        SELECT callee_name, MIN(callee_key) AS callee_key FROM (
            SELECT lower(unicode_nfc(CASE WHEN mm.object_name GLOB 'CommonForms.*'
                        THEN mm.object_name || '::' || substr(mm.object_name, length('CommonForms.') + 1)
                        ELSE substr(mm.object_name, 1, instr(mm.object_name, '.Form.') - 1) || '::' ||
                             substr(mm.object_name, instr(mm.object_name, '.Form.') + 6)
                   END || '::' || fn.name)) AS callee_name,
                   fl.path || '::' || fn.name AS callee_key
            FROM metadata_modules mm
            JOIN files fl ON fl.path = mm.code_path
            JOIN functions fn ON fn.file_id = fl.id
            WHERE mm.module_type = 'FormModule'
              AND (instr(mm.object_name, '.Form.') > 0 OR mm.object_name GLOB 'CommonForms.*')
              AND fn.name IS NOT NULL AND fn.name != ''
        ) GROUP BY callee_name HAVING COUNT(DISTINCT callee_key) = 1;
        CREATE INDEX IF NOT EXISTS tmp_nd_form_idx ON tmp_nd_form(callee_name);
        UPDATE proc_call_graph
        SET callee_proc_key = (
            SELECT k.callee_key FROM tmp_nd_form k
            WHERE k.callee_name = lower(unicode_nfc(proc_call_graph.callee_proc_name)) LIMIT 1)
        WHERE call_type = 'form_event' AND call_type <> 'direct' AND callee_proc_key IS NULL
          AND instr(caller_proc_key, '::source=') = 0;
        DROP TABLE IF EXISTS tmp_nd_form;
        "#,
    )?;
    tracing::debug!("резолв form_event: {} мс", t.elapsed().as_millis());
    Ok(())
}

/// Этап 4f для слоя `subscription`: адрес обработчика — процедура общего модуля.
///
/// Источник адреса — сама строка подписки (`handler_module` + `handler_proc`).
/// Имя модуля приходится приводить: в подписке оно записано как
/// `CommonModule.Имя` (модуль общего назначения) либо, если обработчик лежит
/// в модуле объекта/менеджера, вообще без префикса; в `metadata_modules` общий
/// модуль значится как `CommonModules.Имя`. Поэтому префикс снимается, а не
/// подставляется вслепую: без этого ветка с префиксом не находила модуль.
///
/// Регистр имени процедуры не важен, но этот шаг идёт при каждой правке модуля, поэтому
/// сначала имя ищется по индексу как записано. Все процедуры модуля читаются, только
/// если такого нет или у модуля несколько файлов (основа и расширение).
fn resolve_subscription_keys(conn: &rusqlite::Connection) -> Result<()> {
    use crate::tools::name_key;
    let t = std::time::Instant::now();
    /// Обработчик: как его имя записано в подписках и рёбра `(вызывающий, имя вызова)`.
    #[derive(Default)]
    struct Handler {
        spellings: BTreeSet<String>,
        edges: BTreeSet<(String, String)>,
    }
    // Модуль → обработчик в нижнем регистре.
    let mut modules: BTreeMap<String, HashMap<String, Handler>> = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT event, handler_module, handler_proc FROM event_subscriptions \
         WHERE handler_module <> '' AND handler_proc <> ''",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (event, module, method): (String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        const PREFIX: &str = "CommonModule.";
        let name = match module.get(..PREFIX.len()) {
            Some(start) if start.eq_ignore_ascii_case(PREFIX) => &module[PREFIX.len()..],
            _ => module.as_str(),
        };
        let handler = modules
            .entry(format!("CommonModules.{name}"))
            .or_default()
            .entry(name_key(&method))
            .or_default();
        handler
            .edges
            .insert((format!("event::{event}"), format!("{module}.{method}")));
        handler.spellings.insert(method);
    }
    let mut files = conn.prepare(
        "SELECT DISTINCT fl.id, fl.path FROM metadata_modules mm \
         JOIN files fl ON fl.path = mm.code_path \
         WHERE mm.repo = ?1 AND mm.object_name = ?2 AND mm.module_type = 'Module'",
    )?;
    let mut exact = conn.prepare("SELECT 1 FROM functions WHERE name = ?1 AND file_id = ?2")?;
    let mut procs = conn.prepare("SELECT name FROM functions WHERE file_id = ?1")?;
    let mut targets: BTreeMap<&(String, String), BTreeSet<String>> = BTreeMap::new();
    for (module, handlers) in &modules {
        let files: Vec<(i64, String)> = files
            .query_map(params![REPO_DEFAULT, module], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut left: HashMap<&str, &Handler> = HashMap::new();
        for (key, handler) in handlers {
            if let [(id, path)] = files.as_slice() {
                let mut found = None;
                for name in &handler.spellings {
                    if exact.exists(params![name, id])? {
                        found = Some(format!("{path}::{name}"));
                        break;
                    }
                }
                if let Some(target) = found {
                    for edge in &handler.edges {
                        targets.entry(edge).or_default().insert(target.clone());
                    }
                    continue;
                }
            }
            left.insert(key, handler);
        }
        if left.is_empty() {
            continue;
        }
        for (id, path) in &files {
            let mut rows = procs.query([id])?;
            while let Some(row) = rows.next()? {
                let name = row.get_ref(0)?.as_str()?;
                let Some(handler) = left.get(name_key(name).as_str()) else {
                    continue;
                };
                for edge in &handler.edges {
                    targets
                        .entry(edge)
                        .or_default()
                        .insert(format!("{path}::{name}"));
                }
            }
        }
    }
    let mut update = conn.prepare(
        "UPDATE proc_call_graph SET callee_proc_key = ?4 \
         WHERE repo = ?1 AND caller_proc_key = ?2 AND callee_proc_name = ?3 \
           AND call_type = 'subscription' AND callee_proc_key IS NULL",
    )?;
    for ((caller, callee), keys) in targets {
        // Несколько процедур с этим именем — пустой адрес лучше ложного.
        if let (Some(key), 1) = (keys.first(), keys.len()) {
            update.execute(params![REPO_DEFAULT, caller, callee, key])?;
        }
    }
    tracing::debug!("резолв subscription: {} мс", t.elapsed().as_millis());
    Ok(())
}

/// Этап 4f для слоя `extension_override`: адрес перехватчика.
///
/// Адрес перехватчика однозначен по построению — ребро и берётся из строки
/// `functions` с непустым `override_type`. Группировка с `HAVING` нужна на
/// случай одноимённых перехватчиков в разных расширениях: там адрес не
/// выводится, и ребро остаётся без него.
fn resolve_extension_override_keys(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        DROP TABLE IF EXISTS tmp_nd_ovr;
        CREATE TEMP TABLE tmp_nd_ovr AS
        SELECT f.name AS callee_name, MIN(fl.path || '::' || f.name) AS callee_key
        FROM functions f
        JOIN files fl ON fl.id = f.file_id
        WHERE f.override_type IS NOT NULL AND f.name IS NOT NULL AND f.name != ''
        GROUP BY f.name HAVING COUNT(DISTINCT fl.path || '::' || f.name) = 1;
        CREATE INDEX IF NOT EXISTS tmp_nd_ovr_idx ON tmp_nd_ovr(callee_name);
        UPDATE proc_call_graph
        SET callee_proc_key = (
            SELECT k.callee_key FROM tmp_nd_ovr k
            WHERE k.callee_name = proc_call_graph.callee_proc_name LIMIT 1)
         -- SQLite requires the partial-index predicate to appear in the query.
         WHERE call_type = 'extension_override' AND call_type <> 'direct'
           AND callee_proc_key IS NULL;
        DROP TABLE IF EXISTS tmp_nd_ovr;
        "#,
    )?;
    Ok(())
}

/// Адрес `ПродолжитьВызов` в перехватчике `&Вместо`: исходный метод
/// ([`override_origin`](crate::declarative_bindings::override_origin)).
///
/// Проверяются все перехватчики, а не только из пачки: адрес зависит и от модуля
/// основной конфигурации, который правят отдельно от расширения. Прежний адрес
/// снимается, если метод больше не определяется. Транзакцией не управляет.
pub(crate) fn resolve_proceed_call_keys(conn: &rusqlite::Connection) -> Result<()> {
    use code_index_core::parser::bsl::is_proceed_call;

    let t = std::time::Instant::now();
    let interceptors = conn
        .prepare(
            "SELECT DISTINCT fl.path, f.name FROM functions f JOIN files fl ON fl.id = f.file_id \
             WHERE f.override_type IS NOT NULL AND f.override_type = 'Вместо'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    let mut edges_of = conn.prepare(
        "SELECT callee_proc_name, callee_proc_key FROM proc_call_graph \
         WHERE repo = ?1 AND caller_proc_key = ?2 AND call_type = 'direct'",
    )?;
    let mut definitions = conn.prepare(
        "SELECT f.override_type, f.override_target FROM files fl \
         CROSS JOIN functions f ON f.file_id = fl.id WHERE fl.path = ?1 AND +f.name = ?2",
    )?;
    let mut update = conn.prepare(
        "UPDATE proc_call_graph SET callee_proc_key = ?4 \
         WHERE repo = ?1 AND caller_proc_key = ?2 AND callee_proc_name = ?3 \
           AND call_type = 'direct'",
    )?;
    for (path, name) in interceptors {
        let caller = format!("{path}::{name}");
        let mut edges = edges_of
            .query_map(params![REPO_DEFAULT, caller], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(String, Option<String>)>>>()?;
        edges.retain(|(callee, _)| is_proceed_call(callee));
        if edges.is_empty() {
            continue;
        }
        // У процедур с одним ключом (ветки `#Если`) цель должна совпадать.
        let targets = definitions
            .query_map(params![path, name], |r| {
                let around = r.get::<_, Option<String>>(0)?.as_deref() == Some("Вместо");
                let target: Option<String> = r.get(1)?;
                Ok(target
                    .filter(|_| around)
                    .map(|t| crate::tools::name_key(&t)))
            })?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        let mut targets = targets.into_iter();
        let origin = match (targets.next(), targets.next()) {
            (Some(Some(target)), None) => {
                crate::declarative_bindings::override_origin(conn, &path, &target)?
            }
            _ => None,
        };
        let key = origin.map(|(path, name)| format!("{path}::{name}"));
        for (callee, current) in edges {
            // Адрес процедуры с именем самого вызова поставили другие правила.
            let foreign = current
                .as_deref()
                .and_then(|k| k.rsplit_once("::"))
                .is_some_and(|(_, name)| is_proceed_call(name));
            if current != key && !(key.is_none() && foreign) {
                update.execute(params![REPO_DEFAULT, caller, callee, key])?;
            }
        }
    }
    tracing::debug!("резолв ПродолжитьВызов: {} мс", t.elapsed().as_millis());
    Ok(())
}

/// Этап 4f целиком: адресовать все не-direct слои графа. Вызывается полным
/// пересбором; точечный пересбор слоя зовёт только свою часть.
pub(crate) fn resolve_non_direct_callee_keys(conn: &rusqlite::Connection) -> Result<()> {
    let t = std::time::Instant::now();
    resolve_form_event_keys(conn)?;
    resolve_subscription_keys(conn)?;
    resolve_extension_override_keys(conn)?;
    let left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type <> 'direct' AND callee_proc_key IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    tracing::debug!(
        "резолв не-direct слоёв: {} мс, осталось без адреса {}",
        t.elapsed().as_millis(),
        left
    );
    Ok(())
}

/// Вторичные индексы таблиц графа — те же, что заводит расширение схемы.
///
/// На полном пересборе снимаются перед заливкой и поднимаются после неё. Ключи
/// рёбер приходят вперемешку, поэтому вставка миллиона строк при живых индексах
/// правит их деревья в случайных местах — на дешёвом накопителе это самая
/// дорогая работа из возможных. Построение заново идёт одним проходом с
/// сортировкой. Список обязан совпадать со `schema.rs`: расходятся — после
/// пересбора часть индексов не вернётся, и выдача просядет молча.
const GRAPH_INDEX_NAMES: &[&str] = &[
    "idx_pcg_caller",
    "idx_pcg_call_type_nd",
    "idx_pcg_callee_key",
    "idx_def_source",
];

const GRAPH_INDEX_DDL: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_pcg_caller ON proc_call_graph(repo, caller_proc_key);",
    // Частичный — см. комментарий в schema.rs: тип ребра нужен только не-direct
    // слоям, а direct-рёбра (миллионы) в индекс не попадают.
    "CREATE INDEX IF NOT EXISTS idx_pcg_call_type_nd ON proc_call_graph(repo, call_type) WHERE call_type <> 'direct';",
    // Частичный — см. комментарий в schema.rs: полный планировщик брал для `IS NULL`.
    "CREATE INDEX IF NOT EXISTS idx_pcg_callee_key ON proc_call_graph(repo, callee_proc_key) WHERE callee_proc_key IS NOT NULL;",
    "CREATE INDEX IF NOT EXISTS idx_def_source ON direct_edge_files(repo, source_file);",
];

pub(crate) fn build_call_graph(conn: &rusqlite::Connection) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки

    // Снимаем вне транзакции: DDL внутри неё сложил бы страницы удаляемых
    // деревьев в тот же журнал, от роста которого мы и уходим. Обрыв между
    // снятием и подъёмом оставляет таблицу без вторичных индексов — данные
    // целы, а сами индексы вернёт ближайшее открытие базы (расширение схемы
    // создаёт их с `IF NOT EXISTS`).
    for name in GRAPH_INDEX_NAMES {
        conn.execute_batch(&format!("DROP INDEX IF EXISTS {name};"))?;
    }

    conn.execute("BEGIN", [])?;
    let t_step = std::time::Instant::now();
    conn.execute(
        "DELETE FROM proc_call_graph WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    tracing::debug!(
        "удаление прежних рёбер — {} мс",
        t_step.elapsed().as_millis()
    );

    // ── direct: из core::calls ────────────────────────────────────────
    // Таблица `calls` core содержит ребра «caller имя → callee имя»
    // на уровне исходников. Преобразуем в proc_call_graph с типом
    // `direct`. caller_proc_key — стабильный ключ вызывателя в формате
    // `<rel_path>::<caller>` (через JOIN calls ⋈ files): тот же формат,
    // что у procedure_enrichment.proc_key, что даёт джойн граф↔термы и
    // разводит одноимённые процедуры из разных модулей (две
    // `ОбработкаПроведения` больше не схлопываются в одну строку).
    // callee_proc_name остаётся сырым именем; callee_proc_key (адрес
    // цели) заполняет резолвер на этапе 4e.
    //
    // Рёбра собираются, адресуются и отсеиваются в памяти (`edge_rules`), в
    // базу идут уже готовые: больше половины отсев выбрасывает, и прежде каждое
    // сначала вставлялось, а потом удалялось.
    let t_step = std::time::Instant::now();
    let mut edges = load_all_edges(conn)?;
    tracing::debug!(
        "выборка рёбер из вызовов: {} за {} мс",
        edges.len(),
        t_step.elapsed().as_millis()
    );

    // Побочная таблица источников рёбер: строк столько же, сколько рёбер до
    // отсева.
    let t_step = std::time::Instant::now();
    conn.execute(
        "DELETE FROM direct_edge_files WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let def_count = store_edge_sources(conn, &edges)?;
    tracing::debug!(
        "таблица источников рёбер: {} строк за {} мс",
        def_count,
        t_step.elapsed().as_millis()
    );

    // ── subscription: event_subscriptions → ребро ────────────────────
    // caller_proc_key для подписок — это «виртуальный триггер» вида
    // `<source>::<event>`, например `cfg:DocumentRef.Реализация::ПриЗаписи`.
    // Это не реальная процедура, а событие платформы — но в графе оно
    // занимает позицию вызывателя. callee — `<handler_module>.<handler_proc>`.
    let subscription_count = conn.execute(
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT \
            ?, \
            'event::' || event, \
            handler_module || '.' || handler_proc, \
            'subscription' \
         FROM event_subscriptions \
         WHERE repo = ? AND handler_module != '' AND handler_proc != ''",
        params![REPO_DEFAULT, REPO_DEFAULT],
    )?;

    let form_count = insert_form_event_edges(conn, None)?;

    // ── extension_override: перехваты расширений (&Перед/&После/&Вместо) ──
    // Данные уже в functions.override_type/override_target (заполняет парсер
    // bsl::extract_override_info при core-индексации) — отдельный парсер CFE НЕ
    // нужен. Ребро: вызов БАЗОВОГО метода (override_target) достигает
    // реализации-перехватчика (имя функции-перехватчика). По голому имени — как
    // direct-рёбра (общий предел резолва, этап 4e). Так `find_path_bsl` проходит
    // «сквозь &Вместо»: путь до базового метода продолжается в перехватчик.
    let override_count = conn.execute(
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT ?, f.override_target, f.name, 'extension_override' \
         FROM functions f \
         WHERE f.override_type IS NOT NULL AND f.override_target IS NOT NULL \
           AND f.override_target != '' AND f.name != ''",
        params![REPO_DEFAULT],
    )?;

    // ── этап 4f: адреса не-direct слоёв ──────────────────────────────
    // Три слоя выше собраны голыми именами (как `direct` до 4e); их адреса
    // выводятся из данных, которые уже лежат в базе, — см. комментарии к
    // `resolve_*_keys`. Правило то же: пустой адрес лучше ложного.
    //
    // Место выбрано намеренно ДО вставки direct-рёбер: в таблице сейчас только
    // не-direct слои (десятки тысяч строк), а индексы графа на время полного
    // пересбора сняты — после вставки миллиона direct-рёбер те же три UPDATE
    // шли бы полным сканом по большой таблице.
    resolve_non_direct_callee_keys(conn)?;

    // ── этап 4e + 4e-D + 4e-prune: резолв callee_proc_key + отсев балласта ──
    // Правила те же, что у инкремента (`resolve_and_prune_batch_edges`) →
    // идентичность full↔incremental. Справочник экспортных процедур собирается
    // заново: при точечном обновлении его ведёт пофайловый путь.
    let t_step = std::time::Instant::now();
    let n = rebuild_exported_procs(conn)?;
    tracing::debug!(
        "справочник экспортных процедур: {} строк за {} мс",
        n,
        t_step.elapsed().as_millis()
    );
    rebuild_module_variable_index(conn)?;
    resolve_and_prune_edges(conn, EdgeScope::All, &mut edges)?;
    mark_module_receivers_current(conn)?;

    // Выжившие рёбра — в граф, в порядке его ключа уникальности: строки ложатся
    // в дерево по возрастанию, и страниц переписывается меньше.
    let t_step = std::time::Instant::now();
    let direct_count = store_all_edges(conn, &edges)?;
    drop(edges);
    resolve_proceed_call_keys(conn)?;
    tracing::debug!(
        "перенос выживших рёбер в граф: {} строк за {} мс",
        direct_count,
        t_step.elapsed().as_millis()
    );

    let t_step = std::time::Instant::now();
    conn.execute("COMMIT", [])?;
    tracing::debug!("фиксация — {} мс", t_step.elapsed().as_millis());

    // Индексы обратно — уже по готовому набору рёбер, одним проходом на каждый.
    let idx_started = std::time::Instant::now();
    for ddl in GRAPH_INDEX_DDL {
        conn.execute_batch(ddl)?;
    }
    tracing::debug!(
        "индексы графа подняты заново за {} мс",
        idx_started.elapsed().as_millis()
    );

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        (direct_count + subscription_count + form_count + override_count) as u64,
        "ребро",
        "ребра",
        "рёбер",
    ));
    // Число рёбер слоя `direct` — то, что осталось ПОСЛЕ отсева балласта:
    // вставляются теперь только выжившие. Прежде здесь стояло число вставленных
    // до отсева, и итог расходился с содержимым таблицы вдвое.
    tracing::info!(
        "proc_call_graph: {} direct + {} subscription + {} form_event + {} extension_override ребер",
        direct_count,
        subscription_count,
        form_count,
        override_count
    );

    // Этап 4f закрыт: `form_event`, `subscription` и `extension_override`
    // получают адрес цели (`resolve_non_direct_callee_keys`).
    // TODO(этап 4g): external_assignment — runtime-анализ переменных
    // неопределённого типа. Опционально, очень дорогая фича.

    Ok(())
}

/// Область резолва: весь граф или только рёбра файлов текущего пакета.
///
/// Рёбра, которые не удалось адресовать однозначно, остаются с пустым адресом
/// навсегда (неоднозначные и платформенные вызовы) — поэтому проход «по всем
/// неадресованным рёбрам» на большой конфигурации каждый раз перебирает одно и
/// то же. При точечном обновлении трогаем только рёбра изменённых файлов.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EdgeScope {
    /// Весь граф репозитория (полный пересбор).
    All,
    /// Только файлы пакета — их пути лежат во временной таблице
    /// `tmp_pcg_scope`, которую готовит [`create_batch_scope`], — и процедуры
    /// других файлов, которые добавляет [`extend_batch_scope`].
    Batch,
}

/// Сложить пути файлов пакета во временную таблицу — по ней ограничивается
/// область резолва. Пути — в формате `files.path` (относительные, через `/`).
pub(crate) fn create_batch_scope(conn: &rusqlite::Connection, paths: &[String]) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_scope; CREATE TEMP TABLE tmp_pcg_scope(path TEXT PRIMARY KEY);",
    )?;
    {
        let mut ins = conn.prepare("INSERT OR IGNORE INTO tmp_pcg_scope(path) VALUES (?1)")?;
        for p in paths {
            ins.execute(params![p])?;
        }
    }
    // Ключи вызывателей этих файлов. Берутся из побочной таблицы рёбер, где
    // источник ребра записан явно, — по ней ключ находится сразу, без разбора
    // пути из самого ключа.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_keys; CREATE TEMP TABLE tmp_pcg_keys(key TEXT PRIMARY KEY);",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO tmp_pcg_keys(key) \
         SELECT DISTINCT source_file || '::' || caller FROM direct_edge_files \
         WHERE repo = ?1 AND source_file IN (SELECT path FROM tmp_pcg_scope)",
        params![REPO_DEFAULT],
    )?;
    Ok(())
}

/// Рёбра процедур `(путь, имя)` заново из `direct_edge_files`, с пустым адресом
/// и вместе с теми, что убрал отсев, — как [`update_call_graph_direct_for_file`]
/// для файла, но только для этих процедур. Транзакцией не управляет.
pub(crate) fn reset_direct_edges_of_callers(
    conn: &rusqlite::Connection,
    callers: &[(String, String)],
) -> Result<()> {
    let mut del = conn.prepare(
        "DELETE FROM proc_call_graph \
         WHERE repo = ?1 AND caller_proc_key = ?2 AND call_type IN ('direct', 'platform')",
    )?;
    let mut ins = conn.prepare(reset_edges_sql(conn)?)?;
    for (file, caller) in callers {
        let key = format!("{file}::{caller}");
        del.execute(params![REPO_DEFAULT, key])?;
        ins.execute(params![REPO_DEFAULT, key, file, caller])?;
    }
    Ok(())
}

/// Запрос рёбер процедуры для [`reset_direct_edges_of_callers`]. Рёбра берутся
/// по файлу: у файла их десятки, а у типового имени процедуры
/// (`ПриСозданииНаСервере`) — сотни тысяч по всей конфигурации. Без подсказки
/// планировщик выбирает покрывающий индекс `(repo, caller, …)` и на таких
/// именах читает их все: средняя селективность из `ANALYZE` перекос не видит, а
/// без статистики ни один индекс не выигрывает явно. Полный пересбор графа
/// снимает `idx_def_source` на время работы (при обрыве — до следующего
/// открытия базы); без индекса запрос с `INDEXED BY` падал бы, тогда отбор по
/// имени, как раньше.
pub(crate) fn reset_edges_sql(conn: &rusqlite::Connection) -> Result<&'static str> {
    let by_file: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_def_source'",
        [],
        |r| r.get(0),
    )?;
    Ok(if by_file > 0 {
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT ?1, ?2, callee, 'direct' FROM direct_edge_files INDEXED BY idx_def_source \
         WHERE repo = ?1 AND source_file = ?3 AND caller = ?4"
    } else {
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT ?1, ?2, callee, 'direct' FROM direct_edge_files \
         WHERE repo = ?1 AND source_file = ?3 AND caller = ?4"
    })
}

/// Добавить к области пакета процедуры `(путь, имя)` из других файлов: их
/// ключи — к рёбрам области, пути — к файлам области (по ним правило (д) ищет
/// модуль объекта формы). Прочие процедуры этих файлов в область не входят.
pub(crate) fn extend_batch_scope(
    conn: &rusqlite::Connection,
    callers: &[(String, String)],
) -> Result<()> {
    let mut path = conn.prepare("INSERT OR IGNORE INTO tmp_pcg_scope(path) VALUES (?1)")?;
    let mut key = conn.prepare("INSERT OR IGNORE INTO tmp_pcg_keys(key) VALUES (?1)")?;
    for (file, caller) in callers {
        path.execute(params![file])?;
        key.execute(params![format!("{file}::{caller}")])?;
    }
    Ok(())
}

/// Убрать временные таблицы области.
pub(crate) fn drop_batch_scope(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pcg_scope; DROP TABLE IF EXISTS tmp_pcg_keys;")?;
    Ok(())
}

/// Имена-«балласт»: методы коллекций/объектов/запросов/выборок и глобальные
/// функции платформы, чья цель лежит ВНЕ кода конфигурации. Ядро стирает
/// приёмник вызова (`Коллекция.Добавить` → `Добавить`), поэтому такие рёбра
/// ведут «в никуда» (callee_proc_key не резолвится) и составляют ~⅓ графа.
/// Список курируемый и намеренно консервативный: имена методов БСП/общих
/// модулей (`ЗначениеРеквизитаОбъекта`, `ПодсистемаСуществует`,
/// `СообщитьПользователю`, `КодОсновногоЯзыка`…) сюда НЕ входят — они резолвятся
/// в реальные процедуры. Дополнительная страховка от коллизий имён — в
/// `prune_unresolved` удаляются только рёбра с `callee_proc_key IS NULL`.
pub(crate) const PLATFORM_BALAST: &[&str] = &[
    // методы коллекций / объектов / запросов / выборок (приёмник стёрт ядром)
    "Вставить",
    "Добавить",
    "Количество",
    "Найти",
    "Выбрать",
    "Следующий",
    "Получить",
    "Выгрузить",
    "ВыгрузитьКолонку",
    "Записать",
    "НайтиСтроки",
    "Очистить",
    "Удалить",
    "Закрыть",
    "ПолучитьОбъект",
    "Прочитать",
    "Установить",
    "ПолучитьЭлементы",
    "НайтиПоИдентификатору",
    "Свойство",
    "Метаданные",
    "ПолноеИмя",
    "УникальныйИдентификатор",
    "ПустаяСсылка",
    "СоздатьНаборЗаписей",
    // глобальные функции / процедуры платформы
    "ЗначениеЗаполнено",
    "НСтр",
    "Тип",
    "ТипЗнч",
    "Выполнить",
    "СтрЗаменить",
    "СтрШаблон",
    "ПодставитьПараметрыВСтроку",
    "Строка",
    "СокрЛП",
    "СтрСоединить",
    "СтрНайти",
    "СтрДлина",
    "Лев",
    "Сред",
    "Прав",
    "Формат",
    "ТекущаяДатаСеанса",
    "ПредопределенноеЗначение",
    "ОткрытьФорму",
    "Сообщить",
    "УстановитьПривилегированныйРежим",
    "ПолучитьФункциональнуюОпцию",
    "ЗаписьЖурналаРегистрации",
    "НачатьТранзакцию",
    "ЗафиксироватьТранзакцию",
    "ОтменитьТранзакцию",
    "ОчиститьСообщения",
    "ИнформацияОбОшибке",
    "ПодробноеПредставлениеОшибки",
    "ПоместитьВоВременноеХранилище",
    "ПолучитьИзВременногоХранилища",
    "ВыполнитьОбработкуОповещения",
    "ОбщийМодуль",
    "ЗаполнитьЗначенияСвойств",
    "УстановитьПараметр",
    "ОписаниеОповещения",
    "ОписаниеТипов",
    "ПустаяСтрока",
    // конструкторы типов (Новый X — ядро пишет callee = имя типа)
    "Структура",
    "Массив",
    "Запрос",
    "Соответствие",
    "ТаблицаЗначений",
    "СписокЗначений",
    // английский вариант языка: пары к именам выше по синтакс-помощнику 8.3.24
    // (`ОписаниеОповещения` / `ВыполнитьОбработкуОповещения` — оба написания платформы:
    // `CallbackDescription` / `RunCallback` и прежние `NotifyDescription` /
    // `ExecuteNotifyProcessing`)
    "Insert",
    "Add",
    "Count",
    "Find",
    "Select",
    "Next",
    "Get",
    "Unload",
    "UnloadColumn",
    "Write",
    "FindRows",
    "Clear",
    "Delete",
    "Close",
    "GetObject",
    "Read",
    "Set",
    "GetItems",
    "FindByID",
    "Property",
    "Metadata",
    "FullName",
    "UUID",
    "EmptyRef",
    "CreateRecordSet",
    "ValueIsFilled",
    "NStr",
    "Type",
    "TypeOf",
    "Execute",
    "StrReplace",
    "StrTemplate",
    "SubstituteParametersToString",
    "String",
    "TrimAll",
    "StrConcat",
    "StrFind",
    "StrLen",
    "Left",
    "Mid",
    "Right",
    "Format",
    "CurrentSessionDate",
    "PredefinedValue",
    "OpenForm",
    "Message",
    "SetPrivilegedMode",
    "GetFunctionalOption",
    "WriteLogEvent",
    "BeginTransaction",
    "CommitTransaction",
    "RollbackTransaction",
    "ClearMessages",
    "ErrorInfo",
    "DetailErrorDescription",
    "PutToTempStorage",
    "GetFromTempStorage",
    "RunCallback",
    "ExecuteNotifyProcessing",
    "CommonModule",
    "FillPropertyValues",
    "SetParameter",
    "CallbackDescription",
    "NotifyDescription",
    "TypeDescription",
    "IsBlankString",
    "Structure",
    "Array",
    "Query",
    "Map",
    "ValueTable",
    "ValueList",
];

/// Коллекции метаданных 1С — менеджеры, доступные как `Справочники.X`,
/// `Документы.X` и т.п. Одноточечный вызов с таким префиксом — обращение к
/// менеджеру (вызов менеджер-модуля), НЕ метод локального объекта. Прун
/// объектных вызовов их щадит: резолв менеджер-модулей — отдельный шаг.
pub(crate) const METADATA_COLLECTIONS: &[&str] = &[
    "Справочники",
    "Документы",
    "ЖурналыДокументов",
    "Перечисления",
    "Отчеты",
    "Обработки",
    "ПланыВидовХарактеристик",
    "ПланыСчетов",
    "ПланыВидовРасчета",
    "РегистрыСведений",
    "РегистрыНакопления",
    "РегистрыБухгалтерии",
    "РегистрыРасчета",
    "БизнесПроцессы",
    "Задачи",
    "ПланыОбмена",
    "Константы",
    "Последовательности",
    "КритерииОтбора",
    "ОпределяемыеТипы",
    // англоязычные эквиваленты (EN-конфигурации)
    "Catalogs",
    "Documents",
    "DocumentJournals",
    "Enums",
    "Reports",
    "DataProcessors",
    "ChartsOfCharacteristicTypes",
    "ChartsOfAccounts",
    "ChartsOfCalculationTypes",
    "InformationRegisters",
    "AccumulationRegisters",
    "AccountingRegisters",
    "CalculationRegisters",
    "BusinessProcesses",
    "Tasks",
    "ExchangePlans",
    "Constants",
    "Sequences",
    "FilterCriteria",
    "DefinedTypes",
];
