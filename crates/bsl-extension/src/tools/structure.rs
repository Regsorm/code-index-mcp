// Структурные инструменты: контекст вызовов и скелет кода.
//
// Три инструмента ступени B:
//   * `query_call_sites` — вызовы с фильтром по контексту (в цикле, в
//     `Попытке`, глубина вложенности);
//   * `get_node_structure` — скелет процедуры: циклы, `Попытка`, ветки, с
//     ограничением глубины;
//   * `get_line_context` — что находится на строке: процедура, блоки, признаки.
//
// **Хранимого артефакта нет — и это осознанное решение** (см.
// `docs/plan-asg-and-entry-points.md`, ступень B). Замер показал, что разбор
// модуля стоит 1,4–2,4 мс: инструменту на вызов нужно 20–50 модулей, то есть
// 0,15–0,4 с. Хранимый блоб сэкономил бы эти миллисекунды, а стоил бы роста
// базы (+0,65 % от объёма исходников по замеру на шести базах), разового
// пересбора на каждой базе и поднятия номера версии данных.
//
// Отсюда и главное ограничение: инструменты работают быстро, пока запрос
// **сужен** — по вызываемому, по вызывающему или по файлу. Широкий запрос
// («все вызовы в циклах по всей конфигурации») заставил бы разобрать тысячи
// модулей, поэтому у `query_call_sites` сужение обязательно, а число
// разобранных модулей ограничено и возвращается в ответе.

use code_index_core::mcp::page;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::parser::bsl::{parse_structure, BslBlockKind, BslStructure};
use code_index_core::storage::bsl_spellings;
use rusqlite::params;
use serde_json::{json, Value};

/// Сколько модулей инструмент готов разобрать за один вызов. Потолок честно
/// возвращается в ответе (`files_scanned`, `files_limit`) — молча урезать
/// выборку нельзя, иначе «в цикле ничего нет» будет означать «не дочитали».
const MAX_FILES_PER_CALL: usize = 50;

/// Потолок строк выдачи и его предел.
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;

/// Кэш разбора в пределах одного вызова: один и тот же модуль разбирается один
/// раз, даже если инструмент обращается к нему несколько раз.
#[derive(Default)]
struct StructureCache {
    map: HashMap<String, Arc<BslStructure>>,
}

impl StructureCache {
    fn get(&mut self, path: &str, source: &str) -> Arc<BslStructure> {
        if let Some(s) = self.map.get(path) {
            return Arc::clone(s);
        }
        let parsed = Arc::new(parse_structure(source));
        self.map.insert(path.to_string(), Arc::clone(&parsed));
        parsed
    }
}

/// Путь из запроса в том виде, в каком он записан в индексе: в другой форме
/// Юникода или с обратной косой чертой это тот же файл.
fn stored_path(storage: &code_index_core::storage::Storage, path: &str) -> String {
    let stored = storage.resolve_user_path(path).ok().flatten();
    stored.unwrap_or_else(|| path.to_owned())
}

/// Ответ на путь файла, который не модуль 1С: разбор нашёл бы в нём пустоту.
fn not_a_module(path: &str) -> Option<Value> {
    let path_unified = path.replace('\\', "/");
    let ext = path_unified.rsplit('/').next()?.rsplit_once('.')?.1;
    // Модуль обычной формы лежит в `Ext/Form.bin`, индекс разбирает его как BSL.
    let known = ext.eq_ignore_ascii_case("os")
        || code_index_core::indexer::form_bin::is_bsl_module(Path::new(&path_unified));
    (!known).then(|| {
        json!({ "error": format!(
            "«{path}» - не модуль 1С: инструмент разбирает файлы .bsl, .os и Form.bin обычных \
             форм. Границы и текст функции из другого файла даёт get_function, её вызовы - \
             get_callees, строки файла - read_file"
        ) })
    })
}

/// Прочитать модуль: сперва из базы (там он лежит сжатым), при отсутствии —
/// с диска. Возвращает текст и признак источника.
fn read_module(
    storage: &code_index_core::storage::Storage,
    root: Option<&std::path::Path>,
    path: &str,
) -> Option<(String, &'static str)> {
    let file_id: Option<i64> = storage
        .conn()
        .query_row("SELECT id FROM files WHERE path = ?1", params![path], |r| {
            r.get::<_, i64>(0)
        })
        .ok();
    if let Some(id) = file_id {
        if let Ok(Some((Some(content), false))) = storage.read_file_content(id) {
            return Some((content, "db"));
        }
    }
    let root = root?;
    let full = root.join(path);
    code_index_core::indexer::hasher::module_text(&full)
        .ok()
        .map(|c| (c, "disk"))
}

/// Процедура файла по имени в любом регистре: объявленное имя и границы из
/// таблицы `functions` (там же, где их берут остальные инструменты). Точное
/// написание важнее совпавшего без учёта регистра.
fn procedure_range(
    storage: &code_index_core::storage::Storage,
    path: &str,
    name: &str,
) -> Option<(String, usize, usize)> {
    let folded = name.to_lowercase();
    let mut found = procedures_of(storage, path);
    found.retain(|(declared, _, _)| declared.to_lowercase() == folded);
    let exact = found.iter().position(|(declared, _, _)| declared == name);
    found.into_iter().nth(exact.unwrap_or(0))
}

/// Имена процедур, определённых в файле (для ответа «в какой процедуре строка»).
fn procedures_of(
    storage: &code_index_core::storage::Storage,
    path: &str,
) -> Vec<(String, usize, usize)> {
    let conn = storage.conn();
    let Ok(mut stmt) = conn.prepare(
        "SELECT fn.name, fn.line_start, fn.line_end FROM functions fn \
         JOIN files f ON f.id = fn.file_id WHERE f.path = ?1 ORDER BY fn.line_start",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map(params![path], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)? as usize,
            r.get::<_, i64>(2)? as usize,
        ))
    });
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Модули с вызовом указанного имени по точному индексу `calls.callee`.
/// Для каждого кандидата инструмент проверяет контекст вызова в исходнике.
fn files_calling(
    storage: &code_index_core::storage::Storage,
    callee: &str,
    limit: usize,
    skip: usize,
) -> (Vec<String>, usize) {
    paths_for_name(
        storage,
        "SELECT DISTINCT f.path FROM calls c JOIN files f ON f.id = c.file_id \
                  WHERE c.callee IN (SELECT value FROM json_each(?1))",
        &json!(callee_spellings(storage, callee)).to_string(),
        limit,
        skip,
    )
}

/// Все написания вызываемого имени в `calls`: встроенный язык регистр не
/// различает. Для имени без точки сюда входят и вызовы метода у результата
/// выражения.
fn callee_spellings(storage: &code_index_core::storage::Storage, callee: &str) -> Vec<String> {
    let conn = storage.conn();
    let mut out = bsl_spellings(conn, "callee", callee).unwrap_or_default();
    if callee.contains('.') {
        return out;
    }
    let prefix = code_index_core::parser::bsl::RESULT_CALL_PREFIX;
    let sql = format!("SELECT DISTINCT callee FROM calls WHERE callee GLOB '{prefix}*'");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let folded = callee.to_lowercase();
    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
        out.extend(rows.filter_map(|r| r.ok()).filter(|call| {
            call.rsplit_once('.')
                .is_some_and(|(_, method)| method.to_lowercase() == folded)
        }));
    }
    out
}

/// Как ещё записан вызов метода `callee`: `ОбщийМодуль.Метод` и число таких
/// вызовов (#211). Имя с точкой уже полное, для него подсказки нет.
fn qualified_calls_hint(
    storage: &code_index_core::storage::Storage,
    callee: &str,
) -> Option<String> {
    const SHOWN: usize = 5;
    if callee.contains('.') {
        return None;
    }
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for call in crate::qualified_callers::qualified_callers(storage, callee) {
        *counts.entry(call.callee).or_default() += 1;
    }
    if counts.is_empty() {
        return None;
    }
    let total: usize = counts.values().sum();
    let mut names: Vec<(String, usize)> = counts.into_iter().collect();
    // Устойчивая сортировка: при равном числе — по имени.
    names.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let rest = names.len().saturating_sub(SHOWN);
    names.truncate(SHOWN);
    let mut list: Vec<String> = names
        .iter()
        .map(|(name, n)| format!("{name} — {n}"))
        .collect();
    if rest > 0 {
        list.push(format!("других написаний — {rest}"));
    }
    Some(format!(
        "Здесь только вызовы, записанные как {callee}. Ещё {total} записаны через имя модуля \
         или переменную: {}. Чтобы разобрать и их, передайте полное имя в callee.",
        list.join(", ")
    ))
}

/// Почему по имени ничего не нашлось: процедуры с таким именем нет или нет её вызовов.
/// Модуль без вызовов, названный путём, — обычный ответ, подсказки нет.
fn no_calls_hint(
    storage: &code_index_core::storage::Storage,
    callee: Option<&str>,
    caller: Option<&str>,
    path: Option<&str>,
) -> Option<String> {
    if let Some(caller) = caller {
        if files_defining(storage, caller, 1, 0).1 == 0 {
            return Some(format!(
                "Процедуры '{caller}' в индексе нет: проверьте имя в caller через find_symbol \
                 или search_terms."
            ));
        }
    }
    let callee = callee?;
    let scope = match (caller, path) {
        (None, None) => "во всём индексе",
        _ => "в разобранных модулях",
    };
    Some(format!(
        "Вызовов '{callee}' с этими условиями {scope} нет. Имя сверяется целиком, регистр не \
         важен: проверьте его через find_symbol, другие написания вызова покажет get_callers."
    ))
}

/// Первые `limit` путей (по алфавиту) из запроса `paths_sql` с параметром `?1`
/// и полное число найденных путей — по нему видно, что кандидатов больше
/// потолка разбора.
fn paths_for_name(
    storage: &code_index_core::storage::Storage,
    paths_sql: &str,
    name: &str,
    limit: usize,
    skip: usize,
) -> (Vec<String>, usize) {
    let sql = format!(
        "SELECT path, COUNT(*) OVER () FROM ({paths_sql}) ORDER BY path LIMIT ?2 OFFSET ?3"
    );
    let conn = storage.conn();
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (Vec::new(), 0);
    };
    let rows = stmt.query_map(params![name, limit as i64, skip as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
    });
    let mut paths = Vec::new();
    let mut total = 0;
    if let Ok(iter) = rows {
        for (path, all) in iter.filter_map(|r| r.ok()) {
            paths.push(path);
            total = all;
        }
    }
    // За последней страницей строк нет, а вместе с ними и счёта.
    if paths.is_empty() && skip > 0 {
        let count = format!("SELECT COUNT(*) FROM ({paths_sql})");
        total = conn
            .query_row(&count, params![name], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize;
    }
    (paths, total)
}

/// Файлы, где определена процедура с этим именем в любом регистре, и их полное число.
fn files_defining(
    storage: &code_index_core::storage::Storage,
    name: &str,
    limit: usize,
    skip: usize,
) -> (Vec<String>, usize) {
    let names = bsl_spellings(storage.conn(), "function", name).unwrap_or_default();
    files_defining_any(storage, &names, limit, skip)
}

/// Файлы, где определена процедура с одним из этих имён, и их полное число.
fn files_defining_any(
    storage: &code_index_core::storage::Storage,
    names: &[String],
    limit: usize,
    skip: usize,
) -> (Vec<String>, usize) {
    paths_for_name(
        storage,
        "SELECT DISTINCT f.path FROM functions fn JOIN files f ON f.id = fn.file_id \
         WHERE fn.name IN (SELECT value FROM json_each(?1))",
        &json!(names).to_string(),
        limit,
        skip,
    )
}

fn block_kind_name(kind: BslBlockKind) -> &'static str {
    match kind {
        BslBlockKind::Loop => "loop",
        BslBlockKind::Try => "try",
        BslBlockKind::If => "if",
    }
}

fn limit_of(args: &Value) -> usize {
    args.get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

// ── query_call_sites ─────────────────────────────────────────────────────

pub struct QueryCallSitesTool;

impl IndexTool for QueryCallSitesTool {
    fn name(&self) -> &str {
        "query_call_sites"
    }

    fn applicable_languages(&self) -> Option<&'static [&'static str]> {
        Some(&["bsl"])
    }

    fn description(&self) -> &str {
        "Вызовы процедур с фильтром по МЕСТУ вызова: в цикле (in_loop=true), в \
         Попытке/Исключении (in_exception=true), на глубине от min_depth, в конкретной \
         процедуре или файле. Отвечает на вопросы «что крутится в цикле» и «что \
         делается в обработчике исключения», которые get_callees не различает. \
         СУЖЕНИЕ ОБЯЗАТЕЛЬНО: укажите хотя бы одно из callee (имя вызываемого), \
         caller (имя процедуры) или path (путь модуля) — без него инструмент \
         вернёт ошибку, потому что широкий запрос потребовал бы разобрать всю \
         конфигурацию. Для запроса с одним callee модули выбираются по индексу \
         вызовов. files_candidates — всего кандидатов, files_scanned — сколько \
         разобрано, files_limit — потолок 50 модулей. При превышении потолка \
         candidates_truncated=true. Выдача ограничена limit (по умолчанию 50, максимум 500), \
         при обрезке — truncated=true. For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "callee": {
                    "type": "string",
                    "description": "Имя вызываемой процедуры, регистр не важен (для квалифицированного вызова — Модуль.Метод)"
                },
                "caller": {
                    "type": "string",
                    "description": "Имя процедуры-вызывателя: фильтр по месту, откуда вызов сделан"
                },
                "path": {
                    "type": "string",
                    "description": "Путь модуля: сузить поиск одним файлом"
                },
                "in_loop": { "type": "boolean", "description": "Только вызовы, которые цикл повторяет: тело и условие Пока. Выборка в заголовке «Для Каждого» выполняется один раз и сюда не входит" },
                "in_exception": { "type": "boolean", "description": "Только вызовы внутри Попытки, включая обработчик Исключение" },
                "min_depth": {
                    "type": "integer",
                    "description": "Минимальная глубина вложенности блоков (0 — любой уровень)"
                },
                "limit": { "type": "integer", "minimum": 1, "description": "Потолок строк выдачи (по умолчанию 50, максимум 500)" },
                "offset": crate::tools::offset_schema(),
                "files_offset": { "type": "integer", "minimum": 0, "description": "С какого модуля-кандидата продолжать, когда их больше 50. Значение берётся из page.next_call." }
            },
            "required": ["repo"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
        Box::pin(async move {
            // Пустая строка - сужение не задано.
            let callee = crate::tools::object_value(&args, "callee");
            let caller = crate::tools::object_value(&args, "caller");
            let path = crate::tools::object_value(&args, "path");
            if callee.is_none() && caller.is_none() && path.is_none() {
                return json!({
                    "error": "нужно сужение: укажите callee, caller или path",
                    "hint": "Инструмент не разбирает всю конфигурацию: без сужения он вернул бы \
                             тысячи модулей и считался бы минутами. Например: \
                             query_call_sites(callee=\"РассчитатьСебестоимость\", in_loop=true) — \
                             где эта процедура вызывается в циклах."
                });
            }
            if let Some(error) = path.and_then(not_a_module) {
                return error;
            }
            let want_loop = args.get("in_loop").and_then(|v| v.as_bool());
            let want_exc = args.get("in_exception").and_then(|v| v.as_bool());
            let min_depth = args.get("min_depth").and_then(|v| v.as_u64()).unwrap_or(0);
            let offset = crate::tools::offset_arg(&args);
            let files_offset = args
                .get("files_offset")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let limit = limit_of(&args);

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => return json!({ "error": format!("хранилище недоступно: {e}") }),
            };

            // Кандидаты: файл, процедура-вызыватель или вызываемый — первые
            // MAX_FILES_PER_CALL и полное их число.
            let (candidates, candidates_total) = match (path, caller, callee) {
                (Some(p), _, _) => (vec![stored_path(&storage, p)], 1),
                (None, Some(c), _) => files_defining(&storage, c, MAX_FILES_PER_CALL, files_offset),
                (None, None, Some(callee)) => {
                    files_calling(&storage, callee, MAX_FILES_PER_CALL, files_offset)
                }
                _ => (Vec::new(), 0),
            };

            let mut rows: Vec<Value> = Vec::new();
            let mut cache = StructureCache::default();
            let mut scanned = 0usize;
            let mut truncated = false;
            let mut to_skip = offset;
            let mut sources: HashMap<&'static str, usize> = HashMap::new();

            let folded_callee = callee.map(str::to_lowercase);
            let folded_caller = caller.map(str::to_lowercase);

            'outer: for file in candidates.iter().take(MAX_FILES_PER_CALL) {
                let Some((source, from)) = read_module(&storage, ctx.root_path, file) else {
                    continue;
                };
                *sources.entry(from).or_insert(0) += 1;
                scanned += 1;
                let structure = cache.get(file, &source);
                for call in &structure.calls {
                    if let Some(c) = &folded_callee {
                        let written = call.callee.to_lowercase();
                        let method_on_result = !c.contains('.')
                            && call
                                .callee
                                .starts_with(code_index_core::parser::bsl::RESULT_CALL_PREFIX)
                            && written
                                .rsplit_once('.')
                                .is_some_and(|(_, method)| method == c);
                        if written != *c && !method_on_result {
                            continue;
                        }
                    }
                    if let Some(c) = &folded_caller {
                        if call.caller.to_lowercase() != *c {
                            continue;
                        }
                    }
                    if let Some(want) = want_loop {
                        if call.in_loop != want {
                            continue;
                        }
                    }
                    if let Some(want) = want_exc {
                        if call.in_exception != want {
                            continue;
                        }
                    }
                    if u64::from(call.depth) < min_depth {
                        continue;
                    }
                    if to_skip > 0 {
                        to_skip -= 1;
                        continue;
                    }
                    if rows.len() >= limit {
                        truncated = true;
                        break 'outer;
                    }
                    rows.push(json!({
                        "path": file,
                        "caller": call.caller,
                        "callee": call.callee,
                        "line": call.line,
                        "in_loop": call.in_loop,
                        "in_exception": call.in_exception,
                        "depth": call.depth,
                    }));
                }
            }

            // Модуль назван, а прочитать его негде: пустой список значил бы, что
            // вызовов в нём нет.
            if let (Some(p), 0) = (path, scanned) {
                return json!({ "error": format!("модуль «{p}» не найден ни в базе, ни на диске") });
            }

            let rows_shown = rows.len();
            let mut out = json!({
                "calls": rows,
                "count": rows.len(),
                "files_candidates": candidates_total,
                "files_scanned": scanned,
                "files_limit": MAX_FILES_PER_CALL,
                "limit": limit,
            });
            if truncated {
                out["truncated"] = json!(true);
            }
            // Сначала совпадения этих модулей, затем следующие модули-кандидаты.
            let files_seen = files_offset + candidates.len();
            if truncated {
                out["page"] = page::block(
                    offset,
                    rows_shown,
                    None,
                    Some(offset + rows_shown),
                    json!({}),
                );
            } else if files_seen < candidates_total {
                out["page"] = json!({
                    "offset": offset,
                    "shown": rows_shown,
                    "has_more": true,
                    "pin": {"files_offset": files_seen},
                });
                // Эти модули пропущены целиком: остаток смещения — по следующим.
                if to_skip > 0 {
                    out["page"]["next_offset"] = json!(to_skip);
                }
            } else if offset > 0 || files_offset > 0 {
                out["page"] = page::block(offset, rows_shown, None, None, json!({}));
            }
            if files_seen < candidates_total {
                out["candidates_truncated"] = json!(true);
                out["hint"] = json!(
                    "Кандидатов больше потолка разбора: сузьте запрос (например, добавьте path \
                     или caller) — иначе часть модулей не проверялась."
                );
            }
            // Пустой список по имени: назвать, что именно не найдено, иначе он читается
            // как «вызовов нет» и при опечатке.
            // Ничего не пропущено — совпадений не было вовсе, даже если задано смещение.
            let none = rows_shown == 0 && to_skip == offset;
            if none && files_offset == 0 && candidates_total <= scanned {
                if let Some(hint) = no_calls_hint(&storage, callee, caller, path) {
                    out["hint"] = json!(hint);
                }
            }
            if let Some(hint) = callee.and_then(|c| qualified_calls_hint(&storage, c)) {
                out["qualified_calls_hint"] = json!(hint);
            }
            if let Some(db) = sources.get("db") {
                out["sources"] =
                    json!({ "db": db, "disk": sources.get("disk").copied().unwrap_or(0) });
            }
            out
        })
    }
}

/// Найденная процедура: объявленное имя, модуль, первая и последняя строки,
/// разбор модуля и откуда прочитан текст.
type FoundProcedure = (
    String,
    String,
    usize,
    usize,
    Arc<BslStructure>,
    &'static str,
);

// ── get_node_structure ───────────────────────────────────────────────────

pub struct GetNodeStructureTool;

impl IndexTool for GetNodeStructureTool {
    fn name(&self) -> &str {
        "get_node_structure"
    }

    fn applicable_languages(&self) -> Option<&'static [&'static str]> {
        Some(&["bsl"])
    }

    fn description(&self) -> &str {
        "Скелет процедуры 1С: циклы, Попытки и ветки с номерами строк и глубиной \
         вложенности — без чтения тела целиком. Нужен, когда надо понять устройство \
         процедуры на 300–2000 строк: где циклы, где обработка исключений, сколько \
         веток. Параметры: name — имя процедуры (обязательно, если не задан path+line), \
         path — сузить до конкретного модуля, max_depth — предел глубины (по умолчанию \
         3; при обрезке в ответе depth_truncated=true), limit — потолок блоков \
         (по умолчанию 50, максимум 500). В ответе также переменные: `variables` — \
         объявленные в самой процедуре (локальные, с номерами строк), \
         `module_variables` — модульные. Модуль разбирается на месте (1,4–2,4 мс), \
         хранимого артефакта нет. For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "name": { "type": "string", "description": "Имя процедуры или функции" },
                "path": { "type": "string", "description": "Путь модуля, если имя неоднозначно" },
                "max_depth": { "type": "integer", "description": "Предел глубины блоков (по умолчанию 3)" },
                "limit": { "type": "integer", "minimum": 1, "description": "Потолок числа блоков в ответе (по умолчанию 50)" },
                "offset": crate::tools::offset_schema()
            },
            "required": ["repo", "name"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
        Box::pin(async move {
            let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
                return json!({ "error": "нужно имя процедуры: name" });
            };
            let explicit_path = args.get("path").and_then(|v| v.as_str());
            if let Some(error) = explicit_path.and_then(not_a_module) {
                return error;
            }
            let max_depth = args
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .unwrap_or(3)
                .clamp(1, 32) as u32;
            let offset = crate::tools::offset_arg(&args);
            let limit = limit_of(&args);

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => return json!({ "error": format!("хранилище недоступно: {e}") }),
            };

            let find = |files: &[String]| -> Option<FoundProcedure> {
                files.iter().find_map(|file| {
                    let (source, from) = read_module(&storage, ctx.root_path, file)?;
                    let (declared, start, end) = procedure_range(&storage, file, name)?;
                    let structure = Arc::new(parse_structure(&source));
                    Some((declared, file.clone(), start, end, structure, from))
                })
            };
            let mut files = match explicit_path {
                Some(p) => vec![stored_path(&storage, p)],
                None => files_defining_any(&storage, &[name.to_string()], MAX_FILES_PER_CALL, 0).0,
            };
            let mut found = find(&files);
            // Имя, записанное как в запросе, важнее отличающегося регистром.
            if found.is_none() && explicit_path.is_none() {
                files = files_defining(&storage, name, MAX_FILES_PER_CALL, 0).0;
                found = find(&files);
            }
            let Some((declared, path, start, end, structure, from)) = found else {
                // Модуля нет — дело в path, а не в имени процедуры.
                if let Some(p) = explicit_path {
                    if read_module(&storage, ctx.root_path, &files[0]).is_none() {
                        return json!({
                            "error": format!("модуль «{p}» не найден ни в базе, ни на диске"),
                        });
                    }
                }
                let place =
                    explicit_path.map_or("индексе".to_string(), |p| format!("модуле «{p}»"));
                return json!({
                    "error": format!("процедура «{name}» не найдена в {place}"),
                    "files_checked": files.len(),
                });
            };

            let mut blocks: Vec<Value> = Vec::new();
            let mut depth_truncated = false;
            let mut blocks_total = 0usize;
            for b in structure
                .blocks
                .iter()
                .filter(|b| b.line_start >= start && b.line_end <= end)
            {
                if b.depth >= max_depth {
                    depth_truncated = true;
                    continue;
                }
                blocks_total += 1;
                if blocks_total <= offset || blocks.len() >= limit {
                    continue;
                }
                blocks.push(json!({
                    "kind": block_kind_name(b.kind),
                    "line_start": b.line_start,
                    "line_end": b.line_end,
                    "depth": b.depth,
                }));
            }

            // Переменные: объявленные в самой процедуре отдельно от модульных —
            // локальные ядро при индексации не собирает, и до сих пор их
            // приходилось искать чтением модуля.
            let variables: Vec<Value> = structure
                .variables
                .iter()
                .filter(|v| v.caller == declared)
                .skip(offset)
                .take(limit)
                .map(|v| json!({ "name": v.name, "line": v.line }))
                .collect();
            let module_variables: Vec<Value> = structure
                .variables
                .iter()
                .filter(|v| v.caller == "<module>")
                .skip(offset)
                .take(limit)
                .map(|v| json!({ "name": v.name, "line": v.line }))
                .collect();

            let mut out = json!({
                "procedure": declared,
                "path": path,
                "line_start": start,
                "line_end": end,
                "lines": end.saturating_sub(start) + 1,
                "source": from,
                "max_depth": max_depth,
                "blocks": blocks,
                "blocks_count": blocks_total,
                "variables": variables,
                "variables_count": structure
                    .variables
                    .iter()
                    .filter(|v| v.caller == declared)
                    .count(),
                "module_variables": module_variables,
                "calls_count": structure
                    .calls
                    .iter()
                    .filter(|c| c.line >= start && c.line <= end)
                    .count(),
            });
            // Имя без path носят и другие процедуры: ответ — про одну из них.
            if explicit_path.is_none() {
                let (total, places) = storage.definition_places(name, 10).unwrap_or_default();
                if total > 1 {
                    let definitions: Vec<Value> = places
                        .iter()
                        .filter_map(|(file, line, _)| {
                            let path = storage.get_path_by_file_id(*file).ok()??;
                            Some(json!({ "path": path, "line": line }))
                        })
                        .collect();
                    out["ambiguous_name"] = json!({
                        "name": name,
                        "definitions_total": total,
                        "definitions": definitions,
                        "note": "Имя носят несколько процедур, показана одна, её модуль — в path. \
                                 Другая — тот же вызов с path нужного модуля.",
                    });
                }
            }
            // Показано меньше, чем есть: числа рядом — полные (#211).
            let count_of = |owner: &str| {
                let variables = structure.variables.iter();
                variables.filter(|v| v.caller == owner).count()
            };
            let largest = blocks_total
                .max(count_of(&declared))
                .max(count_of("<module>"));
            let page = page::PageInfo::of_total(
                offset,
                largest.saturating_sub(offset).min(limit),
                largest,
            );
            if let Some(out) = out.as_object_mut() {
                page.put(out);
            }
            if page.has_more {
                out["truncated"] = json!(true);
                out["limit"] = json!(limit);
                out["module_variables_count"] = json!(count_of("<module>"));
            }
            if depth_truncated {
                out["depth_truncated"] = json!(true);
                out["hint"] = json!(
                    "Блоки глубже max_depth не показаны: поднимите max_depth, если нужен \
                     весь скелет целиком."
                );
            }
            out
        })
    }
}

// ── get_line_context ─────────────────────────────────────────────────────

pub struct GetLineContextTool;

impl IndexTool for GetLineContextTool {
    fn name(&self) -> &str {
        "get_line_context"
    }

    fn applicable_languages(&self) -> Option<&'static [&'static str]> {
        Some(&["bsl"])
    }

    fn description(&self) -> &str {
        "Что находится на строке модуля 1С: процедура, в которую она попадает, все \
         содержащие её блоки (цикл, Попытка, ветка) с номерами строк и глубиной, и \
         признаки in_loop / in_exception. Нужен, когда строка известна (из ответа \
         другого инструмента или из текста ошибки), а понять её место в коде надо \
         без чтения модуля. Параметры: path — путь модуля, line — номер строки \
         (от 1). line_found=false — такой строки в модуле нет (всего строк — \
         lines_total). Модуль разбирается на месте. For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "path": { "type": "string", "description": "Путь модуля" },
                "line": { "type": "integer", "description": "Номер строки, от 1" }
            },
            "required": ["repo", "path", "line"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
        Box::pin(async move {
            let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
                return json!({ "error": "нужен путь модуля: path" });
            };
            if let Some(error) = not_a_module(path) {
                return error;
            }
            let Some(line) = args.get("line").and_then(|v| v.as_u64()) else {
                return json!({ "error": "нужен номер строки: line (от 1)" });
            };
            let line = line as usize;

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => return json!({ "error": format!("хранилище недоступно: {e}") }),
            };
            let path = stored_path(&storage, path);
            let Some((source, from)) = read_module(&storage, ctx.root_path, &path) else {
                return json!({ "error": format!("модуль «{path}» не найден ни в базе, ни на диске") });
            };
            let structure = parse_structure(&source);

            let procedure = procedures_of(&storage, &path)
                .into_iter()
                .find(|(_, start, end)| *start <= line && line <= *end)
                .map(|(name, start, end)| json!({ "name": name, "line_start": start, "line_end": end }));

            let (in_loop, in_exception, depth) = structure.context_at(line);
            let blocks: Vec<Value> = structure
                .blocks
                .iter()
                .filter(|b| b.line_start <= line && line <= b.line_end)
                .map(|b| {
                    json!({
                        "kind": block_kind_name(b.kind),
                        "line_start": b.line_start,
                        "line_end": b.line_end,
                        "depth": b.depth,
                    })
                })
                .collect();

            // Без признака ответ на строку за концом модуля не отличить от
            // ответа на строку вне процедур.
            let lines_total = source.lines().count();
            let line_found = (1..=lines_total).contains(&line);
            let mut result = json!({
                "path": path,
                "line": line,
                "line_found": line_found,
                "lines_total": lines_total,
                "source": from,
                "procedure": procedure,
                "in_loop": in_loop,
                "in_exception": in_exception,
                "depth": depth,
                "blocks": blocks,
            });
            if !line_found {
                result["hint"] = json!(format!(
                    "Строки {line} в модуле нет: строки нумеруются от 1, всего их {lines_total}. \
                     Проверьте номер строки и путь модуля."
                ));
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_index_core::storage::Storage;
    use tempfile::TempDir;

    /// Хранилище с одним модулем, одной процедурой и одним ребром графа.
    fn storage_with_file(tmp: &TempDir, path: &str) -> Storage {
        let storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let content = "Процедура Тест()\n    Вызываемая();\nКонецПроцедуры\n";
        let conn = storage.conn();
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES (?1, 'h', 'bsl')",
            params![path],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files WHERE path = ?1", params![path], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) VALUES (?1, 'Тест', 1, 3)",
            params![file_id],
        )
        .unwrap();
        // Настоящее ребро: ключ вызывателя — путь плюс процедура.
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES ('default', ?1, 'Вызываемая', 'direct')",
            params![format!("{path}::Тест")],
        )
        .unwrap();
        // Синтетическое ребро платформенного слоя: путь из него не выводится.
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES ('default', 'form::Documents.X::Форма::ПриОткрытии', 'Вызываемая', 'form_event')",
            [],
        )
        .unwrap();
        storage
            .upsert_file_content(file_id, content, 5 * 1024 * 1024)
            .unwrap();
        storage
    }

    /// Кандидаты определяются индексом вызовов исходного кода.
    #[test]
    fn files_calling_uses_only_indexed_calls() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let storage = storage_with_file(&tmp, path);
        assert_eq!(
            files_calling(&storage, "Вызываемая", 50, 0),
            (Vec::new(), 0)
        );
        storage
            .conn()
            .execute(
                "INSERT INTO calls (file_id, caller, callee, line) \
                 SELECT id, 'Тест', 'Вызываемая', 2 FROM files WHERE path = ?1",
                params![path],
            )
            .unwrap();
        let (files, total) = files_calling(&storage, "Вызываемая", 50, 0);
        assert_eq!(
            files,
            vec!["base/Documents/X/Ext/ObjectModule.bsl".to_string()],
            "в кандидаты обязан попасть только настоящий модуль"
        );
        assert_eq!(total, 1, "синтетический ключ не считается кандидатом");
        // За последним модулем список пуст, а счёт тот же.
        assert_eq!(
            files_calling(&storage, "Вызываемая", 50, 1),
            (Vec::new(), 1)
        );
    }

    /// Метода платформы нет в графе (он в `PLATFORM_BALAST`), но вызов записан
    /// в `calls` — кандидат обязан найтись оттуда.
    #[test]
    fn files_calling_finds_platform_method_without_graph_edges() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let storage = storage_with_file(&tmp, path);
        let conn = storage.conn();
        conn.execute(
            "INSERT INTO calls (file_id, caller, callee, line) \
             SELECT id, 'Тест', 'ЗаписьЖурналаРегистрации', 2 FROM files WHERE path = ?1",
            params![path],
        )
        .unwrap();
        assert_eq!(
            files_calling(&storage, "ЗаписьЖурналаРегистрации", 50, 0),
            (vec![path.to_string()], 1)
        );
        assert_eq!(
            files_calling(&storage, "НетТакогоВызова", 50, 0),
            (Vec::new(), 0)
        );
    }

    #[test]
    fn defining_and_range_are_found() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let storage = storage_with_file(&tmp, path);
        assert_eq!(
            files_defining(&storage, "Тест", 50, 0),
            (vec![path.to_string()], 1)
        );
        assert_eq!(
            procedure_range(&storage, path, "тест"),
            Some(("Тест".to_string(), 1, 3))
        );
        assert_eq!(procedure_range(&storage, path, "НетТакой"), None);
    }

    /// Строка за концом модуля и нулевая не выдаются за строку вне процедур.
    #[tokio::test]
    async fn line_context_reports_missing_line() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let pool = code_index_core::storage::StoragePool::single(storage_with_file(&tmp, path));
        let at = |line: usize| {
            GetLineContextTool.execute(
                json!({ "path": path, "line": line }),
                ToolContext {
                    repo: "default",
                    root_path: None,
                    language: Some("bsl"),
                    storage: &pool,
                },
            )
        };
        for line in [0, 4, 500] {
            let res = at(line).await;
            assert_eq!(res["line_found"], false, "{res}");
            assert_eq!(res["lines_total"], 3, "{res}");
            assert!(
                res["hint"].as_str().unwrap().contains("всего их 3"),
                "{res}"
            );
        }
        for line in [1, 3] {
            let res = at(line).await;
            assert_eq!(res["line_found"], true, "{res}");
            assert_eq!(res["procedure"]["name"], "Тест", "{res}");
            assert!(res.get("hint").is_none(), "{res}");
        }
    }

    /// Файл другого вида — ошибка, а не модуль без процедур и вызовов.
    #[tokio::test]
    async fn a_file_that_is_not_a_module_is_refused() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Templates/page.html";
        let pool = code_index_core::storage::StoragePool::single(storage_with_file(&tmp, path));
        for (tool, args) in [
            (
                &GetLineContextTool as &dyn IndexTool,
                json!({ "path": path, "line": 2 }),
            ),
            (
                &GetNodeStructureTool,
                json!({ "path": path, "name": "Тест" }),
            ),
            (&QueryCallSitesTool, json!({ "path": path })),
        ] {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            let res = tool.execute(args, ctx).await;
            let error = res["error"].as_str().unwrap_or_default();
            for part in ["не модуль 1С", "get_function", "get_callees", "read_file"] {
                assert!(error.contains(part), "{}: {res}", tool.name());
            }
        }
        for module in [
            "a/Module.bsl",
            "tests/run.os",
            "a/MODULE.BSL",
            "a/Forms/Форма/Ext/Form.bin",
            "a\\Forms\\Форма\\Ext\\Form.bin",
        ] {
            assert!(not_a_module(module).is_none(), "{module}");
        }
        assert!(not_a_module("a/Templates/Макет/Ext/Template.bin").is_some());
    }

    /// Содержимое берётся из базы — и именно оно разбирается инструментами.
    #[test]
    fn module_is_read_from_db_and_parsed() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let storage = storage_with_file(&tmp, path);
        let (content, from) = read_module(&storage, None, path).expect("модуль из базы");
        assert_eq!(from, "db");
        let structure = parse_structure(&content);
        assert_eq!(structure.calls.len(), 1);
        assert_eq!(structure.calls[0].callee, "Вызываемая");
        assert_eq!(structure.calls[0].caller, "Тест");
        assert!(!structure.calls[0].in_loop);
    }

    /// Путь модуля в запросе бывает в другой форме Юникода, чем на диске.
    #[tokio::test]
    async fn module_path_in_another_unicode_form() {
        let tmp = TempDir::new().unwrap();
        let stored = "CommonModules/Краи\u{306}/Ext/Module.bsl";
        let pool = code_index_core::storage::StoragePool::single(storage_with_file(&tmp, stored));
        for path in ["CommonModules/Край/Ext/Module.bsl", stored] {
            for (tool, args) in [
                (
                    &GetLineContextTool as &dyn IndexTool,
                    json!({ "path": path, "line": 2 }),
                ),
                (
                    &GetNodeStructureTool,
                    json!({ "path": path, "name": "Тест" }),
                ),
                (&QueryCallSitesTool, json!({ "path": path })),
            ] {
                let ctx = ToolContext {
                    repo: "default",
                    root_path: None,
                    language: Some("bsl"),
                    storage: &pool,
                };
                let res = tool.execute(args, ctx).await;
                assert!(res.get("error").is_none(), "{}: {res}", tool.name());
                let found = match tool.name() {
                    "query_call_sites" => &res["calls"][0]["path"],
                    _ => &res["path"],
                };
                assert_eq!(found, stored, "{}: {res}", tool.name());
            }
        }
    }

    /// Хранилище с модулем `content`, его процедурой «Тест» и записанными вызовами.
    fn storage_with_calls(tmp: &TempDir, path: &str, content: &str, callees: &[&str]) -> Storage {
        let storage = storage_with_file(tmp, path);
        let conn = storage.conn();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files WHERE path = ?1", params![path], |r| {
                r.get(0)
            })
            .unwrap();
        for callee in callees {
            conn.execute(
                "INSERT INTO calls (file_id, caller, callee, line) VALUES (?1, 'Тест', ?2, 2)",
                params![file_id, callee],
            )
            .unwrap();
        }
        storage
            .upsert_file_content(file_id, content, 5 * 1024 * 1024)
            .unwrap();
        storage
    }

    /// Встроенный язык регистр не различает: имя в запросе может быть записано
    /// не так, как в объявлении и в месте вызова.
    #[tokio::test]
    async fn structural_tools_ignore_name_case() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let content = "Процедура Тест()\n    ВЫЗЫВАЕМАЯ(); Общий.Расчет();\nКонецПроцедуры\n";
        let storage = storage_with_calls(&tmp, path, content, &["ВЫЗЫВАЕМАЯ", "Общий.Расчет"]);
        let pool = code_index_core::storage::StoragePool::single(storage);
        let ctx = || ToolContext {
            repo: "default",
            root_path: None,
            language: Some("bsl"),
            storage: &pool,
        };

        for (args, count) in [
            (json!({ "callee": "Вызываемая" }), 1),
            (json!({ "callee": "общий.расчет" }), 1),
            (json!({ "caller": "тест" }), 2),
            (json!({ "callee": "вызываемая", "caller": "ТЕСТ" }), 1),
            (json!({ "callee": "НетТакой" }), 0),
        ] {
            let res = QueryCallSitesTool.execute(args.clone(), ctx()).await;
            assert_eq!(res["count"], count, "{args}: {res}");
        }

        let res = GetNodeStructureTool
            .execute(json!({ "name": "тест" }), ctx())
            .await;
        assert_eq!(res["procedure"], "Тест", "{res}");
        assert_eq!(res["calls_count"], 2, "{res}");
    }

    /// Имя в другом регистре не меняет ни полных чисел, ни признака продолжения.
    #[tokio::test]
    async fn node_structure_pages_variables_for_any_case() {
        let tmp = TempDir::new().unwrap();
        let path = "base/Documents/X/Ext/ObjectModule.bsl";
        let content = "Процедура Тест()\n    Перем А, Б, В;\nКонецПроцедуры\n";
        let storage = storage_with_calls(&tmp, path, content, &[]);
        let pool = code_index_core::storage::StoragePool::single(storage);
        let ask = |name: &'static str| {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            GetNodeStructureTool.execute(json!({ "name": name, "limit": 2 }), ctx)
        };
        let declared = ask("Тест").await;
        assert_eq!(declared["variables_count"], 3, "{declared}");
        assert_eq!(declared["truncated"], true, "{declared}");
        assert_eq!(declared["page"]["has_more"], true, "{declared}");
        assert_eq!(ask("ТЕСТ").await, declared);
        assert!(declared.get("ambiguous_name").is_none(), "{declared}");
    }

    /// Модуль с точным написанием имени важнее модуля, где оно отличается регистром.
    #[tokio::test]
    async fn node_structure_prefers_the_exact_spelling() {
        let tmp = TempDir::new().unwrap();
        let text = "Процедура Тест()\nКонецПроцедуры\n";
        let first = "base/CommonModules/А/Ext/Module.bsl";
        let second = "base/CommonModules/Б/Ext/Module.bsl";
        let storage = storage_with_calls(&tmp, second, text, &[]);
        let conn = storage.conn();
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES (?1, 'h2', 'bsl')",
            params![first],
        )
        .unwrap();
        let file = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) VALUES (?1, 'ТЕСТ', 1, 2)",
            params![file],
        )
        .unwrap();
        storage
            .upsert_file_content(file, &text.replace("Тест", "ТЕСТ"), 5 * 1024 * 1024)
            .unwrap();
        let pool = code_index_core::storage::StoragePool::single(storage);
        for (name, path) in [("Тест", second), ("ТЕСТ", first), ("тест", first)] {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            let res = GetNodeStructureTool
                .execute(json!({ "name": name }), ctx)
                .await;
            assert_eq!(res["path"], path, "{name}: {res}");
            // Показана одна из двух, и ответ об этом говорит.
            let names = &res["ambiguous_name"];
            assert_eq!(names["definitions_total"], 2, "{name}: {res}");
            assert_eq!(names["definitions"][1]["path"], second, "{name}");
        }
    }
}
