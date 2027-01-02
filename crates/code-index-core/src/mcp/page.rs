//! Страницы ответа: один договор для всех инструментов.
//!
//! Инструмент принимает `offset` и кладёт рядом с данными блок `page`:
//! `offset`, `shown`, `has_more`, `next_offset` и `total`, если полный счёт известен
//! без лишнего прохода. Готовый вызов следующей страницы `next_call` дописывает
//! сервер из исходных аргументов ([`add_next_call`]): фильтры при листании не
//! теряются, а инструмент о них не думает.
//!
//! Ответ, который поместился целиком, блока не несёт.

use super::cap::next_call_hint;
use serde_json::{json, Map, Value};

/// Окно выдачи: сколько строк отдать и сколько пропустить. Из `Option<usize>`
/// получается окно с начала.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Window {
    pub limit: Option<usize>,
    pub offset: usize,
}

impl Window {
    pub fn new(limit: Option<usize>, offset: Option<usize>) -> Self {
        Self {
            limit,
            offset: offset.unwrap_or(0),
        }
    }
}

impl From<Option<usize>> for Window {
    fn from(limit: Option<usize>) -> Self {
        Self::new(limit, None)
    }
}

/// Место страницы в наборе.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageInfo {
    pub offset: usize,
    pub shown: usize,
    /// Полный счёт, если он известен.
    pub total: Option<usize>,
    pub has_more: bool,
    /// Запись больше предела ответа: показать её нельзя, продолжение идёт за ней.
    pub oversize: bool,
}

impl PageInfo {
    /// Страница набора, размер которого известен.
    pub fn of_total(offset: usize, shown: usize, total: usize) -> Self {
        Self {
            offset,
            shown,
            total: Some(total),
            has_more: offset.saturating_add(shown) < total,
            oversize: false,
        }
    }

    /// Страница набора, о котором известно только, есть ли продолжение.
    pub fn open(offset: usize, shown: usize, has_more: bool) -> Self {
        Self {
            offset,
            shown,
            total: None,
            has_more,
            oversize: false,
        }
    }

    /// Пустая страница с продолжением: `true` — её единственная запись не уместилась в
    /// ответ. Иначе поиск остановился раньше первой находки, и пропускать нечего.
    pub fn oversize(mut self, oversize: bool) -> Self {
        self.oversize = oversize && self.has_more && self.shown == 0;
        self
    }

    fn json(&self) -> Value {
        let mut page = json!({
            "offset": self.offset,
            "shown": self.shown,
            "has_more": self.has_more,
        });
        if let Some(total) = self.total {
            page["total"] = json!(total);
        }
        if self.has_more {
            page["next_offset"] = json!(self.offset + self.shown + usize::from(self.oversize));
            if self.oversize {
                page["note"] = json!("одна запись больше предела ответа и пропущена");
            }
        }
        page
    }

    /// Блок `page` в объекте ответа с аргументами, которые продолжение обязано
    /// изменить: `HEAD` за время листания мог уйти вперёд, и страницы сдвинулись бы.
    pub fn put_pinned(&self, target: &mut Map<String, Value>, pin: Value) {
        self.put(target);
        if let Some(page) = target.get_mut("page") {
            page["pin"] = pin;
        }
    }

    /// Положить блок `page` в объект ответа. Набор, отданный целиком, его не несёт.
    pub fn put(&self, target: &mut Map<String, Value>) {
        if self.has_more || self.offset > 0 {
            target.insert("page".into(), self.json());
        }
    }

    /// То же для необязательной добавки к ответу.
    pub fn put_extra(&self, extra: Option<Value>) -> Option<Value> {
        let mut map = match extra {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        self.put(&mut map);
        (!map.is_empty()).then_some(Value::Object(map))
    }
}

/// Отрезать от набора, взятого с одной лишней строкой, страницу из `want` строк.
pub fn cut<T>(rows: &mut Vec<T>, offset: usize, want: usize) -> PageInfo {
    let has_more = rows.len() > want;
    rows.truncate(want);
    PageInfo::open(offset, rows.len(), has_more)
}

/// Отрезать страницу от полного набора.
pub fn slice<T>(rows: &mut Vec<T>, offset: usize, want: usize) -> PageInfo {
    let total = rows.len();
    rows.drain(..offset.min(total));
    rows.truncate(want);
    PageInfo::of_total(offset, rows.len(), total)
}

/// Блок `page` с явным продолжением: `next` — смещение следующей страницы, когда оно
/// не равно `offset + shown`; `pin` — аргументы, которые продолжение меняет.
pub fn block(
    offset: usize,
    shown: usize,
    total: Option<usize>,
    next: Option<usize>,
    pin: Value,
) -> Value {
    let mut page = json!({"offset": offset, "shown": shown, "has_more": next.is_some()});
    if let Some(total) = total {
        page["total"] = json!(total);
    }
    if let Some(next) = next {
        page["next_offset"] = json!(next);
        page["pin"] = pin;
    }
    page
}

/// Блок `page` ответа, где показаны только счётчики: содержимое — со смещения 0
/// вызовом с аргументами `pin`.
pub fn first(total: Option<usize>, pin: Value) -> Value {
    block(0, 0, total, Some(0), pin)
}

/// Страница плоского списка `items` в ответе `head`: не меньше одной записи, дальше
/// сколько уместится в `budget` байт.
pub fn list_page(mut head: Value, items: Vec<Value>, offset: usize, budget: usize) -> Value {
    let page = super::cap::page_by_bytes(items, offset, budget);
    head["page"] = block(
        offset,
        page.shown,
        Some(page.total),
        page.next_offset(),
        json!({}),
    );
    head["items"] = Value::Array(page.items);
    head
}

/// Место блока `page`: рядом с `result` либо внутри него.
fn page_of(payload: &mut Value) -> Option<&mut Value> {
    if payload.get("page").is_some_and(Value::is_object) {
        return payload.get_mut("page");
    }
    payload
        .get_mut("result")?
        .get_mut("page")
        .filter(|page| page.is_object())
}

/// Дописать в `page` готовый вызов следующей страницы. `args` — аргументы, с
/// которыми пришёл вызов.
pub fn add_next_call(payload: &mut Value, tool: &str, args: &Map<String, Value>) {
    if let Some(groups) = payload
        .get_mut("result")
        .and_then(|r| r.get_mut("repos"))
        .and_then(Value::as_array_mut)
    {
        // Набор репозиториев: у каждого своё продолжение.
        for group in groups {
            let mut continued = false;
            let mut cut = group["status"] == "skipped";
            let one = single_repo_args(args, &group["repo"]);
            if let Some(payload) = group.get_mut("payload") {
                add_next_call(payload, tool, &one);
                continued = page_of(payload).is_some_and(|page| page.get("next_call").is_some());
                cut = payload["truncated"] == true || payload["result"]["truncated"] == true;
            }
            if cut && !continued {
                restart_group(group, tool, args);
            }
        }
        return;
    }
    let Some(page) = page_of(payload).and_then(Value::as_object_mut) else {
        return;
    };
    // Второй список того же ответа (связи в обе стороны) листается своим вызовом.
    if let Some(Value::Object(mut also)) = page.remove("also") {
        if let Some(call) = next_call(&mut also, tool, args) {
            page.insert("also_next_call".into(), json!(call));
        }
    }
    if let Some(call) = next_call(page, tool, args) {
        page.insert("next_call".into(), json!(call));
    }
}

/// Аргументы вызова набора для одного его репозитория.
fn single_repo_args(args: &Map<String, Value>, repo: &Value) -> Map<String, Value> {
    let mut one = args.clone();
    one.remove("repos");
    one.insert("repo".into(), repo.clone());
    one
}

/// Группа набора, от которой продолжать нечего: очередь до репозитория не дошла либо
/// его ответ срезан. Вызов за ней начинает список сначала.
pub fn restart_group(group: &mut Value, tool: &str, args: &Map<String, Value>) {
    let one = single_repo_args(args, &group["repo"]);
    let mut start = Map::new();
    start.insert("has_more".into(), json!(true));
    let Some(call) = next_call(&mut start, tool, &one) else {
        return;
    };
    group["next_call"] = json!(call);
}

fn next_call(
    page: &mut Map<String, Value>,
    tool: &str,
    args: &Map<String, Value>,
) -> Option<String> {
    // Аргументы, которые продолжение обязано изменить: закреплённая ревизия git,
    // следующая строка файла, раздел или направление. `null` убирает аргумент.
    let pin = match page.remove("pin") {
        Some(Value::Object(pin)) => pin,
        _ => Map::new(),
    };
    if page.get("has_more") != Some(&Value::Bool(true)) {
        return None;
    }
    let next = page.get("next_offset").filter(|next| **next != json!(0));
    // Поиск остановлен по времени раньше первой находки: тот же вызов — не продолжение.
    let asked = requested_offset(Some(args));
    let moved = page.get("next_offset").and_then(Value::as_u64) != Some(asked as u64);
    if !moved && pin.is_empty() {
        return None;
    }
    let mut call: Vec<(&str, Value)> = args
        .iter()
        .filter(|(key, _)| *key != "offset" && !pin.contains_key(key.as_str()))
        .chain(pin.iter())
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect();
    // `repo` первым, `offset` последним: так вызов легче читать.
    call.sort_by_key(|(key, _)| *key != "repo");
    call.extend(next.map(|next| ("offset", next.clone())));
    Some(next_call_hint(tool, &call))
}

/// Инструменты, у которых смещение обязано вернуться в `page.offset`.
pub const PAGED_TOOLS: &[&str] = &[
    "search_function",
    "search_class",
    "search_text",
    "grep_body",
    "grep_text",
    "grep_code",
    "get_callers",
    "get_callees",
    "get_imports",
    "list_files",
    "find_symbol",
    "get_function",
    "get_class",
    "get_call_tree",
    "git_log",
    "git_changed_files",
    "git_changed_functions",
    "git_changes_by_object",
    "git_diff",
    "git_show_file",
    "search_terms",
    "bsl_sql",
    "query_call_sites",
    "get_node_structure",
    "get_form_handlers",
    "get_dcs_schema",
    "get_object_profile",
    "get_file_summary",
    "posting_map",
    "get_register_writers",
];

/// Завершить блок `page` готового ответа: вызов следующей страницы, пояснение за
/// концом набора, отказ, если смещение не применено. `remote` — ответ пришёл с другого
/// узла, и его версия может не знать `offset`. `true` — ответ изменён.
pub fn finish(payload: &mut Value, tool: &str, args: &Map<String, Value>, remote: bool) -> bool {
    let offset = requested_offset(Some(args));
    if offset > 0 && args.get("names").is_some_and(Value::is_array) {
        *payload = json!({"error": format!(
            "{tool}: offset не применяется к списку names — он отдаётся целиком. Для страниц \
             одноимённых определений передайте одно имя в name"
        )});
        return true;
    }
    if offset > 0 && remote && ignores_offset(payload, tool, args, offset) {
        *payload = json!({"error": format!(
            "{tool}: узел, на котором лежит репозиторий, не умеет листать ответ (версия \
             до 1.29.0) и вернул бы первую страницу. Обновите узел или увеличьте limit"
        )});
        return true;
    }
    if remote && asks_import_path(tool, args) && ignores_path(payload) {
        *payload = json!({"error":
            "get_imports: узел, на котором лежит репозиторий, не принимает path (версия до \
             1.29.0). Обновите узел или возьмите импорты файла из get_file_summary(path)"
        });
        return true;
    }
    let applied = page_of(payload).map(|page| (page["shown"] == 0, page["has_more"] == true));
    if offset > 0 && applied == Some((true, false)) && payload["truncated"] != true {
        // Набор пуст и без смещения: причину называет подсказка самого инструмента.
        let total = page_of(payload).and_then(|page| page["total"].as_u64());
        let own = payload["hint"].as_str().unwrap_or_default().to_string();
        if total.is_none() && !own.is_empty() {
            // Размер набора неизвестен: он мог быть пуст с самого начала.
            payload["hint"] = json!(format!(
                "Смещение за концом набора: предыдущая страница была последней либо ничего не \
                 подошло и без offset. {own}"
            ));
        } else if total != Some(0) {
            payload["hint"] =
                json!("Смещение за концом набора: предыдущая страница была последней.");
        } else if payload["hint"].is_null() && payload["result"]["hint"].is_null() {
            payload["hint"] = json!("Набор пуст и без offset: проверьте остальные параметры.");
        }
    }
    let had_page = applied.is_some() || payload["result"].get("repos").is_some();
    add_next_call(payload, tool, args);
    if let Some(page) = page_of(payload).and_then(Value::as_object_mut) {
        if page["has_more"] == true && !page.contains_key("next_call") {
            page.insert(
                "note".into(),
                json!(
                    "время вышло раньше первой находки: сузьте запрос, например через path_glob, \
                     или увеличьте [mcp].tool_timeout_sec"
                ),
            );
        }
    }
    had_page || offset > 0
}

/// Вызов, ответ которого с чужого узла надо разобрать, даже если страниц в нём нет.
pub fn asks_import_path(tool: &str, args: &Map<String, Value>) -> bool {
    tool == "get_imports" && args.get("path").is_some_and(Value::is_string)
}

/// Узел прежней версии отбросил `path` в `get_imports`: без `module` он просит
/// `file_id`, а с `module` отдаёт строки всех файлов, и путь в них не назван.
fn ignores_path(payload: &Value) -> bool {
    let unnamed = payload["result"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row.get("file_path").is_none()));
    unnamed || payload["error"] == "Укажите file_id или module"
}

/// Ответ несёт данные, но не подтверждает смещение. Отказ, ответ о готовности
/// (`status: indexing`) и пустой список подтверждать нечем и не нужно.
fn ignores_offset(
    payload: &mut Value,
    tool: &str,
    args: &Map<String, Value>,
    offset: usize,
) -> bool {
    // Список объектов по имени прежний узел отдаёт с начала, не замечая смещения.
    let objects = tool == "get_object_structure"
        && args.contains_key("name_like")
        && payload["result"]["results"].is_array();
    // Поле `status` бывает и у данных: `git_diff` пишет в нём состояние файла.
    let refused = super::is_transient_failure;
    let empty =
        payload["result"].as_array().is_some_and(Vec::is_empty) || payload["patch"] == json!("");
    if !(objects || PAGED_TOOLS.contains(&tool)) || empty {
        return false;
    }
    if refused(payload) || payload.get("result").is_some_and(refused) {
        return false;
    }
    page_of(payload).is_none_or(|page| page["offset"] != json!(offset))
}

/// Смещение из аргументов вызова.
pub fn requested_offset(args: Option<&Map<String, Value>>) -> usize {
    args.and_then(|args| args.get("offset"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn page_is_silent_when_everything_is_shown() {
        assert_eq!(PageInfo::of_total(0, 3, 3).put_extra(None), None);
        let extra = PageInfo::of_total(0, 2, 5).put_extra(Some(json!({"hint": "x"})));
        assert_eq!(
            extra.unwrap(),
            json!({"hint": "x", "page": {"offset": 0, "shown": 2, "total": 5, "has_more": true, "next_offset": 2}})
        );
        // За концом набора — пустая последняя страница, а не ошибка.
        let beyond = PageInfo::of_total(9, 0, 5).put_extra(None).unwrap();
        assert_eq!(beyond["page"]["has_more"], false);
        assert!(beyond["page"].get("next_offset").is_none());
    }

    /// «Есть ещё» — только если строк набралось больше страницы.
    #[test]
    fn a_full_page_is_not_a_cut_one() {
        for (found, more) in [(2, false), (3, false), (4, true)] {
            let mut rows: Vec<i32> = (0..found).collect();
            let page = cut(&mut rows, 0, 3);
            assert_eq!((page.shown, page.has_more), (rows.len(), more), "{found}");
            assert!(rows.len() <= 3, "{found}");
        }
    }

    /// #232: прежний узел молча отбросил бы `path` и показал импорты всех файлов.
    #[test]
    fn imports_path_is_refused_when_the_node_ignores_it() {
        let both = args(json!({"repo": "r", "module": "json", "path": "a.py"}));
        let named = json!({"result": [{"module": "json", "line": 1, "file_path": "a.py"}]});
        let unnamed = json!({"result": [{"module": "json", "line": 1}]});
        let asks_id = json!({"error": "Укажите file_id или module"});
        for answer in [&unnamed, &asks_id] {
            let mut answer = answer.clone();
            assert!(finish(&mut answer, "get_imports", &both, true));
            assert!(answer["error"].as_str().unwrap().contains("1.29.0"));
        }
        for (answer, args, remote) in [
            (&named, &both, true),
            (&json!({"result": []}), &both, true),
            (&unnamed, &both, false),
            // Без `path` ответ прежнего узла верен.
            (
                &unnamed,
                &args(json!({"repo": "r", "module": "json"})),
                true,
            ),
        ] {
            let mut same = answer.clone();
            finish(&mut same, "get_imports", args, remote);
            assert_eq!(&same, answer);
        }
    }

    #[test]
    fn slices_join_into_the_whole_set() {
        for size in 1..=8 {
            let (mut offset, mut seen) = (0, Vec::new());
            loop {
                let mut rows: Vec<i32> = (0..7).collect();
                let page = slice(&mut rows, offset, size);
                seen.extend(rows);
                if !page.has_more {
                    break;
                }
                offset += page.shown;
            }
            assert_eq!(seen, (0..7).collect::<Vec<_>>(), "страница {size}");
        }
    }

    #[test]
    fn next_call_keeps_every_argument() {
        let mut payload =
            json!({"page": {"offset": 0, "shown": 2, "has_more": true, "next_offset": 2}});
        add_next_call(
            &mut payload,
            "search_text",
            &args(
                json!({"query": "it's", "repo": "ut", "limit": 2, "language": null, "offset": 0}),
            ),
        );
        assert_eq!(
            payload["page"]["next_call"],
            "search_text(repo='ut', limit=2, query=\"it's\", offset=2)"
        );
        // Последней странице звать нечего.
        let mut last = json!({"page": {"offset": 2, "shown": 1, "has_more": false}});
        add_next_call(&mut last, "search_text", &args(json!({"repo": "ut"})));
        assert!(last["page"].get("next_call").is_none());
    }

    /// Узел прежней версии вернул первую страницу вместо второй — это отказ, а не
    /// данные; отказ самого узла и ответ о готовности не подменяются.
    #[test]
    fn unapplied_offset_is_refused() {
        let call = args(json!({"repo": "far", "offset": 20}));
        let mut old = json!({"result": [1, 2]});
        assert!(finish(&mut old, "get_callers", &call, true));
        assert!(old["error"].as_str().unwrap().contains("1.29.0"), "{old}");
        for same in [
            json!({"status": "indexing"}),
            json!({"error": "нет такого repo"}),
        ] {
            let mut answer = same.clone();
            finish(&mut answer, "get_callers", &call, true);
            assert_eq!(answer, same);
        }
        // Состояние файла в `git_diff` — данные, а не отказ узла.
        let mut patch = json!({"path": "a.bsl", "status": "modified", "patch": "+строка"});
        assert!(finish(&mut patch, "git_diff", &call, true));
        assert!(
            patch["error"].as_str().unwrap().contains("1.29.0"),
            "{patch}"
        );
        for same in [
            json!({"path": "a.bin", "status": "modified", "binary": true, "patch": ""}),
            json!({"status": "federation_error", "message": "узел не отвечает"}),
        ] {
            let mut answer = same.clone();
            finish(&mut answer, "git_diff", &call, true);
            assert_eq!(answer, same);
        }
        // Своему узлу проверка не нужна: он той же версии. Пустому ответу — тоже.
        let mut own = json!({"result": [1, 2]});
        finish(&mut own, "get_callers", &call, false);
        assert_eq!(own, json!({"result": [1, 2]}));
        let mut nothing = json!({"result": [], "hint": "нет вызовов"});
        finish(&mut nothing, "get_callers", &call, true);
        assert_eq!(nothing["hint"], "нет вызовов");
        let mut many = json!({"results": []});
        let names = args(json!({"repo": "a", "names": ["x"], "offset": 1}));
        finish(&mut many, "get_function", &names, false);
        assert!(many["error"].as_str().unwrap().contains("names"), "{many}");
        let mut beyond = json!({"result": [], "hint": "нет вызовов", "page": {"offset": 20, "shown": 0, "has_more": false}});
        finish(&mut beyond, "get_callers", &call, true);
        assert!(
            beyond["hint"].as_str().unwrap().contains("за концом"),
            "{beyond}"
        );
        // Причину, названную инструментом, конец страниц не заслоняет (#267).
        assert!(
            beyond["hint"].as_str().unwrap().contains("нет вызовов"),
            "{beyond}"
        );
        let page =
            |total: u64| json!({"offset": 20, "shown": 0, "has_more": false, "total": total});
        let mut empty = json!({"result": [], "hint": "нет вызовов", "page": page(0)});
        finish(&mut empty, "get_callers", &call, true);
        assert_eq!(empty["hint"], "нет вызовов");
        let mut passed = json!({"result": [], "hint": "нет вызовов", "page": page(7)});
        finish(&mut passed, "get_callers", &call, true);
        assert!(
            !passed["hint"].as_str().unwrap().contains("нет вызовов"),
            "{passed}"
        );
    }

    /// Пустая страница: запись не уместилась — дальше за ней; поиск остановлен раньше
    /// первой находки — пропускать нечего, и тот же вызов продолжением не назван.
    #[test]
    fn empty_page_skips_only_what_cannot_be_shown() {
        let call = |page: PageInfo, sent: Value| {
            let mut payload = json!({});
            page.put(payload.as_object_mut().unwrap());
            finish(&mut payload, "grep_code", &args(sent), false);
            payload["page"]["next_call"].clone()
        };
        let empty = PageInfo::open(0, 0, true);
        let sent = json!({"repo": "a", "regex": "x", "limit": 5});
        assert_eq!(
            call(empty.oversize(true), sent.clone()),
            "grep_code(repo='a', limit=5, regex='x', offset=1)"
        );
        assert_eq!(call(empty, sent), Value::Null);
        // Показанные записи признак не меняет.
        assert!(!PageInfo::open(0, 3, true).oversize(true).oversize);
    }

    /// Репозиторий, до которого очередь не дошла, и ответ без своей страницы ведут к
    /// началу списка; полный ответ никуда не ведёт.
    #[test]
    fn cut_repo_restarts_from_the_beginning() {
        let empty = json!({"offset": 0, "shown": 0, "has_more": true, "next_offset": 0});
        let mut payload = json!({"result": {"repos": [
            {"repo": "a", "status": "skipped", "reason": "limit"},
            {"repo": "b", "status": "partial", "payload": {"truncated": true, "page": empty}},
            {"repo": "c", "status": "partial", "payload": {"result": {"truncated": true}}},
            {"repo": "d", "status": "ok", "payload": {"result": {"truncated": false}}},
        ]}});
        let sent = args(json!({"repos": ["a", "b", "c", "d"], "regex": "x"}));
        add_next_call(&mut payload, "grep_code", &sent);
        for (group, repo) in payload["result"]["repos"]
            .as_array()
            .unwrap()
            .iter()
            .zip(["a", "b", "c"])
        {
            assert_eq!(
                group["next_call"],
                format!("grep_code(repo='{repo}', regex='x')")
            );
        }
        assert!(payload["result"]["repos"][3].get("next_call").is_none());
    }

    /// Прежний узел не знает смещения у списка объектов по имени.
    #[test]
    fn object_list_offset_is_checked() {
        let call = args(json!({"repo": "far", "name_like": "Заказ", "offset": 50}));
        let mut old = json!({"result": {"results": [1], "matched": 1}});
        finish(&mut old, "get_object_structure", &call, true);
        assert!(old["error"].as_str().unwrap().contains("1.29.0"), "{old}");
        let section = args(json!({"repo": "far", "full_name": "Catalog.A", "offset": 50}));
        let mut answer = json!({"result": {"full_name": "Catalog.A"}});
        finish(&mut answer, "get_object_structure", &section, true);
        assert!(answer.get("error").is_none(), "{answer}");
    }

    #[test]
    fn repo_set_gets_a_call_per_repo() {
        let page = json!({"offset": 0, "shown": 1, "has_more": true, "next_offset": 1});
        let mut payload = json!({"result": {"repos": [
            {"repo": "a", "payload": {"page": page}},
            {"repo": "b", "payload": {"result": []}},
        ]}});
        add_next_call(
            &mut payload,
            "grep_code",
            &args(json!({"repos": ["a", "b"], "regex": "x"})),
        );
        assert_eq!(
            payload["result"]["repos"][0]["payload"]["page"]["next_call"],
            "grep_code(repo='a', regex='x', offset=1)"
        );
        assert_eq!(
            payload["result"]["repos"][1]["payload"],
            json!({"result": []})
        );
    }
}
