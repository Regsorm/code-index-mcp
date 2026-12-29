// MCP-tool `find_path_bsl` — находит путь от одной процедуры до другой
// в BSL-графе вызовов: поиск в ширину по `proc_call_graph` с памятью о
// посещённых узлах, потолком рёбер и бюджетом времени.
//
// BSL-специфичный аналог универсального `find_path` (ядро, таблица `calls`):
// `proc_call_graph` богаче — хранит `call_type` и ключи процедур,
// дедуплицирован и repo-scoped. Доступен только для репозиториев с
// `language = "bsl"`.
//
// Ключи процедур — в формате `<rel_path>::<name>` (как caller_proc_key и
// callee_proc_key после резолва, этап 4e). Между хопами обход идёт по
// `COALESCE(callee_proc_key, callee_proc_name)`: по резолвленному адресу цели,
// а где он NULL (нерезолвленный лист) — по сырому имени.
//
// Запрос:
//   from = "base/Documents/РеализацияТоваровУслуг/Ext/ObjectModule.bsl::ОбработкаПроведения"
//   to   = "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl::ЗначениеРеквизитаОбъекта"
//   max_depth = 3
//
// Ответ — список рёбер первого найденного пути (BFS; каждое ребро —
// caller/callee/callee_key/call_type), либо пустой массив если не нашли.
// Используется агентами 1С для анализа «как процедура A может в итоге
// вызвать процедуру B».

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use code_index_core::storage::bsl_spellings;
use rusqlite::params;
use serde_json::{json, Value};

/// Потолок пройденных рёбер: страховка от плотного графа.
const NODE_CAP: usize = 40_000;
/// Бюджет времени на обход. Лучше честный «не досмотрел» с подсказкой,
/// чем зависший на минуты вызов.
const TIME_BUDGET: Duration = Duration::from_secs(5);

pub struct FindPathBslTool;

impl IndexTool for FindPathBslTool {
    fn name(&self) -> &str {
        "find_path_bsl"
    }

    fn description(&self) -> &str {
        "Цепочка вызовов между двумя процедурами 1С за ОДИН вызов. Бери его на \
         вопросы вида «есть ли путь от процедуры A до процедуры B», «как из A \
         попадают в B», «через что вызывается B»: обход по графу делает сервер. \
         НЕ восстанавливай цепочку вручную — перебор get_callers/get_callees по \
         одному узлу с чтением тел стоит десятки вызовов и даёт тот же ответ. \
         Ищет по таблице proc_call_graph. И 'from', и 'to' можно задавать просто \
         ИМЕНЕМ процедуры — сервер сам подберёт подходящие ключи; регистр имени \
         не важен; полный ключ формата '<rel_path>::<name>' тоже принимается и сужает поиск. \
         Возвращает первый найденный \
         путь (BFS) длиной до max_depth (по умолчанию 3) — массив рёбер с \
         caller/callee/callee_key/call_type. Пустой массив, если пути нет. \
         from_found/to_found и from_check/to_check: определена ли процедура в \
         коде (defined, definitions — число одноимённых определений) и есть ли \
         она в графе (in_graph: вызывающая для from, вызываемая для to — так \
         учитываются и платформенные вызовы без определения). При false обход не \
         выполняется: путь не найдётся ни при какой max_depth. \
         BSL-вариант (с видом вызова) универсального find_path. \
         For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "calls",
            summary: "Цепочка вызовов между двумя процедурами 1С",
            example: json!({"from": "ProcessOrder", "to": "CalculateTotal"}),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": {
                    "type": "string",
                    "description": "Алиас репозитория"
                },
                "from": {
                    "type": "string",
                    "description": "caller_proc_key начальной точки в формате '<rel_path>::<name>', например 'base/Documents/РеализацияТоваровУслуг/Ext/ObjectModule.bsl::ОбработкаПроведения'"
                },
                "to": {
                    "type": "string",
                    "description": "Цель: callee_proc_key '<rel_path>::<name>' (для резолвленных) либо голое callee_proc_name (для нерезолвленных листьев)"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Максимальная длина пути (число рёбер). По умолчанию 3.",
                    "default": 3,
                    "minimum": 1,
                    "maximum": 10
                }
            },
            "required": ["repo", "from", "to"]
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
            let from = match args.get("from").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'from' (string)"
                    }));
                }
            };
            let to = match args.get("to").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'to' (string)"
                    }));
                }
            };
            let max_depth: i64 = args
                .get("max_depth")
                .and_then(|v| v.as_i64())
                .unwrap_or(3)
                .clamp(1, 10);

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Recursive CTE по proc_call_graph: обход в ширину, берём первый
            // достигнутый путь. Сортировки по глубине здесь быть НЕ должно:
            // рекурсивный CTE SQLite обходит очередью, то есть первое попадание
            // и есть кратчайшее, а `ORDER BY depth` заставляет материализовать
            // весь достижимый подграф до выбора строки — на живой конфигурации
            // это минуты вместо миллисекунд (поймано замером 28.08.2026).
            //
            // path_json — массив рёбер в порядке обхода. Глубина
            // (`depth`) ограничена max_depth для защиты от
            // экспоненциального взрыва на густых графах.
            // Связь между хопами — `COALESCE(callee_proc_key, callee_proc_name)`:
            // идём по резолвленному адресу цели (`<rel_path>::<name>`), когда он
            // есть (заполняет этап 4e), иначе по сырому имени (нерезолвленный
            // лист / синтетические рёбра без ключа). `from`/`to` принимают тот же
            // ключ `<rel_path>::<name>` (предпочтительно) либо голое имя.
            // 'from' приходит либо полным ключом '<путь>::<имя>', либо голым
            // именем процедуры — модель обычно знает только имя. Голое имя
            // разворачиваем в ключи-кандидаты по суффиксу и пробуем по очереди:
            // без этого вызов молча отвечал «пути нет».
            let from_keys: Vec<String> = if from.contains("::") {
                // Ключ формы внешней обработки до 1.28.0 начинался с имени объекта конфигурации.
                use crate::tools::FormerRef;
                let former = match crate::tools::former_external_ref(conn, &from) {
                    Some(FormerRef::One(key)) => vec![key],
                    Some(FormerRef::Several { names, .. }) => names,
                    None => Vec::new(),
                };
                let same = graph_keys(conn, "caller", &from).unwrap_or_default();
                let mut keys = vec![from.clone()];
                for key in former.into_iter().chain(same) {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                keys
            } else {
                // Само значение пробуем первым: ключ может храниться и голым
                // (нерезолвленные листья, синтетические рёбра).
                let mut keys = vec![from.clone()];
                // Кандидатов держим немного: каждый — отдельный обход графа,
                // а тёзок в конфигурации бывают десятки.
                let mut stmt = match conn.prepare(
                    // Окончание ключа сравнивается буквально: в LIKE знак `_`
                    // имени процедуры — подстановка любого символа.
                    "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
                     WHERE repo = ?1 \
                     AND substr(caller_proc_key, -length('::' || ?2)) = '::' || ?2 LIMIT 5",
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({ "error": format!("database error: {}", e) }),
                        );
                    }
                };
                let collected =
                    match stmt.query_map(params!["default", &from], |r| r.get::<_, String>(0)) {
                        Ok(it) => it.filter_map(Result::ok).collect::<Vec<String>>(),
                        Err(e) => {
                            return crate::tools::wrap_error(
                                json!({ "error": format!("database error: {}", e) }),
                            );
                        }
                    };
                keys.extend(collected);
                match callers_in_any_case(conn, &from, keys) {
                    Ok(keys) => keys,
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({ "error": format!("database error: {}", e) }),
                        );
                    }
                }
            };

            // Существование концов до обхода: процедура определена в коде либо
            // есть в графе (для from — вызывающей, для to — вызываемой, в том
            // числе нерезолвленным платформенным вызовом). Неизвестный конец —
            // опечатка: путь не найдётся ни при какой max_depth.
            let from_check = match endpoint_check(conn, &from, &from_keys, true) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };
            let to_check = match endpoint_check(conn, &to, std::slice::from_ref(&to), false) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };
            let from_found = from_check.found();
            let to_found = to_check.found();
            if !from_found || !to_found {
                let unknown: Vec<String> = [(from_found, &from), (to_found, &to)]
                    .into_iter()
                    .filter(|(found, _)| !found)
                    .map(|(_, name)| format!("'{name}'"))
                    .collect();
                let value = json!({
                    "from": from,
                    "to": to,
                    "found": false,
                    "path": [],
                    "max_depth": max_depth,
                    "from_found": from_found,
                    "to_found": to_found,
                    "from_check": from_check.to_json(),
                    "to_check": to_check.to_json(),
                    "hint": format!(
                        "{} нет ни среди определений процедур, ни в графе вызовов: путь не \
                         найдётся ни при какой max_depth. Проверьте имя (search_terms или \
                         find_symbol) либо задайте полный ключ '<путь>::<имя>'.",
                        unknown.join(" и ")
                    ),
                });
                return crate::tools::wrap_with_meta("find_path_bsl", value, Vec::new());
            }

            // Обход в ширину с памятью о посещённых узлах, потолком и бюджетом
            // времени. Рекурсивный запрос SQLite здесь держать нельзя: он не
            // помнит, где уже был, и на живой конфигурации разрастается
            // экспоненциально — замер 28.08.2026 дал 8 минут на глубине 4 там,
            // где обход с посещёнными отвечает за миллисекунды. Тем же способом
            // и по той же причине переписан обход графа связей данных.
            let mut stmt = match conn.prepare(
                "SELECT callee_proc_name, callee_proc_key, call_type FROM proc_call_graph \
                 WHERE repo = ?1 AND caller_proc_key = ?2",
            ) {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };

            // Перехват расширением записан голым именем исходного метода, а в вызове
            // оно бывает другим регистром. Читается, когда встретилось голое имя.
            let mut overridden: Option<HashMap<String, Vec<String>>> = None;
            let to_folded = to.to_lowercase();
            let to_suffix = format!("::{to}");

            // Рёбра храним плоско: индекс родителя позволяет собрать путь
            // обратным ходом, не копируя его в каждый узел очереди.
            struct Step {
                parent: Option<usize>,
                caller: String,
                callee: String,
                callee_key: Option<String>,
                call_type: String,
            }
            let mut steps: Vec<Step> = Vec::new();
            let mut queue: VecDeque<(String, i64, Option<usize>)> = VecDeque::new();
            let mut visited: HashSet<String> = HashSet::new();
            for key in &from_keys {
                if visited.insert(key.clone()) {
                    queue.push_back((key.clone(), 0, None));
                }
            }

            let started = Instant::now();
            let mut found: Option<(String, Vec<Value>)> = None;
            let mut db_error: Option<String> = None;
            let mut stopped_by_time = false;
            let mut nodes_capped = false;

            'walk: while let Some((node, depth, parent_idx)) = queue.pop_front() {
                if started.elapsed() > TIME_BUDGET {
                    stopped_by_time = true;
                    break;
                }
                if depth >= max_depth {
                    continue;
                }
                let mut names = vec![&node];
                if !node.contains("::") {
                    let known = overridden
                        .get_or_insert_with(|| overridden_names(conn).unwrap_or_default());
                    let same = known.get(&node.to_lowercase());
                    names.extend(same.into_iter().flatten().filter(|name| **name != node));
                }
                let mut rows: Vec<(String, Option<String>, String)> = Vec::new();
                for name in names {
                    let found = stmt.query_map(params!["default", name], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    });
                    match found {
                        Ok(it) => rows.extend(it.filter_map(Result::ok)),
                        Err(e) => {
                            db_error = Some(format!("database error: {}", e));
                            break 'walk;
                        }
                    }
                }
                for (callee, callee_key, call_type) in rows {
                    let link = callee_key.clone().unwrap_or_else(|| callee.clone());
                    steps.push(Step {
                        parent: parent_idx,
                        caller: node.clone(),
                        callee: callee.clone(),
                        callee_key: callee_key.clone(),
                        call_type,
                    });
                    let idx = steps.len() - 1;
                    let hit = same_name(&callee, &to_folded)
                        || callee_key.as_deref().is_some_and(|k| {
                            k.ends_with(&to_suffix)
                                || same_name(k, &to_folded)
                                || k.rsplit_once("::")
                                    .is_some_and(|(_, name)| same_name(name, &to_folded))
                        });
                    if hit {
                        let mut path = Vec::new();
                        // `from_key` — стартовый ключ, с которого пошёл путь:
                        // вызывающий первого ребра. `node` здесь — последний
                        // вызывающий, на пути длиннее одного ребра это
                        // промежуточная процедура, а не начало.
                        let mut root = node.clone();
                        let mut cur = Some(idx);
                        while let Some(i) = cur {
                            let s = &steps[i];
                            path.push(json!({
                                "caller": s.caller,
                                "callee": s.callee,
                                "callee_key": s.callee_key,
                                "call_type": s.call_type,
                            }));
                            root = s.caller.clone();
                            cur = s.parent;
                        }
                        path.reverse();
                        found = Some((root, path));
                        break 'walk;
                    }
                    if steps.len() >= NODE_CAP {
                        nodes_capped = true;
                        break 'walk;
                    }
                    if visited.insert(link.clone()) {
                        queue.push_back((link, depth + 1, Some(idx)));
                    }
                }
            }

            let result_value = if let Some(err) = db_error {
                json!({ "error": err })
            } else if let Some((key, path)) = found {
                json!({
                    "from": from,
                    "from_key": key,
                    "to": to,
                    "found": true,
                    "path": path,
                    "from_found": true,
                    "to_found": true,
                })
            } else {
                // Обход мог оборваться — тогда «пути нет» значит лишь «не
                // досмотрели», и подсказка обязана это различать.
                let hint = if stopped_by_time {
                    "Обход остановлен по времени — «пути нет» отсюда НЕ следует. \
                     Уменьшите max_depth либо задайте более точный конец пути (полный ключ)."
                } else if nodes_capped {
                    "Обход остановлен на потолке узлов — «пути нет» отсюда НЕ следует. \
                     Уменьшите max_depth либо задайте более точный конец пути."
                } else if steps.is_empty() {
                    // Процедура определена, но исходящих вызовов в графе у неё
                    // нет: это не ошибка имени, и глубина тут не поможет.
                    "Процедура 'from' есть, но исходящих вызовов в графе у неё нет — \
                     пути от неё нет ни при какой max_depth. Если имя неоднозначно, \
                     задайте полный ключ '<путь>::<имя>'."
                } else {
                    "Пути нет в пределах max_depth: увеличьте max_depth либо проверьте имя 'to'."
                };
                json!({
                    "from": from,
                    "to": to,
                    "found": false,
                    "path": [],
                    "max_depth": max_depth,
                    "from_keys_tried": from_keys.len(),
                    "walk_stopped_by_time": stopped_by_time,
                    "walk_nodes_capped": nodes_capped,
                    "visited_nodes": visited.len(),
                    "from_found": true,
                    "to_found": true,
                    "from_check": from_check.to_json(),
                    "to_check": to_check.to_json(),
                    "hint": hint,
                })
            };
            crate::tools::wrap_with_meta("find_path_bsl", result_value, Vec::new())
        })
    }
}

/// Совпадает ли имя без учёта регистра с `folded` (уже в нижнем). Сравнение идёт до
/// первого различия и без новых строк: обход проверяет так десятки тысяч рёбер.
fn same_name(name: &str, folded: &str) -> bool {
    name.chars().flat_map(char::to_lowercase).eq(folded.chars())
}

/// Дополнить начала пути процедурами и событиями, чьё имя отличается от `from` только
/// регистром. Найденные по точному имени (`keys`) остаются первыми.
fn callers_in_any_case(
    conn: &rusqlite::Connection,
    from: &str,
    mut keys: Vec<String>,
) -> anyhow::Result<Vec<String>> {
    // Не больше пяти процедур и событий: каждая — отдельный обход графа. Голые имена
    // (исходные методы перехватов) места не занимают.
    const LIMIT: usize = 5;
    let add = |key: String, keys: &mut Vec<String>| {
        let taken = keys.iter().filter(|known| known.contains("::")).count();
        if (taken < LIMIT || !key.contains("::")) && !keys.contains(&key) {
            keys.push(key);
        }
    };
    for name in graph_keys(conn, "caller", from)? {
        add(name, &mut keys);
    }
    let mut modules = conn.prepare(
        "SELECT f.path FROM functions p JOIN files f ON f.id = p.file_id \
         WHERE p.name = ?1 AND f.language = 'bsl' AND EXISTS (SELECT 1 FROM proc_call_graph g \
             WHERE g.repo = 'default' AND g.caller_proc_key = f.path || '::' || p.name) \
         ORDER BY f.path LIMIT 5",
    )?;
    for name in bsl_spellings(conn, "function", from)? {
        if name == from {
            continue;
        }
        for path in modules.query_map([&name], |r| r.get::<_, String>(0))? {
            add(format!("{}::{name}", path?), &mut keys);
        }
    }
    if keys.iter().any(|key| key.contains("::")) {
        return Ok(keys);
    }
    // Событие формы или подписки: таких ключей на порядок меньше, чем процедур.
    let mut events = conn.prepare(
        "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
         WHERE repo = 'default' AND (caller_proc_key >= 'form::' AND caller_proc_key < 'form:;' \
             OR caller_proc_key >= 'event::' AND caller_proc_key < 'event:;') \
           AND lower(substr(caller_proc_key, -length('::' || ?1))) = lower('::' || ?1) LIMIT 5",
    )?;
    for key in events.query_map([from], |r| r.get::<_, String>(0))? {
        add(key?, &mut keys);
    }
    Ok(keys)
}

/// Ключи графа (`side` — `caller` или `callee`), равные `name` без учёта регистра. Если
/// есть точный, других не ищем: путь файла у ключа один.
fn graph_keys(conn: &rusqlite::Connection, side: &str, name: &str) -> anyhow::Result<Vec<String>> {
    if name.contains("::") {
        let sql = format!(
            "SELECT 1 FROM proc_call_graph \
             WHERE repo = 'default' AND {side}_proc_key IS NOT NULL AND {side}_proc_key = ?1"
        );
        if conn.prepare_cached(&sql)?.exists([name])? {
            return Ok(vec![name.to_string()]);
        }
    }
    bsl_spellings(conn, &format!("graph_{side}"), name)
}

/// Исходные методы перехватов расширений: имя в нижнем регистре → как записано.
fn overridden_names(conn: &rusqlite::Connection) -> rusqlite::Result<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
         WHERE repo = 'default' AND call_type = 'extension_override' AND call_type <> 'direct'",
    )?;
    let mut names: HashMap<String, Vec<String>> = HashMap::new();
    for name in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let name = name?;
        names.entry(name.to_lowercase()).or_default().push(name);
    }
    Ok(names)
}

/// Есть ли конец пути: определения процедуры в коде и присутствие в графе.
struct EndpointCheck {
    /// Число определений процедуры с таким именем (у полного ключа — в его
    /// модуле).
    definitions: i64,
    /// Есть в графе: для начала пути — вызывающей, для цели — вызываемой.
    in_graph: bool,
}

impl EndpointCheck {
    fn found(&self) -> bool {
        self.definitions > 0 || self.in_graph
    }

    fn to_json(&self) -> Value {
        json!({
            "defined": self.definitions > 0,
            "definitions": self.definitions,
            "in_graph": self.in_graph,
        })
    }
}

/// Проверить конец пути. `name` — как передан: полный ключ `<путь>::<имя>`
/// либо голое имя. `keys` — ключи, по которым ищется вызывающая (начало) или
/// вызываемая (цель) с теми же правилами совпадения, что у обхода. Регистр имени не важен.
fn endpoint_check(
    conn: &rusqlite::Connection,
    name: &str,
    keys: &[String],
    caller: bool,
) -> anyhow::Result<EndpointCheck> {
    let definitions: i64 = match name.split_once("::") {
        Some((path, proc_name)) => conn.query_row(
            "SELECT COUNT(*) FROM functions f JOIN files fi ON fi.id = f.file_id \
             WHERE fi.path = ?1 AND length(f.name) = length(?2) AND lower(f.name) = lower(?2)",
            params![path, proc_name],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM functions WHERE name IN (SELECT value FROM json_each(?1))",
            params![crate::declarative_bindings::spellings_json(conn, name)],
            |r| r.get(0),
        )?,
    };
    let mut in_graph = false;
    if caller {
        for key in keys {
            in_graph = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM proc_call_graph \
                 WHERE repo = 'default' AND caller_proc_key = ?1)",
                params![key],
                |r| r.get(0),
            )?;
            if in_graph {
                break;
            }
        }
    } else {
        // Адрес цели — по индексу; голое имя без определения (платформенный
        // или нерезолвленный вызов) — по имени вызова и окончанию ключа, как
        // совпадение в обходе (`ends_with`): буквально, без подстановок LIKE.
        in_graph = !graph_keys(conn, "callee", name)?.is_empty();
        if !in_graph && definitions == 0 && !name.contains("::") {
            let mut called = bsl_spellings(conn, "callee", name)?;
            called.retain(|spelling| spelling != name);
            // Другие написания проверяются, только если они в коде есть: просмотр
            // идёт по всему графу.
            let others = match called.is_empty() {
                true => "",
                false => "OR callee_proc_name IN (SELECT value FROM json_each(?2))",
            };
            in_graph = conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM proc_call_graph WHERE repo = 'default' \
                     AND ?2 IS NOT NULL AND (callee_proc_name = ?1 {others} \
                     OR substr(callee_proc_key, -length('::' || ?1)) = '::' || ?1))"
                ),
                params![name, json!(called).to_string()],
                |r| r.get(0),
            )?;
        }
        if !in_graph && definitions == 0 && name.contains(['.', ':']) {
            // Обработчик формы (`<владелец>::<форма>::<имя>`) или подписки
            // (`CommonModule.<модуль>.<имя>`): таких рёбер на порядок меньше.
            in_graph = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM proc_call_graph WHERE repo = 'default' \
                 AND call_type IN ('form_event', 'subscription', 'extension_override') \
                 AND call_type <> 'direct' AND lower(callee_proc_name) = lower(?1))",
                params![name],
                |r| r.get(0),
            )?;
        }
    }
    Ok(EndpointCheck {
        definitions,
        in_graph,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Регистр имени в `from`, `to` и в самом коде на путь не влияет (#234).
    #[tokio::test]
    async fn path_ignores_name_case() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        storage
            .conn()
            .execute_batch(
                "INSERT INTO files (id, path, content_hash, language) VALUES
                     (1, 'М/Module.bsl', 'h', 'bsl'), (2, 'Р/Module.bsl', 'h', 'bsl');
                 INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                     (1, 'Начать', 1, 2), (1, 'Средняя', 3, 4), (2, 'Расш_Цель', 1, 2);
                 INSERT INTO calls (file_id, caller, callee, line) VALUES
                     (1, 'Начать', 'СРЕДНЯЯ', 1), (1, 'Средняя', 'ЦЕЛЬ', 3);
                 INSERT INTO proc_call_graph
                     (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES
                     ('default', 'form::О.Х::Ф::ПриОткрытии', 'О.Х::Ф::Начать', 'М/Module.bsl::Начать', 'form_event'),
                     ('default', 'М/Module.bsl::Начать', 'СРЕДНЯЯ', 'М/Module.bsl::Средняя', 'direct'),
                     ('default', 'М/Module.bsl::Средняя', 'ЦЕЛЬ', NULL, 'direct'),
                     ('default', 'Цель', 'Расш_Цель', 'Р/Module.bsl::Расш_Цель', 'extension_override');",
            )
            .unwrap();
        let pool = code_index_core::storage::StoragePool::single(storage);
        for (from, to, edges) in [
            ("Начать", "Средняя", 1),
            ("НАЧАТЬ", "средняя", 1),
            ("м/module.bsl::начать", "М/Module.bsl::СРЕДНЯЯ", 1),
            ("приоткрытии", "средняя", 2),
            ("начать", "цель", 2),
            // Перехват записан именем исходного метода, вызов — другим регистром.
            ("начать", "расш_цель", 3),
            // Цель — обработчик формы под именем, каким его хранит граф.
            ("ПриОткрытии", "о.х::ф::начать", 1),
        ] {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            let res = FindPathBslTool
                .execute(json!({ "from": from, "to": to, "max_depth": 5 }), ctx)
                .await;
            let path = res["result"]["path"].as_array().map(Vec::len);
            assert_eq!(path, Some(edges), "{from} → {to}: {res}");
        }
    }
}
