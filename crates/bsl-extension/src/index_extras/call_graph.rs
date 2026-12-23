//! Граф вызовов процедур 1С: сборка слоёв, резолв адресов вызываемых
//! процедур и отсев платформенного балласта.

use anyhow::Result;
use rusqlite::params;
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
        let mut del = conn.prepare(
            "DELETE FROM proc_call_graph \
             WHERE repo = ?1 AND caller_proc_key = ?2 AND callee_proc_name = ?3 \
               AND call_type IN ('direct', 'platform')",
        )?;
        for e in &old {
            let caller_key = format!("{}::{}", rel, e.0);
            del.execute(params![REPO_DEFAULT, caller_key, &e.1])?;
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
    // а резолв всего графа (resolve_and_prune_direct_edges) вызывающий делает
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
            keys.entry(name)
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
            if let Some(Some(key)) = keys.get(handler) {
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
/// больше одной процедуры, ребро остаётся без адреса.
fn resolve_form_event_keys(conn: &rusqlite::Connection) -> Result<()> {
    let t = std::time::Instant::now();
    conn.execute_batch(
        r#"
        DROP TABLE IF EXISTS tmp_nd_form;
        CREATE TEMP TABLE tmp_nd_form AS
        SELECT callee_name, MIN(callee_key) AS callee_key FROM (
            SELECT CASE WHEN mm.object_name GLOB 'CommonForms.*'
                        THEN mm.object_name || '::' || substr(mm.object_name, length('CommonForms.') + 1)
                        ELSE substr(mm.object_name, 1, instr(mm.object_name, '.Form.') - 1) || '::' ||
                             substr(mm.object_name, instr(mm.object_name, '.Form.') + 6)
                   END || '::' || fn.name AS callee_name,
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
            WHERE k.callee_name = proc_call_graph.callee_proc_name LIMIT 1)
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
fn resolve_subscription_keys(conn: &rusqlite::Connection) -> Result<()> {
    let t = std::time::Instant::now();
    conn.execute_batch(
        r#"
        DROP TABLE IF EXISTS tmp_nd_sub;
        CREATE TEMP TABLE tmp_nd_sub AS
        SELECT caller_key, callee_name, MIN(callee_key) AS callee_key FROM (
            SELECT 'event::' || s.event                      AS caller_key,
                   s.handler_module || '.' || s.handler_proc AS callee_name,
                   fl.path || '::' || fn.name                AS callee_key
            FROM event_subscriptions s
            JOIN metadata_modules mm
              ON mm.module_type = 'Module'
             AND mm.object_name = 'CommonModules.' ||
                 CASE WHEN s.handler_module LIKE 'CommonModule.%'
                      THEN substr(s.handler_module, length('CommonModule.') + 1)
                      ELSE s.handler_module END
            JOIN files fl ON fl.path = mm.code_path
            JOIN functions fn ON fn.file_id = fl.id AND fn.name = s.handler_proc
        ) GROUP BY caller_key, callee_name HAVING COUNT(DISTINCT callee_key) = 1;
        CREATE INDEX IF NOT EXISTS tmp_nd_sub_idx ON tmp_nd_sub(caller_key, callee_name);
        UPDATE proc_call_graph
        SET callee_proc_key = (
            SELECT k.callee_key FROM tmp_nd_sub k
            WHERE k.caller_key = proc_call_graph.caller_proc_key
              AND k.callee_name = proc_call_graph.callee_proc_name LIMIT 1)
        WHERE call_type = 'subscription' AND call_type <> 'direct' AND callee_proc_key IS NULL;
        DROP TABLE IF EXISTS tmp_nd_sub;
        "#,
    )?;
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
    // ── direct + direct_edge_files: материализуем calls⋈files ОДИН раз ──
    // Дорогой JOIN+DISTINCT по calls⋈files раньше гонялся дважды (для
    // proc_call_graph и для direct_edge_files) и в паре с построчной вставкой
    // в индексируемую таблицу деградировал сильнее суммы частей. Собираем
    // распарсенное множество рёбер во временную таблицу один раз и наполняем
    // из неё обе таблицы простыми вставками без повторного JOIN/DISTINCT.
    //
    // Замер: попытка слить `tmp_direct_raw` и `tmp_pcg_direct` в один запрос
    // (DISTINCT сразу с `path`/`caller` в составе) вышла на ~3 с ХУЖЕ: DISTINCT
    // по семи колонкам дороже двух проходов по трём. Оставлено как есть.
    let t_step = std::time::Instant::now();
    // files.path уникален: убираем дубли по числовому file_id, прежде чем
    // подставлять длинный путь. CROSS JOIN оставляет полученные рёбра внешней
    // стороной соединения, чтобы не строить ещё один временный индекс.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_direct_raw;
         CREATE TEMP TABLE tmp_direct_raw AS
         SELECT f.path, raw.caller, raw.callee
         FROM (
             SELECT DISTINCT file_id, caller, callee
             FROM calls
             WHERE caller IS NOT NULL AND callee IS NOT NULL
         ) raw CROSS JOIN files f ON f.id = raw.file_id;",
    )?;
    tracing::debug!(
        "выборка рёбер из вызовов — {} мс",
        t_step.elapsed().as_millis()
    );

    // Рёбра слоя `direct` собираются во временной таблице и там же проходят
    // резолв и отсев. Прежде они попадали в основную таблицу сразу, целиком: на
    // типовой торговой конфигурации это 1,17 млн строк, из которых отсев тут же
    // выбрасывал 622 тыс. — больше половины вставок делалось, чтобы через
    // минуту быть удалёнными, и каждая обновляла ключ уникальности и четыре
    // индекса, а её страницы ложились в журнал. Временная таблица живёт в
    // памяти (SQLite собран с `SQLITE_TEMP_STORE=2`), индексов и журнала у неё
    // нет. Набор колонок повторяет основную таблицу, чтобы запросы резолва были
    // дословно теми же — иначе полный пересбор и точечное обновление разошлись
    // бы двумя реализациями одного правила.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_direct;
         CREATE TEMP TABLE tmp_pcg_direct (
             repo TEXT NOT NULL,
             caller_proc_key TEXT NOT NULL,
             callee_proc_name TEXT NOT NULL,
             callee_proc_key TEXT,
             call_type TEXT NOT NULL
         );",
    )?;
    conn.execute(
        "INSERT INTO tmp_pcg_direct (repo, caller_proc_key, callee_proc_name, call_type) \
         SELECT ?, path || '::' || caller, callee, 'direct' FROM tmp_direct_raw",
        params![REPO_DEFAULT],
    )?;

    // Побочная таблица источников рёбер: строк столько же, сколько рёбер до
    // отсева (1,17 млн на типовой торговой конфигурации), и у неё свой ключ
    // уникальности из четырёх текстовых полей. Порядок вставки задан этим
    // ключом — строки ложатся в его дерево по возрастанию, а не вразнобой.
    let t_step = std::time::Instant::now();
    conn.execute(
        "DELETE FROM direct_edge_files WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let def_count = conn.execute(
        "INSERT OR IGNORE INTO direct_edge_files (repo, caller, callee, source_file) \
         SELECT ?, caller, callee, path FROM tmp_direct_raw ORDER BY caller, callee, path",
        params![REPO_DEFAULT],
    )?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_direct_raw;")?;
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
    // Общий с инкрементом хелпер: run_incremental_extras зовёт его же ОДИН раз
    // после пофайловой вставки рёбер батча → идентичность full↔incremental.
    resolve_and_prune_direct_edges(conn, EdgeScope::All, "tmp_pcg_direct")?;

    // Выжившие рёбра — в основную таблицу. Порядок вставки задан ключом
    // уникальности: строки ложатся в его дерево по возрастанию, а не вразнобой,
    // и страниц переписывается меньше.
    let t_step = std::time::Instant::now();
    let direct_count = conn.execute(
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
         SELECT repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type \
         FROM tmp_pcg_direct ORDER BY caller_proc_key, callee_proc_name",
        [],
    )?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pcg_direct;")?;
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

/// Этап 4e (общий для полного пересбора и инкремента): заполнить
/// `callee_proc_key` всем direct-рёбрам с NULL-адресом и отсеять
/// платформенный/объектный балласт. Транзакцией управляет вызывающий.
/// Трогает ТОЛЬКО рёбра с `callee_proc_key IS NULL` → идемпотентен: результат
/// идентичен при вызове из `build_call_graph` (после полной вставки рёбер) и из
/// `run_incremental_extras` (после пофайловой вставки рёбер батча).
/// `edges` — имя таблицы рёбер. Полный пересбор ведёт эту работу на временной
/// таблице (она в памяти, без индексов и без журнала) и переносит в основную
/// уже выживший набор; точечное обновление правит основную таблицу на месте.
pub(crate) fn resolve_and_prune_direct_edges(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    // При полном пересборе справочник экспортных процедур собирается заново:
    // все процедуры конфигурации тут и так читаются. При точечном обновлении
    // он уже актуален — его ведёт пофайловый путь.
    if scope == EdgeScope::All {
        let t = std::time::Instant::now();
        let n = rebuild_exported_procs(conn)?;
        tracing::debug!(
            "справочник экспортных процедур: {} строк за {} мс",
            n,
            t.elapsed().as_millis()
        );
        rebuild_module_variable_index(conn)?;
    }
    // Времена шагов — на уровне отладки: по общей строке «граф вызовов» не
    // видно, какой именно шаг сколько занял.
    let t = std::time::Instant::now();
    resolve_direct_callee_keys(conn, scope, edges)?;
    tracing::debug!(
        "резолв: локальные и экспортные адреса — {} мс",
        t.elapsed().as_millis()
    );
    let t = std::time::Instant::now();
    resolve_callee_keys_by_manager(conn, scope, edges)?;
    tracing::debug!(
        "резолв: адреса через менеджеры — {} мс",
        t.elapsed().as_millis()
    );
    // Переменная с общим модулем или модулем менеджера — до правила (д): иначе вызов через неё из
    // модуля формы привязался бы к одноимённому методу модуля объекта.
    let t = std::time::Instant::now();
    resolve_callee_keys_by_module_variable(conn, scope, edges)?;
    if scope == EdgeScope::All {
        mark_module_receivers_current(conn)?;
    }
    tracing::debug!(
        "резолв: вызовы модулей через фабрику — {} мс",
        t.elapsed().as_millis()
    );
    let t = std::time::Instant::now();
    resolve_callee_keys_by_form_owner(conn, scope, edges)?;
    tracing::debug!(
        "резолв: вызовы из форм в модуль своего объекта — {} мс",
        t.elapsed().as_millis()
    );
    // Регистронезависимый добор — последним из правил резолва: он берёт только
    // то, что не взяли точные правила, и только при единственном кандидате.
    let t = std::time::Instant::now();
    resolve_case_insensitive_keys(conn, scope, edges)?;
    tracing::debug!(
        "резолв: регистронезависимый добор — {} мс",
        t.elapsed().as_millis()
    );
    // Классификация — ПОСЛЕ резолва (адресуемые рёбра уже адресованы) и ДО
    // отсева: отсев ищет балласт среди direct-рёбер, и платформенные вызовы
    // ему не принадлежат — их место в графе сохраняется, меняется только класс.
    let t = std::time::Instant::now();
    classify_platform_calls(conn, scope, edges)?;
    tracing::debug!(
        "классификация платформенных вызовов — {} мс",
        t.elapsed().as_millis()
    );
    let t = std::time::Instant::now();
    prune_null_direct_edges(conn, scope, edges)?;
    tracing::debug!(
        "отсев: балласт и объектные вызовы одним проходом — {} мс",
        t.elapsed().as_millis()
    );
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

impl EdgeScope {
    /// Добавка к условию `WHERE`, ограничивающая рёбра файлами пакета.
    ///
    /// Сравнение идёт по равенству целого ключа вызывателя, а не по отрезанию
    /// пути из него: `substr(...)` от индексированного столбца индексом не
    /// пользуется, и просмотр шёл бы по всему графу — ровно то, от чего мы тут
    /// уходим (замер: 6,3 с на пакете из трёх файлов).
    pub(crate) fn clause(self) -> &'static str {
        match self {
            EdgeScope::All => "",
            EdgeScope::Batch => " AND caller_proc_key IN (SELECT key FROM tmp_pcg_keys)",
        }
    }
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

/// Этап 4e: заполнить `callee_proc_key` для direct-рёбер графа — адрес
/// вызываемой процедуры в формате `<rel_path>::<name>` (тот же, что у
/// `caller_proc_key` и `procedure_enrichment.proc_key`). Безопасные ступени
/// идут по порядку; всё, что статически не выводится однозначно, остаётся NULL
/// (ложная привязка хуже честного NULL).
///
///   (а) **локальный вызов** — голое имя callee объявлено как процедура в том
///       же файле, что и вызыватель (1С: безымянный вызов разрешается в
///       локальный модуль). Адрес = `<файл вызывателя>::<callee>`.
///   (а2) **модуль основы** — вызыватель лежит в расширении, а процедура
///       объявлена в том же модуле основной конфигурации: расширение дополняет
///       модуль и зовёт его процедуры по имени, в том числе не экспортные.
///       Раньше (б): своя процедура важнее экспортной тёзки из другого модуля.
///   (б) **уникальный экспорт** — имя callee принадлежит ровно одной экспортной
///       процедуре во всей конфигурации. Ядро при разборе вызова теряет
///       квалификатор модуля (`Модуль.Метод` → `Метод`), но единственность
///       цели снимает неоднозначность: любой вызов этого имени ведёт именно
///       туда. Экспортность определяется по ключевому слову `Экспорт` после
///       `)` в сигнатуре (поле `functions.args`; отдельного флага нет).
///
/// Неоднозначные (имя экспортно в ≥2 модулях), динамические (`Объект.Метод`
/// по переменной) и платформенные (`Сообщить`, `СтрНайти` — цель вне кода
/// конфигурации) остаются NULL.
pub(crate) fn resolve_direct_callee_keys(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    // Keep the definition spelling in keys, the source spelling in edges.
    // The full scan indexes temporary projections. Incremental batches only
    // fetch the exported names actually mentioned by their changed callers.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_exports; DROP TABLE IF EXISTS tmp_pcg_funcs;",
    )?;
    build_base_module_map(conn, scope)?;
    if scope == EdgeScope::All {
        conn.execute_batch("CREATE TEMP TABLE tmp_pcg_exports AS SELECT name, path, owner, kind FROM exported_procs;
            CREATE TEMP TABLE tmp_pcg_funcs AS SELECT f.path, p.name FROM functions p JOIN files f ON f.id=p.file_id WHERE p.name IS NOT NULL;")?;
    } else {
        conn.execute_batch("CREATE TEMP TABLE tmp_pcg_exports(name TEXT,path TEXT,owner TEXT,kind TEXT);
            CREATE TEMP TABLE tmp_pcg_funcs AS SELECT f.path,p.name FROM tmp_pcg_scope s JOIN files f ON f.path=s.path JOIN functions p ON p.file_id=f.id WHERE p.name IS NOT NULL
              UNION SELECT f.path,p.name FROM tmp_pcg_base b JOIN files f ON f.path=b.base JOIN functions p ON p.file_id=f.id WHERE p.name IS NOT NULL;")?;
        let mut names=conn.prepare(&format!("SELECT DISTINCT callee_proc_name FROM {edges} WHERE repo=? AND call_type='direct' AND callee_proc_key IS NULL {}",scope.clause()))?;
        let mut seen = std::collections::HashSet::new();
        let mut insert=conn.prepare("INSERT INTO tmp_pcg_exports SELECT name,path,owner,kind FROM exported_procs WHERE repo=? AND name=?")?;
        for entry in names.query_map([REPO_DEFAULT], |r| r.get::<_, String>(0))? {
            let name = entry?;
            let method = name.rsplit('.').next().unwrap_or_default().to_lowercase();
            if seen.insert(method.clone()) {
                for spelling in code_index_core::storage::bsl_spellings(conn, "export", &method)? {
                    insert.execute(params![REPO_DEFAULT, spelling])?;
                }
            }
        }
    }
    conn.execute_batch("CREATE INDEX tmp_pcg_funcs_idx ON tmp_pcg_funcs(path,lower(name));
        CREATE TEMP TABLE tmp_pcg_uexp AS SELECT lower(name) AS nm,min(path||'::'||name) AS target FROM tmp_pcg_exports GROUP BY lower(name) HAVING COUNT(*)=1;
        CREATE INDEX tmp_pcg_uexp_idx ON tmp_pcg_uexp(nm);")?;
    conn.execute(&format!("UPDATE {edges} SET callee_proc_key=coalesce(
        (SELECT min(t.path||'::'||t.name) FROM tmp_pcg_funcs t
          WHERE t.path=substr({edges}.caller_proc_key,1,instr({edges}.caller_proc_key,'::')-1)
            AND lower(t.name)=lower({edges}.callee_proc_name)),
        (SELECT min(t.path||'::'||t.name) FROM tmp_pcg_base b CROSS JOIN tmp_pcg_funcs t ON t.path=b.base
          WHERE b.path=substr({edges}.caller_proc_key,1,instr({edges}.caller_proc_key,'::')-1)
            AND lower(t.name)=lower({edges}.callee_proc_name)),
        (SELECT target FROM tmp_pcg_uexp WHERE nm=lower({edges}.callee_proc_name)))
        WHERE repo=? AND call_type='direct' AND callee_proc_key IS NULL AND instr(callee_proc_name,'.')=0 {}",scope.clause()),[REPO_DEFAULT])?;
    // (в) квалифицированный вызов общего модуля: callee хранится склеенным
    // `Модуль.Метод`; по квалификатору точно находим файл общего модуля и его
    // экспортный метод. Заменяет эвристику уникального экспорта для имён,
    // экспортных в ≥2 модулях. Только вызовы с ОДНОЙ точкой (общий модуль);
    // цепочки `Справочники.X.Метод` (менеджеры) — следующий шаг, остаются NULL.
    let t = std::time::Instant::now();
    build_common_module_methods(conn)?;
    resolve_callee_keys_by_qualifier(conn, scope, edges)?;
    tracing::debug!(
        "резолв: квалифицированные общие модули — {} мс",
        t.elapsed().as_millis()
    );

    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_exports; DROP TABLE IF EXISTS tmp_pcg_funcs; \
         DROP TABLE IF EXISTS tmp_pcg_uexp; DROP TABLE IF EXISTS tmp_pcg_base; \
         DROP TABLE IF EXISTS tmp_pcg_cmeth;",
    )?;
    Ok(())
}

/// Построить temp-таблицу `tmp_pcg_base`: модуль расширения → тот же модуль
/// основной конфигурации, для правила (а2). На точечном проходе — только модули
/// области.
fn build_base_module_map(conn: &rusqlite::Connection, scope: EdgeScope) -> Result<()> {
    let t = std::time::Instant::now();
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_base;
         CREATE TEMP TABLE tmp_pcg_base(path TEXT PRIMARY KEY, base TEXT NOT NULL);",
    )?;
    let mut sql = "SELECT code_path FROM metadata_modules \
                   WHERE repo = ?1 AND extension_name > '' AND code_path IS NOT NULL"
        .to_string();
    if scope == EdgeScope::Batch {
        sql.push_str(" AND code_path IN (SELECT path FROM tmp_pcg_scope)");
    }
    let modules = conn
        .prepare(&sql)?
        .query_map([REPO_DEFAULT], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let mut insert = conn.prepare("INSERT OR IGNORE INTO tmp_pcg_base VALUES (?1, ?2)")?;
    let mut found = 0usize;
    for path in &modules {
        if let Some(base) = crate::declarative_bindings::base_module_path(conn, path)? {
            found += insert.execute(params![path, base])?;
        }
    }
    tracing::debug!(
        "модули расширений: {}, с модулем основы {} — {} мс",
        modules.len(),
        found,
        t.elapsed().as_millis()
    );
    Ok(())
}

/// Построить temp-таблицу `tmp_pcg_cmeth` экспортных методов общих модулей:
/// `(mname, method, path)`, где `mname` — имя общего модуля (сегмент пути после
/// `CommonModules/`). Используется Tier C резолва (`resolve_callee_keys_by_qualifier`)
/// и в полном пересборе, и в инкременте.
pub(crate) fn build_common_module_methods(conn: &rusqlite::Connection) -> Result<()> {
    // Источник — справочник экспортных процедур: имя общего модуля и вид
    // модуля в нём уже разобраны, читать пути и сигнатуры заново незачем.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_cmeth;\n\
         CREATE TEMP TABLE tmp_pcg_cmeth AS\n\
            SELECT lower(owner) AS mname, name AS method, lower(name) AS folded, path AS path\n\
           FROM tmp_pcg_exports WHERE kind = 'common' AND owner IS NOT NULL;\n\
         CREATE INDEX tmp_pcg_cmeth_idx ON tmp_pcg_cmeth(mname, folded);",
    )?;
    Ok(())
}

/// Tier C: резолв `callee_proc_key` по квалификатору общего модуля. callee
/// хранится склеенным `Модуль.Метод`; берём часть до точки как имя модуля,
/// после — как метод, и точно адресуем в файл общего модуля. При `scope = All`
/// источник — заранее построенная `tmp_pcg_cmeth`; при `scope = Batch` — прямо
/// из справочника `exported_procs`. Работает только для вызовов с ОДНОЙ точкой
/// (общий модуль); цепочки `Справочники.X.Метод` пропускаются (остаются NULL).
/// `scope` = `Batch` ограничивает рёбрами файлов пакета (точечное обновление).
pub(crate) fn resolve_callee_keys_by_qualifier(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    let mut sql=format!("UPDATE {edges} SET callee_proc_key=(
        SELECT min(cm.path||'::'||cm.method) FROM tmp_pcg_cmeth cm
        WHERE cm.mname=lower(substr({edges}.callee_proc_name,1,instr({edges}.callee_proc_name,'.')-1))
          AND cm.folded=lower(substr({edges}.callee_proc_name,instr({edges}.callee_proc_name,'.')+1))
        HAVING count(*)=1)
        WHERE repo=?1 AND call_type='direct' AND callee_proc_key IS NULL
          AND instr(callee_proc_name,'.')>0
          AND instr(substr(callee_proc_name,instr(callee_proc_name,'.')+1),'.')=0");
    sql.push_str(scope.clause());
    conn.execute(&sql, params![REPO_DEFAULT])?;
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
/// `prune_platform_balast` удаляются только рёбра с `callee_proc_key IS NULL`.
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

/// Регистронезависимый резолв адресов — для BSL, где регистр имени не значим.
///
/// Точные правила резолвера сравнивают имена как строки, и этого мало: в 1С
/// `Провести` и `провести` — одно и то же имя, а для базы это две разные строки.
/// Свернуть регистр в SQL нельзя: `lower()` в SQLite не трогает кириллицу
/// (проверено), поэтому карта «имя в нижнем регистре → адрес» собирается в Rust.
///
/// Правило «пустой адрес лучше ложного» соблюдается дважды: имя берётся только
/// из числа уже неразрешённых, и адрес ставится, только если нижнему регистру
/// имени соответствует РОВНО одно определение. Два модуля с процедурами,
/// совпадающими с точностью до регистра, — уже неоднозначность, адрес не ставится.
fn resolve_case_insensitive_keys(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    let names: Vec<String> = {
        // Область резолва: на точечном проходе — только рёбра файлов пакета.
        // Иначе каждый батч перебирал бы все неадресованные рёбра графа.
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT callee_proc_name FROM {edges} \
             WHERE call_type = 'direct' AND callee_proc_key IS NULL{}",
            scope.clause()
        ))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if names.is_empty() {
        return Ok(());
    }
    let wanted: std::collections::HashSet<String> =
        names.iter().map(|n| n.to_lowercase()).collect();

    // Адрес по имени в нижнем регистре; `None` — имя неоднозначно.
    let mut map: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut record = |folded: &str, name: &str, path: &str| {
        let key = format!("{path}::{name}");
        let slot = map
            .entry(folded.to_owned())
            .or_insert_with(|| Some(key.clone()));
        if slot.as_deref() != Some(key.as_str()) {
            *slot = None;
        }
    };
    if scope == EdgeScope::All {
        let mut stmt = conn.prepare(
            "SELECT fn.name, fl.path FROM functions fn JOIN files fl ON fl.id = fn.file_id \
             WHERE fn.name IS NOT NULL AND fn.name != ''",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name = row.get_ref(0)?.as_str()?;
            let folded = name.to_lowercase();
            if wanted.contains(&folded) {
                record(&folded, name, row.get_ref(1)?.as_str()?);
            }
        }
    } else {
        // Один диапазон на возможное написание первой буквы, а путь читаем
        // только для имён из пакета. Сравнение и неоднозначность те же, что
        // у полного прохода; SQLite не используется для свёртки регистра.
        let initials: std::collections::HashSet<_> =
            wanted.iter().filter_map(|s| s.chars().next()).collect();
        let mut patterns: std::collections::HashSet<_> = initials
            .into_iter()
            .flat_map(code_index_core::storage::case_insensitive_name_globs)
            .collect();
        if patterns.contains("*") {
            patterns.retain(|p| p == "*");
        }
        let mut names =
            conn.prepare_cached("SELECT DISTINCT name FROM functions WHERE name GLOB ?1")?;
        let mut paths = conn.prepare_cached(
            "SELECT fl.path FROM functions fn JOIN files fl ON fl.id = fn.file_id WHERE fn.name = ?1",
        )?;
        for pattern in patterns {
            let mut candidates = names.query([pattern])?;
            while let Some(row) = candidates.next()? {
                let name = row.get_ref(0)?.as_str()?;
                let folded = name.to_lowercase();
                if wanted.contains(&folded) {
                    let mut paths = paths.query([name])?;
                    while let Some(row) = paths.next()? {
                        record(&folded, name, row.get_ref(0)?.as_str()?);
                    }
                }
            }
        }
    }
    let pairs: Vec<(String, String)> = names
        .iter()
        .filter_map(|n| match map.get(&n.to_lowercase()) {
            Some(Some(key)) => Some((n.clone(), key.clone())),
            _ => None,
        })
        .collect();
    if pairs.is_empty() {
        return Ok(());
    }

    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_ci_pairs;
         CREATE TEMP TABLE tmp_ci_pairs(callee TEXT PRIMARY KEY, key TEXT NOT NULL);",
    )?;
    {
        let mut ins =
            conn.prepare("INSERT OR IGNORE INTO tmp_ci_pairs(callee, key) VALUES (?1, ?2)")?;
        for (callee, key) in &pairs {
            ins.execute(params![callee, key])?;
        }
    }
    let n = conn.execute(
        &format!(
            "UPDATE {edges} SET callee_proc_key = \
                 (SELECT key FROM tmp_ci_pairs p WHERE p.callee = {edges}.callee_proc_name) \
             WHERE call_type = 'direct' AND callee_proc_key IS NULL \
               AND callee_proc_name IN (SELECT callee FROM tmp_ci_pairs){}",
            scope.clause()
        ),
        [],
    )?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_ci_pairs;")?;
    if n > 0 {
        tracing::debug!(
            "регистронезависимый резолв: адресовано {} рёбер по {} именам",
            n,
            pairs.len()
        );
    }
    Ok(())
}

/// Отдельный класс для вызовов глобальных функций платформы.
///
/// Такие рёбра не «неразрешённые»: адреса в конфигурации у них нет по природе.
/// На живой конфигурации это **80 % всех рёбер с пустым адресом** (`Число`,
/// `Дата`, `ПоказатьВопрос`, `НРег`…), поэтому в статистике связывания они
/// искажают картину сильнее всего.
///
/// Отдельный `call_type` нужен не только статистике: канал «прощение по имени»
/// в анализе неиспользуемого кода считает процедуру живой, если её имя совпало с
/// именем неразрешённого ребра. Совпадает оно чаще всего именно с платформенной
/// функцией — то есть сегодня платформенный вызов «спасает» одноимённую
/// процедуру пользователя.
///
/// Безопасность: имя уходит в платформенные ТОЛЬКО если в этой конфигурации у
/// него нет ни одного определения. Иначе пользовательская `Функция Число(...)`
/// потеряла бы входящие вызовы. Сравнение — по нижнему регистру и в Rust:
/// `SQLite` не сворачивает кириллицу функцией `lower()`.
fn classify_platform_calls(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    // Область резолва та же, что у остальных проходов: на точечном обновлении —
    // только рёбра файлов пакета.
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT callee_proc_name FROM {edges} \
         WHERE call_type = 'direct' AND callee_proc_key IS NULL{}",
        scope.clause()
    ))?;
    let candidates: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let platform: std::collections::HashSet<String> =
        crate::platform_globals::platform_globals_lower()
            .into_iter()
            .collect();
    let matched: Vec<&String> = candidates
        .iter()
        .filter(|n| platform.contains(&n.to_lowercase()))
        .collect();
    if matched.is_empty() {
        return Ok(());
    }

    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pf_names;
         CREATE TEMP TABLE tmp_pf_names(name TEXT PRIMARY KEY);",
    )?;
    {
        let mut ins = conn.prepare("INSERT OR IGNORE INTO tmp_pf_names(name) VALUES (?1)")?;
        for n in &matched {
            ins.execute(params![n])?;
        }
    }
    // Страховка от прежней пометки. Если у ребра уже есть строка `platform`
    // (осталась от прошлого прохода, пока файл ещё не переиндексировали), то
    // UPDATE ниже упрётся в UNIQUE по (caller, callee, call_type) — именно так
    // падало точечное обновление надстройки. Ребро одно и то же, две строки о
    // нём противоречат друг другу: снимаем пометку, UPDATE поставит её заново.
    conn.execute(
        &format!(
            "DELETE FROM {edges} WHERE call_type = 'platform' \
               AND callee_proc_name IN (SELECT name FROM tmp_pf_names) \
               AND (caller_proc_key, callee_proc_name) IN ( \
                   SELECT caller_proc_key, callee_proc_name FROM {edges} \
                   WHERE call_type = 'direct' AND callee_proc_key IS NULL{})",
            scope.clause()
        ),
        [],
    )?;
    let n = conn.execute(
        &format!(
            "UPDATE {edges} SET call_type = 'platform' \
             WHERE call_type = 'direct' AND callee_proc_key IS NULL \
               AND callee_proc_name IN (SELECT name FROM tmp_pf_names) \
               AND NOT EXISTS (SELECT 1 FROM functions f \
                               WHERE f.name = {edges}.callee_proc_name){}",
            scope.clause()
        ),
        [],
    )?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pf_names;")?;
    if n > 0 {
        tracing::debug!(
            "платформенные вызовы выделены в отдельный класс: {} рёбер из {} имён",
            n,
            matched.len()
        );
    }
    Ok(())
}

/// Временная таблица `tmp_pmods` — имена общих модулей из путей. Модуль без
/// экспортных процедур тоже входит.
fn create_common_modules_table(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pmods; CREATE TEMP TABLE tmp_pmods(q TEXT PRIMARY KEY);",
    )?;
    let mut paths =
        conn.prepare("SELECT path FROM files WHERE path LIKE '%CommonModules/%/Module.bsl'")?;
    let mut insert = conn.prepare("INSERT OR IGNORE INTO tmp_pmods VALUES (?1)")?;
    let mut rows = paths.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(name) = common_module_name(row.get_ref(0)?.as_str()?) {
            insert.execute([name])?;
        }
    }
    Ok(())
}

/// Один проход отсева NULL-рёбер `direct`: платформенный балласт + объектные
/// вызовы.
///
/// Раньше это были два отдельных DELETE по одной и той же временной таблице —
/// два полных прохода по 2,3 млн строк. Условия независимы и все удаляют только
/// `callee_proc_key IS NULL`, поэтому объединены в один DELETE с `OR`.
///
/// Защиты от потери реальных рёбер (те же, что были у половин):
///   * удаляются только рёбра с `callee_proc_key IS NULL` — резолвленные
///     в реальную процедуру сохраняются;
///   * имя, экспортное где-либо в конфигурации, не трогается вовсе:
///     подмножество экспортных имён из списка балласта считается ОДНИМ
///     запросом (построчный `NOT IN (SELECT name FROM exported_procs)` на
///     2,3 млн рёбер стоил секунды);
///   * одноточечные и многоточечные объектные вызовы щадят имена общих модулей
///     (их резолвит Tier C) и коллекции метаданных (Tier D).
pub(crate) fn prune_null_direct_edges(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    // 1. Эффективный список балласта: PLATFORM_BALAST минус экспортные-в-конфиге.
    let balast_all = PLATFORM_BALAST
        .iter()
        .map(|n| format!("'{}'", n))
        .collect::<Vec<_>>()
        .join(",");
    let mut st = conn.prepare(&format!(
        "SELECT DISTINCT name FROM exported_procs WHERE repo = ?1 AND name IN ({balast_all})"
    ))?;
    let exported_in_balast: std::collections::HashSet<String> = st
        .query_map(params![REPO_DEFAULT], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let effective: Vec<&str> = PLATFORM_BALAST
        .iter()
        .copied()
        .filter(|n| !exported_in_balast.contains(*n))
        .collect();

    // 2. Защиты объектных условий: имена общих модулей и коллекции метаданных.
    create_common_modules_table(conn)?;
    // tmp_pcolls — коллекции метаданных (защита одноточечных менеджер-вызовов).
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pcolls; CREATE TEMP TABLE tmp_pcolls(q TEXT);")?;
    {
        let mut ins = conn.prepare("INSERT INTO tmp_pcolls(q) VALUES (?1)")?;
        for c in METADATA_COLLECTIONS {
            ins.execute(params![c])?;
        }
    }
    conn.execute_batch("CREATE INDEX tmp_pcolls_idx ON tmp_pcolls(q);")?;

    // 3. Один DELETE: балласт ИЛИ одноточечный объектный ИЛИ многоточечный.
    // Имя метода для сопоставления с балластом: callee хранится склеенным
    // (`Объект.Записать`), поэтому берём часть ПОСЛЕ точки; у голых имён — имя
    // целиком.
    let meth = "substr(callee_proc_name, CASE WHEN instr(callee_proc_name,'.')>0 \
                THEN instr(callee_proc_name,'.')+1 ELSE 1 END)";
    let first = "substr(callee_proc_name, 1, instr(callee_proc_name,'.')-1)";
    let single_dot = "instr(substr(callee_proc_name, instr(callee_proc_name,'.')+1), '.') = 0";
    let mut ors: Vec<String> = Vec::new();
    if !effective.is_empty() {
        let list = effective
            .iter()
            .map(|n| format!("'{}'", n))
            .collect::<Vec<_>>()
            .join(",");
        ors.push(format!("{meth} IN ({list})"));
    }
    // Одноточечные `Объект.Метод`: первый сегмент не общий модуль и не коллекция.
    ors.push(format!(
        "(instr(callee_proc_name,'.') > 0 AND {single_dot} \
          AND {first} NOT IN (SELECT q FROM tmp_pmods) \
          AND {first} NOT IN (SELECT q FROM tmp_pcolls))"
    ));
    // Многоточечные `X.Y.Метод`: первый сегмент не общий модуль (объектная
    // цепочка или платформенный метод менеджера, не найденный Tier D).
    ors.push(format!(
        "(instr(substr(callee_proc_name, instr(callee_proc_name,'.')+1), '.') > 0 \
          AND {first} NOT IN (SELECT q FROM tmp_pmods))"
    ));
    let mut sql = format!(
        "DELETE FROM {edges} \
         WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_key IS NULL \
           AND callee_proc_name NOT GLOB ?2 AND ({})",
        ors.join(" OR ")
    );
    sql.push_str(scope.clause());
    let result_call = code_index_core::parser::bsl::RESULT_CALL_PREFIX;
    conn.execute(&sql, params![REPO_DEFAULT, format!("{result_call}*")])?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pmods; DROP TABLE IF EXISTS tmp_pcolls;")?;
    Ok(())
}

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

/// Построить temp-таблицу `tmp_pcg_mmeth` экспортных методов менеджер-модулей:
/// `(folder, object, method, path)`. folder/object извлекаем из пути
/// `<...>/<Folder>/<Object>/[Ext/]ManagerModule.bsl` в Rust (в SQLite нет «последнего
/// вхождения» для надёжного разбора двух хвостовых сегментов).
pub(crate) fn build_manager_module_methods(conn: &rusqlite::Connection) -> Result<()> {
    // Источник — справочник экспортных процедур: папка типа и имя объекта в
    // нём уже разобраны из пути (обе раскладки — Конфигуратора и 1C:EDT).
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_mmeth;\n\
         CREATE TEMP TABLE tmp_pcg_mmeth AS\n\
            SELECT folder, owner, name, path\n\
           FROM exported_procs\n\
           WHERE kind = 'manager' AND owner IS NOT NULL AND folder IS NOT NULL;\n\
          CREATE INDEX tmp_pcg_mmeth_idx ON tmp_pcg_mmeth(folder, owner, name);",
    )?;
    Ok(())
}

/// Построить temp-таблицу `tmp_pcg_coll` (форма-обращения → папка метаданных) из
/// единой таблицы META_FORMS (`code_usages`). RU и EN формы ведут в одну папку.
pub(crate) fn build_collection_folder_map(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_coll; CREATE TEMP TABLE tmp_pcg_coll(coll TEXT, folder TEXT);",
    )?;
    {
        let mut ins = conn.prepare("INSERT INTO tmp_pcg_coll(coll, folder) VALUES (?1,?2)")?;
        for (coll, folder) in crate::code_usages::collection_folder_pairs() {
            ins.execute(params![coll, folder])?;
        }
    }
    conn.execute_batch("CREATE INDEX tmp_pcg_coll_idx ON tmp_pcg_coll(coll);")?;
    Ok(())
}

/// Tier D: резолв менеджер-вызовов `Коллекция.Объект.Метод` (ровно 2 точки).
/// Коллекцию маппим в папку метаданных, ищем экспортный метод в
/// `<Папка>/<Объект>/[Ext/]ManagerModule.bsl`. Платформенные методы менеджера
/// (`ПустаяСсылка`, `НайтиПоКоду`) не экспортны в модуле → остаются NULL.
/// `scope` = `Batch` — в области файлов пакета.
pub(crate) fn resolve_callee_keys_by_manager(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    let (methods, filter) = match scope {
        EdgeScope::All => {
            build_manager_module_methods(conn)?;
            ("tmp_pcg_mmeth", "")
        }
        // idx_ep_folder: объект, метод и папка ищутся прямо в справочнике.
        EdgeScope::Batch => (
            "exported_procs",
            " AND mm.repo = ?1 AND mm.kind = 'manager'",
        ),
    };
    build_collection_folder_map(conn)?;
    let col = format!("{edges}.callee_proc_name");
    let s1 = format!("substr({col},1,instr({col},'.')-1)");
    let rest = format!("substr({col},instr({col},'.')+1)");
    let s2 = format!("substr({rest},1,instr({rest},'.')-1)");
    let s3 = format!("substr({rest},instr({rest},'.')+1)");
    let twodots = format!("(length({col})-length(replace({col},'.','')))=2");
    let join_cond = format!("cc.coll = {s1} AND mm.owner = {s2} AND mm.name = {s3}{filter}");
    let mut sql = format!(
        "UPDATE {edges} \
         SET callee_proc_key = ( \
              SELECT MIN(mm.path || '::' || mm.name) \
              FROM tmp_pcg_coll cc JOIN {methods} mm ON mm.folder = cc.folder \
             WHERE {join_cond}) \
         WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_key IS NULL AND {twodots} \
           AND EXISTS ( \
              SELECT 1 FROM tmp_pcg_coll cc JOIN {methods} mm ON mm.folder = cc.folder \
             WHERE {join_cond})"
    );
    sql.push_str(scope.clause());
    conn.execute(&sql, params![REPO_DEFAULT])?;
    conn.execute_batch("DROP TABLE IF EXISTS tmp_pcg_mmeth; DROP TABLE IF EXISTS tmp_pcg_coll;")?;
    Ok(())
}

/// Кандидаты в модуль объекта, которому принадлежит модуль формы `path`.
/// Пустой вектор — `path` не модуль формы объекта.
///
/// Раскладка Конфигуратора — `<X>/Forms/<Форма>/Ext/Form/Module.bsl` → модуль
/// объекта `<X>/Ext/ObjectModule.bsl`; 1C:EDT — `<X>/Forms/<Форма>/Module.bsl`
/// → `<X>/ObjectModule.bsl`; внешняя обработка/отчёт —
/// `<X>/Form/<Форма>/Form.obj.bsl` → `<X>/ExternalDataProcessor.obj.bsl`, затем
/// `<X>/ExternalReport.obj.bsl`. Имя формы — ровно один сегмент без `/`.
/// Раскладка Конфигуратора проверяется раньше EDT: её хвост тоже оканчивается
/// на `/Module.bsl`, но у EDT между `/Forms/<Форма>/` и `Module.bsl` ничего нет.
/// Всё прочее (в том числе `.../CommonForms/<Ф>/Ext/Form/Module.bsl` — там нет
/// сегмента `/Forms/`) → пустой вектор.
pub(crate) fn form_owner_object_module_candidates(path: &str) -> Vec<String> {
    let parts: Vec<_> = path.split('/').collect();
    if let Some(([head @ .., "Forms", name], edt)) = crate::form_bindings::form_dir(&parts) {
        if !head.is_empty() && !name.is_empty() {
            let suffix = if edt {
                "ObjectModule.bsl"
            } else {
                "Ext/ObjectModule.bsl"
            };
            return vec![format!("{}/{suffix}", head.join("/"))];
        }
    }
    if let [head @ .., "Form", name, "Form.obj.bsl"] = parts.as_slice() {
        if !head.is_empty() && !name.is_empty() {
            let dir = head.join("/");
            return vec![
                format!("{dir}/ExternalDataProcessor.obj.bsl"),
                format!("{dir}/ExternalReport.obj.bsl"),
            ];
        }
    }
    Vec::new()
}

/// Правило (д): вызов из модуля формы → модуль объекта этой формы.
///
/// В 1С из формы нельзя вызвать процедуру модуля объекта иначе как через
/// переменную с объектом (`РеквизитФормыВЗначение("Объект")`, `ЭтотОбъект()`),
/// поэтому одноточечный вызов из модуля формы, чьё имя метода экспортно в
/// модуле объекта этой формы, привязывается туда. Замер на типовой торговой
/// конфигурации: 501 такой вызов, 91 % подтверждён по присваиванию переменной.
/// Не привязываются: вызовы из процедур с директивой `&НаКлиенте` (`&AtClient`) и вызовы
/// через переменную `Модуль<Имя>` (`Module<Имя>`), если общий модуль `<Имя>` существует. Замер на
/// бухгалтерии (выгрузки EDT и Конфигуратора): из 2830 связей правила оба
/// исключения убирают 60 ложных, верных — ни одной.
/// Правило идёт после (в), (г) и (е), до отсева. Транзакцией не управляет.
pub(crate) fn resolve_callee_keys_by_form_owner(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &str,
) -> Result<()> {
    // Пары «модуль формы → модуль объекта» области резолва. Пути читаем в Vec
    // до вставок: открытый SELECT во время INSERT'ов держать не нужно.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_formobj;
         CREATE TEMP TABLE tmp_pcg_formobj(form_path TEXT PRIMARY KEY, obj_path TEXT NOT NULL);",
    )?;
    let form_paths: Vec<String> = {
        let sql = match scope {
            EdgeScope::All => {
                "SELECT path FROM files WHERE path LIKE '%/Forms/%' OR path LIKE '%/Form/%'"
            }
            EdgeScope::Batch => "SELECT path FROM tmp_pcg_scope",
        };
        let mut st = conn.prepare(sql)?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        v
    };
    {
        let mut known =
            conn.prepare("SELECT 1 FROM exported_procs WHERE repo = ?1 AND path = ?2 LIMIT 1")?;
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO tmp_pcg_formobj(form_path, obj_path) VALUES (?1, ?2)",
        )?;
        for path in &form_paths {
            // Первый кандидат, для которого модуль объекта реально есть в
            // справочнике (у внешних обработки/отчёта кандидатов два).
            let obj = form_owner_object_module_candidates(path)
                .into_iter()
                .find(|c| {
                    known
                        .query_row(params![REPO_DEFAULT, c], |_| Ok(()))
                        .is_ok()
                });
            if let Some(obj) = obj {
                ins.execute(params![path, obj])?;
            }
        }
    }
    let found: i64 = conn.query_row("SELECT COUNT(*) FROM tmp_pcg_formobj", [], |r| r.get(0))?;
    if found == 0 {
        conn.execute_batch("DROP TABLE IF EXISTS tmp_pcg_formobj;")?;
        return Ok(());
    }
    // Клиентские процедуры форм области. Из процедуры `&НаКлиенте` модуль объекта
    // недоступен — в переменной там клиентская форма или общий модуль, привязывать
    // такой вызов к модулю объекта нельзя. Директиву разборщик кладёт в
    // `functions.docstring` («procedure &НаКлиенте export», в английском варианте —
    // «procedure &AtClient»); пробелы вокруг образца
    // отсекают `&НаКлиентеНаСервереБезКонтекста`. Собираем только по формам из
    // tmp_pcg_formobj: на точечном обновлении это формы пакета.
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_formclient;
         CREATE TEMP TABLE tmp_pcg_formclient(k TEXT PRIMARY KEY);
         INSERT OR IGNORE INTO tmp_pcg_formclient(k)
           SELECT m.form_path || '::' || fn.name
           FROM tmp_pcg_formobj m
           JOIN files f ON f.path = m.form_path
           JOIN functions fn ON fn.file_id = f.id
           WHERE (' ' || IFNULL(fn.docstring, '') || ' ') LIKE '% &НаКлиенте %'
              OR (' ' || IFNULL(fn.docstring, '') || ' ') LIKE '% &AtClient %';",
    )?;

    create_common_modules_table(conn)?;
    // Квалификатор вызова не должен быть ни именем общего модуля (его резолвит
    // Tier C), ни коллекцией метаданных (её резолвит Tier D). Имена коллекций —
    // статические, инлайн безопасен (так же сделано для PLATFORM_BALAST).
    let colls = METADATA_COLLECTIONS
        .iter()
        .map(|c| format!("'{}'", c))
        .collect::<Vec<_>>()
        .join(",");
    let form_of_caller =
        format!("substr({edges}.caller_proc_key, 1, instr({edges}.caller_proc_key, '::') - 1)");
    let method =
        format!("substr({edges}.callee_proc_name, instr({edges}.callee_proc_name, '.') + 1)");
    let first =
        format!("substr({edges}.callee_proc_name, 1, instr({edges}.callee_proc_name, '.') - 1)");
    let single_dot = format!(
        "instr(substr({edges}.callee_proc_name, instr({edges}.callee_proc_name, '.') + 1), '.') = 0"
    );
    let exists = format!(
        "EXISTS ( \
           SELECT 1 FROM tmp_pcg_formobj m JOIN exported_procs e ON e.repo = ?1 AND e.path = m.obj_path \
           WHERE m.form_path = {form_of_caller} AND e.name = {method})"
    );
    let mut sql = format!(
        "UPDATE {edges} \
         SET callee_proc_key = ( \
             SELECT MIN(e.path || '::' || e.name) \
             FROM tmp_pcg_formobj m JOIN exported_procs e ON e.repo = ?1 AND e.path = m.obj_path \
             WHERE m.form_path = {form_of_caller} AND e.name = {method}) \
         WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_key IS NULL \
           AND instr({edges}.callee_proc_name, '.') > 0 \
           AND {single_dot} \
           AND {edges}.callee_proc_name NOT GLOB ?2 \
           AND {form_of_caller} IN (SELECT form_path FROM tmp_pcg_formobj) \
           AND lower({first}) NOT IN (SELECT lower(q) FROM tmp_pmods) \
           AND {first} NOT IN ({colls}) \
           AND {edges}.caller_proc_key NOT IN (SELECT k FROM tmp_pcg_formclient) \
           AND NOT ((lower({first}) LIKE 'модуль%' OR lower({first}) LIKE 'module%') AND lower(substr({first}, 7)) IN (SELECT lower(q) FROM tmp_pmods)) \
           AND {exists}"
    );
    sql.push_str(scope.clause());
    let result_call = code_index_core::parser::bsl::RESULT_CALL_PREFIX;
    conn.execute(&sql, params![REPO_DEFAULT, format!("{result_call}*")])?;
    conn.execute_batch(
        "DROP TABLE IF EXISTS tmp_pcg_formobj; DROP TABLE IF EXISTS tmp_pcg_formclient; \
         DROP TABLE IF EXISTS tmp_pmods;",
    )?;
    Ok(())
}
