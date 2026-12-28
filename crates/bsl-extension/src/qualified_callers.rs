//! Вызовы с квалификатором для `get_callers` (1С) и адрес их определения для
//! `get_callees`/`find_path`/`get_call_tree`.
//!
//! Разборщик BSL хранит вызываемое имя вместе с приёмником
//! (`ОбщийМодуль.Метод`, `Справочники.Объект.Метод`, `Переменная.Метод`),
//! поэтому точный поиск по голому имени такие вызовы не находит. Здесь мы
//! добираем их двумя источниками: точными написаниями по месту объявления имени
//! (`exported_procs`) и рёбрами графа, привязанными к объявлениям имени (сюда
//! попадают вызовы через переменную: из формы, привязанные к модулю своего
//! объекта, — правило (д) в `index_extras::call_graph`, и через переменную с
//! общим модулем или модулем менеджера — правило (е) в
//! `index_extras::module_variables`).

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use code_index_core::storage::models::CallRecord;
use code_index_core::storage::{bsl_spellings, Storage};
use rusqlite::params;

use crate::index_extras::REPO_DEFAULT;

/// A literal may register a callback, but does not prove a call. Keep the
/// search local to get_callers so it cannot change reachability or totals.
pub(crate) fn literal_hint(storage: &Storage, name: &str) -> Option<String> {
    let (owner, method) = match name.split_once('.') {
        Some((owner, method)) => (Some(crate::tools::name_key(owner)), method),
        None => (None, name),
    };
    match literal_reference(storage.conn(), owner.as_deref(), method) {
        Ok(Some(full)) => Some(format!(
            "В коде BSL есть строка \"{full}\". Вызовы по строке в список не входят. Проверьте grep_code по полному имени."
        )),
        Ok(None) => None,
        Err(e) => {
            tracing::debug!(%e, "incomplete BSL literal lookup");
            Some("Проверка строковых ссылок неполна. Для вызовов по имени проверьте grep_code по строке \"Модуль.Метод\".".into())
        }
    }
}

fn literal_reference(
    conn: &rusqlite::Connection,
    owner: Option<&str>,
    method: &str,
) -> Result<Option<String>> {
    // Bound work for common method names and large bodies. FTS only selects
    // candidates. Its tokenizer also matches comments and direct calls.
    let mut budget = 512 * 1024;
    let mut remaining = 64;
    let mut owners = conn.prepare_cached(
        "SELECT owner FROM exported_procs WHERE repo=?1 AND name=?2 AND kind='common' AND owner IS NOT NULL",
    )?;
    for spelling in bsl_spellings(conn, "export", method)? {
        let mut modules = owners.query(params![REPO_DEFAULT, spelling])?;
        while let Some(row) = modules.next()? {
            let module: String = row.get(0)?;
            anyhow::ensure!(remaining > 0, "module limit");
            remaining -= 1;
            if owner.is_some_and(|o| o != crate::tools::name_key(&module)) {
                continue;
            }
            let full = format!("{module}.{spelling}");
            let key = crate::tools::name_key(&full);
            let phrase = format!("body : \"{}\"", full.replace('"', "\"\""));
            let mut query = conn.prepare_cached(
                "SELECT f.body FROM fts_functions JOIN functions f ON f.id=fts_functions.rowid
                 JOIN files fi ON fi.id=f.file_id WHERE fts_functions MATCH ?1 AND fi.language='bsl'",
            )?;
            let mut rows = query.query([phrase])?;
            while let Some(row) = rows.next()? {
                let body = row.get_ref(0)?.as_str()?;
                anyhow::ensure!(remaining > 0 && body.len() <= budget, "body limit");
                remaining -= 1;
                budget -= body.len();
                if contains_literal(body, &key) {
                    return Ok(Some(full));
                }
            }
        }
    }
    Ok(None)
}

fn contains_literal(body: &str, key: &str) -> bool {
    let mut carry = false;
    for line in body.lines().filter(|line| line.contains('"')) {
        let (_, strings, next) = crate::code_usages::scan_line(line, carry);
        let end = strings.len() - usize::from(next);
        if strings
            .iter()
            .take(end)
            .skip(usize::from(carry))
            .any(|s| crate::tools::name_key(s) == key)
        {
            return true;
        }
        carry = next;
    }
    false
}

#[test]
fn callback_literal_is_distinct_from_a_direct_call() {
    for literal in [
        r#"Handler.Procedure = "Alpha.Fill";"#,
        r#"Job.Insert("MethodName", "ALPHA.fill");"#,
    ] {
        assert!(contains_literal(literal, "alpha.fill"));
    }
    for other in [
        r#"Alpha.Fill(Undefined); // "Alpha.Fill""#,
        r#""Alpha.FillMore""#,
        r#""text ""Alpha.Fill"" text""#,
        "\"Alpha.Fill\n|more\"",
    ] {
        assert!(!contains_literal(other, "alpha.fill"));
    }
}

/// Вызовы процедуры `function_name`, записанные в коде с квалификатором.
///
/// Ошибки SQL не пробрасываются: при сбое пишем `tracing::warn!` и отдаём то,
/// что успели собрать (в худшем случае — пусто).
pub fn qualified_callers(storage: &Storage, function_name: &str) -> Vec<CallRecord> {
    // Имя с точкой — уже квалификатор, а не искомое имя процедуры.
    if function_name.is_empty() || function_name.contains('.') {
        return Vec::new();
    }
    let mut out: Vec<CallRecord> = Vec::new();
    for spelling in bsl_spellings(storage.conn(), "export", function_name).unwrap_or_default() {
        if let Err(e) = collect(storage.conn(), &spelling, &mut out) {
            tracing::warn!("qualified_callers({}): {}", function_name, e);
        }
    }
    out
}

/// Собрать вызовы с квалификатором в `out`, отбрасывая дубли по `id` и сохраняя
/// порядок: сначала точные написания (шаг 1), затем рёбра графа (шаг 2).
fn collect(
    conn: &rusqlite::Connection,
    function_name: &str,
    out: &mut Vec<CallRecord>,
) -> Result<()> {
    let mut seen: HashSet<i64> = HashSet::new();

    // ── 1. Точные написания по месту объявления имени ─────────────────────
    let decls: Vec<(String, Option<String>, Option<String>)> = {
        let mut st = conn.prepare(
            "SELECT kind, owner, folder FROM exported_procs WHERE repo = ?1 AND name = ?2",
        )?;
        let v = st
            .query_map(params![REPO_DEFAULT, function_name], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        v
    };
    let spellings = call_spellings(conn, &decls, function_name)?;
    for spelling in &spellings {
        let mut st =
            conn.prepare("SELECT c.id,c.file_id,c.caller,c.callee,c.line FROM calls c JOIN files f ON f.id=c.file_id WHERE c.callee=?1 AND f.language='bsl'")?;
        let rows = st
            .query_map(params![spelling], read_call)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for c in rows {
            if c.id.is_none_or(|id| seen.insert(id)) {
                out.push(c);
            }
        }
    }

    // ── 2. Рёбра графа, привязанные к объявлениям этого имени ─────────────
    // Сюда попадают вызовы через переменную (`Объект.Метод`), которым адрес
    // проставило правило привязки к модулю объекта формы (д) или к общему
    // модулю либо модулю менеджера из присваивания
    // `Переменная = ОбщийМодуль("Имя")` или `ОбщийМодуль("Вид.Имя")` (е).
    let edges: Vec<(String, String)> = {
        let mut st = conn.prepare(
            "SELECT caller_proc_key, callee_proc_name FROM proc_call_graph \
             WHERE repo = ?1 AND call_type = 'direct' \
               AND callee_proc_key IN (SELECT path || '::' || name FROM exported_procs \
                                       WHERE repo = ?1 AND name = ?2) \
               AND instr(callee_proc_name, '.') > 0",
        )?;
        let v = st
            .query_map(params![REPO_DEFAULT, function_name], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        v
    };
    append_edges(conn, &edges, &spellings, &mut seen, out)
}

/// Написания вызова `Модуль.Метод` / `Коллекция.Объект.Метод` по объявлениям
/// `(вид, владелец, папка)` из `exported_procs`, в регистре, как в коде.
fn call_spellings(
    conn: &rusqlite::Connection,
    decls: &[(String, Option<String>, Option<String>)],
    function_name: &str,
) -> Result<BTreeSet<String>> {
    let pairs = crate::code_usages::collection_folder_pairs();
    let mut spellings: BTreeSet<String> = BTreeSet::new();
    for (kind, owner, folder) in decls {
        if kind == "common" {
            // Общий модуль: вызов `Модуль.Метод`.
            if let Some(owner) = owner {
                spellings.insert(format!("{owner}.{function_name}"));
            }
        } else if kind == "manager" {
            // Модуль менеджера: вызов `Коллекция.Объект.Метод`, обе формы
            // обращения (RU `Справочники` и EN `Catalogs`) ведут в одну папку.
            if let (Some(owner), Some(folder)) = (owner, folder) {
                for (coll, f) in &pairs {
                    if *f == folder.as_str() {
                        spellings.insert(format!("{coll}.{owner}.{function_name}"));
                    }
                }
            }
        }
    }
    let mut variants = BTreeSet::new();
    for spelling in &spellings {
        variants.extend(bsl_spellings(conn, "callee", spelling)?);
    }
    Ok(variants)
}

/// Вызовы процедуры `name`, определённой в файле `path`: по голому имени в этом
/// же файле и рёбра графа с этим адресом. Метод, который экспортирует и копия
/// модуля в расширении, адреса не имеет — тогда добавляются вызовы без адреса,
/// записанные как `Модуль.Метод`. Привязанные к другому определению не входят.
pub fn callers_of_definition(storage: &Storage, name: &str, path: &str) -> Vec<CallRecord> {
    let collect = || -> Result<Vec<CallRecord>> {
        let Some(file_id) = storage.get_file_id_by_path(path)? else {
            return Ok(Vec::new());
        };
        let conn = storage.conn();
        let mut out = storage.calls_in_file(file_id, "callee", name)?;
        let mut seen: HashSet<i64> = out.iter().filter_map(|c| c.id).collect();
        let own = format!("{path}::");
        let mut edges: Vec<(String, String)> = conn
            .prepare_cached(
                "SELECT caller_proc_key, callee_proc_name FROM proc_call_graph \
                 WHERE repo = ?1 AND callee_proc_key = ?2 AND call_type = 'direct'",
            )?
            .query_map(params![REPO_DEFAULT, format!("{own}{name}")], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        edges.retain(|(caller, callee)| callee != name || !caller.starts_with(&own));
        append_edges(conn, &edges, &BTreeSet::new(), &mut seen, &mut out)?;

        let mut decls: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        let mut others = Vec::new();
        let mut exports = conn.prepare_cached(
            "SELECT kind, owner, folder, path FROM exported_procs WHERE repo = ?1 AND name = ?2",
        )?;
        let mut rows = exports.query(params![REPO_DEFAULT, name])?;
        while let Some(r) = rows.next()? {
            let decl = (r.get(0)?, r.get(1)?, r.get(2)?);
            if r.get_ref(3)?.as_str()? == path {
                decls.push(decl);
            } else {
                others.push(decl);
            }
        }
        let owner = |d: &(String, Option<String>, Option<String>)| {
            d.1.as_deref().map(crate::tools::name_key)
        };
        decls.retain(|d| {
            others
                .iter()
                .any(|o| o.0 == d.0 && o.2 == d.2 && owner(o) == owner(d))
        });
        if decls.is_empty() {
            return Ok(out);
        }
        let mut unbound = conn.prepare_cached(
            "SELECT c.id, c.file_id, c.caller, c.callee, c.line \
             FROM calls c JOIN files f ON f.id = c.file_id \
             WHERE c.callee = ?1 AND f.language = 'bsl' \
               AND NOT EXISTS (SELECT 1 FROM proc_call_graph g WHERE g.repo = ?2 \
                   AND g.caller_proc_key = f.path || '::' || c.caller \
                   AND g.callee_proc_name = c.callee AND g.call_type = 'direct' \
                   AND g.callee_proc_key IS NOT NULL) ORDER BY c.id",
        )?;
        for spelling in call_spellings(conn, &decls, name)? {
            for call in unbound.query_map(params![spelling, REPO_DEFAULT], read_call)? {
                let call = call?;
                if call.id.is_none_or(|id| seen.insert(id)) {
                    out.push(call);
                }
            }
        }
        Ok(out)
    };
    collect().unwrap_or_else(|e| {
        tracing::warn!("callers_of_definition({name}, {path}): {e}");
        Vec::new()
    })
}

/// Читаем рёбра по индексу callee_proc_key для отобранных определений.
/// Поиск по тексту вызова потерял бы локальные вызовы и переменные модуля.
pub fn resolved_callers(
    storage: &Storage,
    name: &str,
    accept_path: &dyn Fn(&str) -> bool,
) -> Result<Vec<CallRecord>> {
    let conn = storage.conn();
    let mut definitions = conn.prepare(
        "SELECT DISTINCT f.path FROM functions p JOIN files f ON f.id=p.file_id
         WHERE p.name=?1 AND f.language='bsl' ORDER BY f.path",
    )?;
    let mut bound = conn.prepare(
        "SELECT caller_proc_key, callee_proc_name FROM proc_call_graph
         WHERE repo=?1 AND callee_proc_key=?2 AND call_type='direct'
         ORDER BY caller_proc_key, callee_proc_name",
    )?;
    let mut edges = Vec::new();
    let mut legacy = Vec::new();
    for name in bsl_spellings(conn, "function", name)? {
        for path in definitions.query_map([&name], |row| row.get::<_, String>(0))? {
            let path = path?;
            if accept_path(&path) {
                let rows = bound
                    .query_map(params![REPO_DEFAULT, format!("{path}::{name}")], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                for row in rows {
                    edges.push(row?);
                }
                // Indexes built by older versions can have unbound mixed-case edges.
                // Recover only local calls and unambiguous common module exports.
                let mut candidates = vec![(name.clone(), true)];
                let mut exports=conn.prepare_cached("SELECT owner FROM exported_procs WHERE repo=?1 AND path=?2 AND name=?3 AND kind='common'")?;
                for owner in exports
                    .query_map(params![REPO_DEFAULT, path, name], |r| r.get::<_, String>(0))?
                {
                    candidates.push((format!("{}.{name}", owner?), false));
                }
                for (candidate, local) in candidates {
                    for spelling in bsl_spellings(conn, "callee", &candidate)? {
                        if spelling == candidate {
                            continue;
                        }
                        let mut q=conn.prepare_cached("SELECT DISTINCT f.path||'::'||c.caller,c.callee FROM calls c JOIN files f ON f.id=c.file_id WHERE c.callee=?1 AND f.language='bsl' AND (?2=0 OR f.path=?3) AND NOT EXISTS (
                           SELECT 1 FROM proc_call_graph g WHERE g.repo=?4
                           AND g.caller_proc_key=f.path||'::'||c.caller AND g.callee_proc_name=c.callee
                           AND g.call_type='direct' AND g.callee_proc_key IS NOT NULL)")?;
                        for edge in q
                            .query_map(params![spelling, local, path, REPO_DEFAULT], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })?
                        {
                            legacy.push(edge?);
                        }
                    }
                }
            }
        }
    }
    edges.extend(legacy);
    let mut out = Vec::new();
    append_edges(
        conn,
        &edges,
        &BTreeSet::new(),
        &mut HashSet::new(),
        &mut out,
    )?;
    Ok(out)
}

fn append_edges(
    conn: &rusqlite::Connection,
    edges: &[(String, String)],
    spellings: &BTreeSet<String>,
    seen: &mut HashSet<i64>,
    out: &mut Vec<CallRecord>,
) -> Result<()> {
    // Строки `calls` читаются одним запросом на написание вызова и
    // раскладываются по (путь, вызывающая): у шаблона БСП одно написание дают
    // тысячи процедур, и запрос на каждое ребро был квадратичным. Порядок тот
    // же: рёбра по очереди, у ребра — строки по возрастанию `id`.
    let mut st = conn.prepare(
        "SELECT c.id, c.file_id, c.caller, c.callee, c.line, f.path \
         FROM calls c JOIN files f ON f.id = c.file_id WHERE c.callee = ?1 ORDER BY c.id",
    )?;
    let mut by_spelling: HashMap<String, HashMap<(String, String), Vec<CallRecord>>> =
        HashMap::new();
    for (caller_key, callee_name) in edges {
        // Вызовы, уже взятые точным написанием, повторно не берём.
        if spellings.contains(callee_name) {
            continue;
        }
        let (path, caller) = match caller_key.rsplit_once("::") {
            Some(v) => v,
            None => continue,
        };
        if !by_spelling.contains_key(callee_name) {
            let mut grouped: HashMap<(String, String), Vec<CallRecord>> = HashMap::new();
            let mut rows = st.query(params![callee_name])?;
            while let Some(r) = rows.next()? {
                let c = read_call(r)?;
                grouped
                    .entry((r.get(5)?, c.caller.clone()))
                    .or_default()
                    .push(c);
            }
            by_spelling.insert(callee_name.clone(), grouped);
        }
        let rows = by_spelling
            .get(callee_name)
            .and_then(|g| g.get(&(path.to_string(), caller.to_string())));
        for c in rows.into_iter().flatten() {
            if c.id.is_none_or(|id| seen.insert(id)) {
                out.push(c.clone());
            }
        }
    }
    Ok(())
}

/// Все вызовы процедуры `caller` файла `caller_path`, которым граф вызовов
/// проставил адрес: вызов как записан → `(путь файла определения, имя)`.
///
/// Нужно там, где вызов записан с приёмником (`ОбработкаОбъект.Метод`): по
/// имени целиком его определение не найти, а правило графа адрес проставило.
/// Забираем сразу ВСЕ вызовы процедуры одним запросом (индекс
/// `idx_pcg_caller(repo, caller_proc_key)`): обход `find_path` спрашивает
/// привязки на каждом узле, а вызовов с точкой у процедуры обычно десятки.
/// Ошибки SQL не пробрасываются: при сбое пишем `tracing::warn!` и отдаём то,
/// что успели собрать (как в `qualified_callers`).
pub fn bound_callees(
    storage: &Storage,
    caller_path: &str,
    caller: &str,
) -> HashMap<String, (String, String)> {
    let caller_key = format!("{caller_path}::{caller}");
    let mut out: HashMap<String, (String, String)> = HashMap::new();
    // Запрос кэшируется: обход `find_path` зовёт его на каждый узел графа, и
    // подготовка заново на каждом шаге стоила секунды на крупной базе.
    let rows = match storage
        .conn()
        .prepare_cached(
            "SELECT callee_proc_name, callee_proc_key FROM proc_call_graph \
             WHERE repo = ?1 AND call_type = 'direct' AND caller_proc_key = ?2 \
               AND callee_proc_key IS NOT NULL",
        )
        .and_then(|mut st| {
            let v = st
                .query_map(params![REPO_DEFAULT, caller_key], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        }) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("bound_callees({}, {}): {}", caller_path, caller, e);
            return out;
        }
    };
    for (callee_name, key) in rows {
        // `callee_proc_key` = `<путь файла>::<имя>` — режем по ПОСЛЕДНЕМУ `::`
        // (в самом пути разделитель тоже может встретиться).
        let (path, name) = match key.rsplit_once("::") {
            Some(v) => v,
            None => continue,
        };
        out.insert(callee_name, (path.to_string(), name.to_string()));
    }
    out
}

/// Процедуры `(файл, имя)`, вызовы которых граф привязал к определениям `name`, —
/// те же рёбра, что отдаёт [`bound_callees`], только с другого конца.
pub fn addressed_callers(storage: &Storage, name: &str) -> Result<Vec<(String, String)>> {
    let mut st = storage.conn().prepare_cached(
        "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
         WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_key IN \
             (SELECT f.path || '::' || fn.name FROM functions fn \
              JOIN files f ON f.id = fn.file_id \
              WHERE fn.name IN (SELECT value FROM json_each(?2)))",
    )?;
    let names = crate::declarative_bindings::spellings_json(storage.conn(), name);
    let keys = st.query_map(params![REPO_DEFAULT, names], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for key in keys {
        if let Some((path, caller)) = key?.rsplit_once("::") {
            out.push((path.to_string(), caller.to_string()));
        }
    }
    Ok(out)
}

/// Прочитать строку `calls` в `CallRecord` (`line` в БД — `INTEGER`).
fn read_call(r: &rusqlite::Row<'_>) -> rusqlite::Result<CallRecord> {
    Ok(CallRecord {
        id: Some(r.get(0)?),
        file_id: r.get(1)?,
        caller: r.get(2)?,
        callee: r.get(3)?,
        line: r.get::<_, i64>(4)? as usize,
    })
}
