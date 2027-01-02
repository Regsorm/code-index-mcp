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

use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::storage::bsl_spellings;
use rusqlite::params;
use serde_json::{json, Value};

/// Потолок пройденных рёбер: страховка от плотного графа.
const NODE_CAP: usize = 40_000;
/// То же для каждой стороны поиска от всех тёзок начала: имя события носят тысячи процедур.
const NAMESAKES_NODE_CAP: usize = 400_000;
/// Столько узлов обход от тёзок идёт один: близкий путь находится раньше, чем
/// собраны вызовы популярной цели.
const FORWARD_FIRST: usize = if cfg!(test) { 1 } else { 200 };
/// Цель, которую зовут из большего числа мест (`НСтр`), назад не обходится.
const TARGET_CALLS: i64 = 20_000;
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
            let mut from_keys: Vec<String> = if from.contains("::") {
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
                // Сначала первые пять тёзок по ключу, остальные — вторым проходом.
                match first_callers(conn, &from) {
                    Ok(found) => keys.extend(found),
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({ "error": format!("database error: {}", e) }),
                        );
                    }
                }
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
            // Имя как передано стоит первым ключом, даже если такого ключа в графе нет:
            // обход от него пуст и началом пути не считается.
            match graph_keys(conn, "caller", &from) {
                Ok(keys) if !keys.contains(&from) => from_keys.retain(|key| *key != from),
                Ok(_) => {}
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            }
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
            //
            // Сначала обход идёт от первых тёзок начала: найденный так путь прежний.
            // Не нашёлся — ищем от всех остальных; если цель никто не вызывает, незачем.
            let started = Instant::now();
            let graph = Graph::new(conn, &from, &to, max_depth);
            let mut first = Walk::new(true, NODE_CAP, from_keys.iter().cloned());
            let mut starts = from_keys.len();
            let mut visited_nodes = 0;
            let mut no_calls = false;
            let searched = first.run(&graph, started).and_then(|end| {
                visited_nodes = first.visited.len();
                no_calls = first.steps.is_empty();
                if !matches!(end, End::NoPath) || from.contains("::") || !to_check.in_graph {
                    return Ok(end);
                }
                let rest = procedures_named(conn, &from)?;
                let rest = rest.into_iter().filter(|key| !from_keys.contains(key));
                let mut forward = Walk::new(true, NAMESAKES_NODE_CAP, rest);
                starts += forward.queue.len();
                let (end, events, backward) = meet(&graph, &mut forward, &from_keys, started)?;
                starts += events;
                visited_nodes += forward.visited.len() + backward;
                no_calls &= forward.steps.is_empty() && forward.queue.is_empty();
                Ok(end)
            });
            let (mut stopped_by_time, mut nodes_capped) = (false, false);
            let mut found: Option<(String, Vec<Value>)> = None;
            let mut db_error: Option<String> = None;
            match searched {
                Ok(End::Path(edges)) => {
                    // `from_key` — стартовый ключ, с которого пошёл путь: вызывающий
                    // первого ребра, а не последнего.
                    let root = edges[0].caller.clone();
                    found = Some((root, edges.into_iter().map(Edge::into_json).collect()));
                }
                Ok(End::NoPath) => {}
                Ok(End::Time) => stopped_by_time = true,
                Ok(End::Capped) => nodes_capped = true,
                Err(e) => db_error = Some(format!("database error: {}", e)),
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
                } else if no_calls {
                    // Процедура определена, но исходящих вызовов в графе у неё
                    // нет: это не ошибка имени, и глубина тут не поможет.
                    "Процедура 'from' есть, но исходящих вызовов в графе у неё нет — \
                     пути от неё нет ни при какой max_depth. Если имя неоднозначно, \
                     задайте полный ключ '<путь>::<имя>'."
                } else if !to_check.in_graph {
                    "Процедуру 'to' в графе никто не вызывает: пути к ней нет ни при какой \
                     max_depth. Вызов по строке и через Выполнить граф не видит."
                } else {
                    "Пути нет в пределах max_depth: увеличьте max_depth либо проверьте имя 'to'."
                };
                json!({
                    "from": from,
                    "to": to,
                    "found": false,
                    "path": [],
                    "max_depth": max_depth,
                    "from_keys_tried": starts,
                    "walk_stopped_by_time": stopped_by_time,
                    "walk_nodes_capped": nodes_capped,
                    "visited_nodes": visited_nodes,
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

/// Первые пять вызывающих с точным именем `from` в порядке ключей графа.
fn first_callers(conn: &rusqlite::Connection, from: &str) -> anyhow::Result<Vec<String>> {
    // У редкого имени просмотр графа не останавливается на пятом ключе и проходит его
    // весь (ut: до 0,9 с), поэтому процедуры берутся по индексу имён. У частого, наоборот,
    // первые пять встречаются сразу. Имени без определений (`<module>`) в индексе имён
    // нет ни в каком регистре — его ищет тоже просмотр.
    const FREQUENT: i64 = 300;
    let defined: i64 = conn
        .prepare_cached("SELECT count(*) FROM (SELECT 1 FROM functions WHERE name = ?1 LIMIT ?2)")?
        .query_row(params![from, FREQUENT + 1], |r| r.get(0))?;
    if defined > FREQUENT || (defined == 0 && bsl_spellings(conn, "function", from)?.is_empty()) {
        let mut stmt = conn.prepare_cached(
            // Окончание ключа сравнивается буквально: в LIKE знак `_`
            // имени процедуры — подстановка любого символа.
            "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
             WHERE repo = 'default' \
             AND substr(caller_proc_key, -length('::' || ?1)) = '::' || ?1 LIMIT 5",
        )?;
        let keys = stmt.query_map([from], |r| r.get(0))?;
        return Ok(keys.collect::<rusqlite::Result<_>>()?);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT f.path || '::' || p.name FROM functions p JOIN files f ON f.id = p.file_id \
         WHERE p.name = ?1 AND EXISTS (SELECT 1 FROM proc_call_graph g \
             WHERE g.repo = 'default' AND g.caller_proc_key = f.path || '::' || p.name)",
    )?;
    let keys = stmt.query_map([from], |r| r.get(0))?;
    let mut keys: Vec<String> = keys.collect::<rusqlite::Result<_>>()?;
    let suffix = format!("::{from}");
    let events = events_named(conn, &from.to_lowercase())?;
    keys.extend(events.into_iter().filter(|key| key.ends_with(&suffix)));
    keys.sort_unstable();
    keys.truncate(5);
    Ok(keys)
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

/// Чем кончился обход.
enum End {
    Path(Vec<Edge>),
    NoPath,
    Time,
    Capped,
}

/// Ребро графа вызовов.
#[derive(Clone)]
struct Edge {
    caller: String,
    callee: String,
    callee_key: Option<String>,
    call_type: String,
}

impl Edge {
    fn read(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        let callee: String = row.get(1)?;
        Ok(Self {
            caller: row.get(0)?,
            callee: crate::index_extras::written_callee(&callee).to_string(),
            callee_key: row.get(2)?,
            call_type: row.get(3)?,
        })
    }

    fn into_json(self) -> Value {
        json!({
            "caller": self.caller,
            "callee": self.callee,
            "callee_key": self.callee_key,
            "call_type": self.call_type,
        })
    }
}

/// Граф вызовов и концы пути, к которым его обходят.
struct Graph<'a> {
    conn: &'a rusqlite::Connection,
    to: &'a str,
    from_folded: String,
    to_folded: String,
    to_suffix: String,
    max_depth: i64,
    /// Перехват расширением записан голым именем исходного метода, а в вызове
    /// оно бывает другим регистром. Читается, когда встретилось голое имя.
    overridden: std::cell::OnceCell<HashMap<String, Vec<String>>>,
}

impl<'a> Graph<'a> {
    fn new(conn: &'a rusqlite::Connection, from: &str, to: &'a str, max_depth: i64) -> Self {
        Self {
            conn,
            to,
            from_folded: from.to_lowercase(),
            to_folded: to.to_lowercase(),
            to_suffix: format!("::{to}"),
            max_depth,
            overridden: std::cell::OnceCell::new(),
        }
    }

    /// Вызовы из узла.
    fn callees(&self, node: &str) -> anyhow::Result<Vec<Edge>> {
        let mut names = vec![node];
        if !node.contains("::") {
            let known = self
                .overridden
                .get_or_init(|| overridden_names(self.conn).unwrap_or_default());
            let same = known.get(&node.to_lowercase());
            names.extend(
                same.into_iter()
                    .flatten()
                    .filter(|name| *name != node)
                    .map(String::as_str),
            );
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT caller_proc_key, callee_proc_name, callee_proc_key, call_type \
             FROM proc_call_graph WHERE repo = 'default' AND caller_proc_key = ?1",
        )?;
        let mut edges = Vec::new();
        for name in names {
            for edge in stmt.query_map([name], Edge::read)? {
                // Вызывающим назван узел пути, а не другое написание того же имени.
                edges.push(Edge {
                    caller: node.to_string(),
                    ..edge?
                });
            }
        }
        Ok(edges)
    }

    /// Вызовы узла: по адресу, а голого имени — вызовы без адреса. `None` — их слишком много.
    fn callers(&self, node: &str) -> anyhow::Result<Option<Vec<Edge>>> {
        if !node.contains("::") {
            return self.calls_by_name(node, true);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT caller_proc_key, callee_proc_name, callee_proc_key, call_type \
             FROM proc_call_graph WHERE repo = 'default' AND callee_proc_key IS NOT NULL \
                 AND callee_proc_key = ?1 ORDER BY caller_proc_key, callee_proc_name",
        )?;
        let edges = stmt.query_map([node], Edge::read)?;
        Ok(Some(edges.collect::<rusqlite::Result<_>>()?))
    }

    /// Рёбра, где вызов записан как `name`, в любом регистре; `unresolved` — только без
    /// адреса. Имена вызовов берутся по индексу `calls`: у графа такого индекса нет.
    /// `None` — мест больше [`TARGET_CALLS`].
    fn calls_by_name(&self, name: &str, unresolved: bool) -> anyhow::Result<Option<Vec<Edge>>> {
        let calls = json!(bsl_spellings(self.conn, "callee", name)?).to_string();
        let sites: i64 = self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM (SELECT 1 FROM json_each(?1) n \
                     CROSS JOIN calls c ON c.callee = n.value LIMIT ?2)",
            )?
            .query_row(params![calls, TARGET_CALLS + 1], |r| r.get(0))?;
        if sites > TARGET_CALLS {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare_cached(
            // К имени бывает приписка `@Модуль:строки`; 'A' — следующий за '@' знак.
            "SELECT DISTINCT g.caller_proc_key, g.callee_proc_name, g.callee_proc_key, g.call_type \
             FROM json_each(?1) n \
             CROSS JOIN calls c ON c.callee = n.value \
             CROSS JOIN files f ON f.id = c.file_id \
             CROSS JOIN proc_call_graph g ON g.repo = 'default' \
                 AND g.caller_proc_key = f.path || '::' || c.caller \
                 AND g.callee_proc_name >= c.callee AND g.callee_proc_name < c.callee || 'A' \
             WHERE (g.callee_proc_name = c.callee \
                     OR substr(g.callee_proc_name, 1, length(c.callee) + 1) = c.callee || '@') \
                 AND (?2 = 0 OR g.callee_proc_key IS NULL) \
             ORDER BY 1, 2",
        )?;
        let edges = stmt.query_map(params![calls, unresolved], Edge::read)?;
        let mut edges: Vec<Edge> = edges.collect::<rusqlite::Result<_>>()?;
        // Связи, которых в коде нет: перехват, а у имени с владельцем — форма и подписка.
        let mut declared = self.conn.prepare_cached(
            "SELECT caller_proc_key, callee_proc_name, callee_proc_key, call_type \
             FROM proc_call_graph WHERE repo = 'default' AND call_type <> 'direct' \
                 AND call_type IN ('extension_override', ?3, ?4) \
                 AND (?2 = 0 OR callee_proc_key IS NULL) \
                 AND lower(callee_proc_name) = lower(?1) \
             ORDER BY 1, 2",
        )?;
        let owned = name.contains(['.', ':']);
        let kind = |kind: &'static str| if owned { kind } else { "extension_override" };
        let args = params![name, unresolved, kind("form_event"), kind("subscription")];
        for edge in declared.query_map(args, Edge::read)? {
            edges.push(edge?);
        }
        Ok(Some(edges))
    }

    /// Ведёт ли ребро в цель.
    fn is_target(&self, edge: &Edge) -> bool {
        same_name(&edge.callee, &self.to_folded)
            || edge.callee_key.as_deref().is_some_and(|k| {
                k.ends_with(&self.to_suffix)
                    || same_name(k, &self.to_folded)
                    || k.rsplit_once("::")
                        .is_some_and(|(_, name)| same_name(name, &self.to_folded))
            })
    }

    /// Начало ли пути этот вызывающий: имя процедуры, события или перехваченного метода.
    fn is_start(&self, caller: &str) -> bool {
        let name = caller.rsplit_once("::").map_or(caller, |(_, name)| name);
        same_name(name, &self.from_folded)
    }
}

/// Обход в ширину: вперёд от начал пути либо назад от цели.
struct Walk {
    forward: bool,
    cap: usize,
    capped: bool,
    // Рёбра хранятся плоско: индекс предыдущего позволяет собрать путь обратным
    // ходом, не копируя его в каждый узел очереди.
    steps: Vec<(Option<usize>, Edge)>,
    queue: VecDeque<(String, i64, Option<usize>)>,
    visited: HashSet<String>,
}

impl Walk {
    fn new(forward: bool, cap: usize, starts: impl IntoIterator<Item = String>) -> Self {
        let mut walk = Self {
            forward,
            cap,
            capped: false,
            steps: Vec::new(),
            queue: VecDeque::new(),
            visited: HashSet::new(),
        };
        walk.add_starts(starts);
        walk
    }

    fn add_starts(&mut self, starts: impl IntoIterator<Item = String>) {
        for key in starts {
            if self.visited.insert(key.clone()) {
                self.queue.push_back((key, 0, None));
            }
        }
    }

    /// Раскрыть следующий узел; путь — если дошли до другого конца.
    fn advance(&mut self, graph: &Graph) -> anyhow::Result<Option<Vec<Edge>>> {
        let Some((node, depth, parent)) = self.queue.pop_front() else {
            return Ok(None);
        };
        if depth >= graph.max_depth {
            return Ok(None);
        }
        let edges = match self.forward {
            true => Some(graph.callees(&node)?),
            false => graph.callers(&node)?,
        };
        let Some(edges) = edges else {
            // Часть вызовов не пройдена: вывод «пути нет» по этой стороне делать нельзя.
            self.capped = true;
            self.queue.clear();
            return Ok(None);
        };
        Ok(self.take(graph, edges, depth, parent))
    }

    fn take(
        &mut self,
        graph: &Graph,
        edges: Vec<Edge>,
        depth: i64,
        parent: Option<usize>,
    ) -> Option<Vec<Edge>> {
        for edge in edges {
            let (next, hit) = if self.forward {
                let next = edge.callee_key.as_ref().unwrap_or(&edge.callee);
                (next.clone(), graph.is_target(&edge))
            } else {
                (edge.caller.clone(), graph.is_start(&edge.caller))
            };
            self.steps.push((parent, edge));
            let last = self.steps.len() - 1;
            if hit {
                return Some(self.path(last));
            }
            if self.steps.len() >= self.cap {
                self.capped = true;
                self.queue.clear();
                return None;
            }
            if self.visited.insert(next.clone()) {
                self.queue.push_back((next, depth + 1, Some(last)));
            }
        }
        None
    }

    fn path(&self, last: usize) -> Vec<Edge> {
        let mut path = Vec::new();
        let mut cur = Some(last);
        while let Some(i) = cur {
            let (previous, edge) = &self.steps[i];
            path.push(edge.clone());
            cur = *previous;
        }
        // Назад от цели рёбра собираются уже в порядке пути.
        if self.forward {
            path.reverse();
        }
        path
    }

    fn run(&mut self, graph: &Graph, started: Instant) -> anyhow::Result<End> {
        while !self.queue.is_empty() {
            if started.elapsed() > TIME_BUDGET {
                return Ok(End::Time);
            }
            if let Some(path) = self.advance(graph)? {
                return Ok(End::Path(path));
            }
        }
        Ok(if self.capped {
            End::Capped
        } else {
            End::NoPath
        })
    }
}

/// Путь от всех тёзок начала: вперёд от них, а после [`FORWARD_FIRST`] узлов ещё и назад от
/// цели, по узлу по очереди. Имя события носят тысячи процедур, и вперёд пришлось бы пройти
/// полграфа; популярную цель так же дорого проходить назад. Ответ даёт сторона, которая
/// кончит раньше: нашла путь или обошла всё своё. Возвращает ещё число начал-событий и
/// узлов, пройденных назад.
fn meet(
    graph: &Graph,
    forward: &mut Walk,
    done: &[String],
    started: Instant,
) -> anyhow::Result<(End, usize, usize)> {
    let mut backward: Option<Walk> = None;
    let mut events: Option<usize> = None;
    let mut expanded = 0usize;
    let end = loop {
        if started.elapsed() > TIME_BUDGET {
            break End::Time;
        }
        if forward.queue.is_empty() && !forward.capped {
            // События с этим именем ищутся просмотром подряд: только когда кончились процедуры.
            if events.is_some() {
                break End::NoPath;
            }
            let found = events_named(graph.conn, &graph.from_folded)?;
            forward.add_starts(found.into_iter().filter(|key| !done.contains(key)));
            events = Some(forward.queue.len());
            continue;
        }
        if let Some(path) = forward.advance(graph)? {
            break End::Path(path);
        }
        expanded += 1;
        if expanded < FORWARD_FIRST && !forward.capped {
            continue;
        }
        if backward.is_none() {
            let (walk, path) = back_from_target(graph)?;
            backward = Some(walk);
            if let Some(path) = path {
                break End::Path(path);
            }
        }
        let Some(back) = &mut backward else { continue };
        if let Some(path) = back.advance(graph)? {
            break End::Path(path);
        }
        if back.queue.is_empty() {
            if !back.capped {
                break End::NoPath;
            }
            if forward.capped {
                break End::Capped;
            }
        }
    };
    let backward = backward.map_or(0, |walk| walk.visited.len());
    Ok((end, events.unwrap_or(0), backward))
}

/// Обход назад от цели: её определения и места, где вызов записан её именем.
fn back_from_target(graph: &Graph) -> anyhow::Result<(Walk, Option<Vec<Edge>>)> {
    let Some(calls) = graph.calls_by_name(graph.to, false)? else {
        let mut walk = Walk::new(false, NAMESAKES_NODE_CAP, []);
        walk.capped = true;
        return Ok((walk, None));
    };
    let targets = match graph.to.contains("::") {
        true => graph_keys(graph.conn, "callee", graph.to)?,
        false => procedures_named(graph.conn, graph.to)?,
    };
    let mut walk = Walk::new(false, NAMESAKES_NODE_CAP, targets);
    let path = walk.take(graph, calls, 0, None);
    Ok((walk, path))
}

/// Ключи всех процедур модулей 1С с этим именем. Регистр имени не важен.
fn procedures_named(conn: &rusqlite::Connection, name: &str) -> anyhow::Result<Vec<String>> {
    let names = crate::declarative_bindings::spellings_json(conn, name);
    let mut stmt = conn.prepare(
        "SELECT f.path || '::' || p.name FROM functions p JOIN files f ON f.id = p.file_id \
         WHERE p.name IN (SELECT value FROM json_each(?1)) AND f.language = 'bsl' \
         ORDER BY f.path",
    )?;
    let keys = stmt.query_map([names], |r| r.get(0))?;
    Ok(keys.collect::<rusqlite::Result<_>>()?)
}

/// Ключи событий форм и подписок с этим именем (`folded` — в нижнем регистре).
fn events_named(conn: &rusqlite::Connection, folded: &str) -> anyhow::Result<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for (low, high) in [("event::", "event:;"), ("form::", "form:;")] {
        let mut stmt = conn.prepare_cached(
            "SELECT caller_proc_key FROM proc_call_graph \
             WHERE repo = 'default' AND caller_proc_key >= ?1 AND caller_proc_key < ?2 \
             ORDER BY caller_proc_key",
        )?;
        let mut rows = stmt.query([low, high])?;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(0)?.as_str()?;
            let named = key
                .rsplit_once("::")
                .is_some_and(|(_, name)| same_name(name, folded));
            if named && found.last().is_none_or(|last| last != key) {
                found.push(key.to_owned());
            }
        }
    }
    Ok(found)
}

/// Вызывает ли кто-нибудь процедуру `name`: по адресу
/// определения, голым именем или перехватом расширения, как совпадение в обходе.
/// Все поиски — по индексам.
fn is_called(conn: &rusqlite::Connection, name: &str) -> anyhow::Result<bool> {
    let definitions = crate::declarative_bindings::spellings_json(conn, name);
    let by_address = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM json_each(?1) n \
             CROSS JOIN functions p ON p.name = n.value \
             CROSS JOIN files f ON f.id = p.file_id \
             CROSS JOIN proc_call_graph g ON g.repo = 'default' \
                 AND g.callee_proc_key IS NOT NULL \
                 AND g.callee_proc_key = f.path || '::' || p.name)",
        [definitions],
        |r| r.get(0),
    )?;
    if by_address {
        return Ok(true);
    }
    // Вызов без адреса граф хранит под тем именем, что записано в коде.
    let calls = bsl_spellings(conn, "callee", name)?;
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM json_each(?1) n \
             CROSS JOIN calls c ON c.callee = n.value \
             CROSS JOIN files f ON f.id = c.file_id \
             CROSS JOIN proc_call_graph g ON g.repo = 'default' \
                 AND g.caller_proc_key = f.path || '::' || c.caller \
                 AND g.callee_proc_name = c.callee) \
             OR EXISTS(SELECT 1 FROM proc_call_graph WHERE repo = 'default' \
                 AND call_type = 'extension_override' AND call_type <> 'direct' \
                 AND lower(callee_proc_name) = lower(?2))",
        params![json!(calls).to_string(), name],
        |r| r.get(0),
    )?)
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
        in_graph = !graph_keys(conn, "callee", name)?.is_empty()
            || (definitions > 0 && !name.contains("::") && is_called(conn, name)?);
        if !in_graph && definitions == 0 && !name.contains("::") {
            in_graph = is_called(conn, name)?;
        }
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

    /// Голое имя начала — это все процедуры с этим именем, а не первые пять.
    #[tokio::test]
    async fn bare_name_starts_from_every_namesake() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let mut sql = String::new();
        for i in 1..=8 {
            // Путь к общей цели есть у всех, к своей процедуре — у каждого свой.
            sql += &format!(
                "INSERT INTO files (id, path, content_hash, language) VALUES ({i}, 'Д{i}/Module.bsl', 'h', 'bsl');
                 INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                     ({i}, 'Провести', 1, 2), ({i}, 'Своя{i}', 3, 4), ({i}, 'Лишняя{i}', 5, 6);
                 INSERT INTO calls (file_id, caller, callee, line) VALUES
                     ({i}, 'Провести', 'Своя{i}', 1), ({i}, 'Своя{i}', 'Общая', 3);
                 INSERT INTO proc_call_graph
                     (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES
                     ('default', 'Д{i}/Module.bsl::Провести', 'Своя{i}', 'Д{i}/Module.bsl::Своя{i}', 'direct'),
                     ('default', 'Д{i}/Module.bsl::Своя{i}', 'Общая', NULL, 'direct');"
            );
        }
        sql += "INSERT INTO files (id, path, content_hash, language) VALUES (9, 'Р/Module.bsl', 'h', 'bsl');
             INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                 (9, 'Р_Провести', 1, 2), (9, 'Иная', 3, 4), (9, 'Чужая', 5, 6);
             INSERT INTO calls (file_id, caller, callee, line) VALUES (9, 'Иная', 'Чужая', 3);
             INSERT INTO proc_call_graph
                 (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES
                 ('default', 'Провести', 'Р_Провести', 'Р/Module.bsl::Р_Провести', 'extension_override'),
                 ('default', 'Р/Module.bsl::Иная', 'Чужая', 'Р/Module.bsl::Чужая', 'direct');";
        storage.conn().execute_batch(&sql).unwrap();
        let pool = code_index_core::storage::StoragePool::single(storage);
        static TOOL: FindPathBslTool = FindPathBslTool;
        let ask = |from: &'static str, to: &'static str| {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            TOOL.execute(json!({ "from": from, "to": to }), ctx)
        };
        for from in ["Провести", "ПРОВЕСТИ"] {
            let far = ask(from, "Своя8").await;
            assert_eq!(far["result"]["path"].as_array().unwrap().len(), 1, "{far}");
            assert_eq!(far["result"]["from_key"], "Д8/Module.bsl::Провести");
            // Путь, который находился и раньше, прежний: от первой процедуры.
            let common = ask(from, "Общая").await;
            assert_eq!(common["result"]["from_key"], "Д1/Module.bsl::Провести");

            // Цель определена, но её никто не вызывает: max_depth не поможет.
            let none = ask(from, "Лишняя8").await;
            let none = &none["result"];
            assert_eq!(none["to_check"]["in_graph"], false, "{none}");
            assert!(none["hint"].as_str().unwrap().contains("никто не вызывает"));

            // Цель вызывают, но не отсюда: проверены все тёзки, и число от регистра не зависит.
            let back = ask(from, "Провести").await;
            assert_eq!(back["result"]["found"], false, "{back}");
        }
        let called = ask("Своя1", "Своя8").await;
        assert_eq!(called["result"]["to_check"]["in_graph"], true, "{called}");
        assert!(called["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("max_depth"));
        let tried = |answer: &Value| answer["result"]["from_keys_tried"].clone();
        // Имя перехвачено расширением: в графе есть и голый ключ. Путь к «Чужая» есть не
        // отсюда, так что проверены все начала, и числа от регистра имени не зависят.
        let (upper, exact) = (
            ask("ПРОВЕСТИ", "Чужая").await,
            ask("Провести", "Чужая").await,
        );
        assert_eq!(exact["result"]["found"], false, "{exact}");
        assert_eq!(tried(&exact), 9, "{exact}");
        for field in ["from_keys_tried", "visited_nodes", "to_check", "hint"] {
            assert_eq!(upper["result"][field], exact["result"][field], "{field}");
        }
        let (upper, exact) = (ask("СВОЯ1", "Своя8").await, ask("Своя1", "Своя8").await);
        assert_eq!(tried(&upper), 1, "{upper}");
        assert_eq!(
            upper["result"]["visited_nodes"],
            exact["result"]["visited_nodes"]
        );
    }
}
