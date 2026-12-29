// MCP-tool `posting_map` — карта механизма проведения документа 1С.
//
// Отвечает на вопрос «как формируются движения документа и где именно в коде это
// происходит», склеивая четыре слоя индекса:
//
//   1. `declared` — регистры декларативного состава движений
//      (`data_links.link_kind = 'recorder'`, документ → регистр);
//   2. `path`     — файлы и процедуры, достижимые из обработчика проведения по
//      графу вызовов (`proc_call_graph`) вглубь на `depth`;
//   3. `writes`   — ФАКТИЧЕСКИЕ записи движений: вызовы
//      `Движения.<Регистр>.Добавить` / `.Записать` / `.Загрузить` и флаг
//      `Движения.<Регистр>.Записывать = Истина` из тела процедуры, если прямой
//      записи этого регистра в ней нет (действие по конкретному
//      регистру, `level = "register"`), а также `Движения.Записать` (запись всего
//      набора) и `Движения.Добавить` (добавление набора в коллекцию по имени —
//      у обоих `level = "collection"`), атрибутированные процедуре по диапазону
//      строк `functions.line_start..line_end`;
//   4. `mentions` — где объявленные регистры упоминаются в коде
//      (`metadata_code_usages`), ограниченно достижимыми файлами. Это упоминание,
//      а не запись: в модуле менеджера так выглядит и чтение остатков.
//
// Зачем `writes` отдельным слоем. По замеру на живой конфигурации 72 % записей
// движений живут в общих модулях подсистем учёта (803 вызова `Движения.*` против
// 184 в модулях объектов и 131 в модулях менеджера), а у отдельных документов
// (ввод начальных остатков, корректировки регистров) движения формирует именно
// модуль менеджера. Слой `mentions` модуль менеджера исключает по умолчанию —
// как источник запросов остатков, — и без `writes` эти записи терялись молча.
// Теперь фильтр по типу модуля действует только на упоминания, а записи видны в
// любом файле, до которого доходит проведение, в том числе в модуле менеджера.
//
// Чего инструмент не делает: в слое `writes` чтение от записи отличается
// (`.Найти`, `.Количество`, `.ДополнительныеСвойства` отсеиваются), в слое
// `mentions` разделения нет — там любое обращение к регистру. Динамика (имя
// регистра в строке, `Выполнить`) не восстанавливается.
//
// Краевые случаи (все встречены на реальных данных):
//   * у документа может не быть `ОбработкаПроведения` в модулях объекта и
//     менеджера — тогда `entry_point` пуст, `heuristic = true`, ограничение по
//     графу снимается (берутся все файлы, кроме форм и переопределяемых
//     модулей), а слой `writes` продолжает работать: записи видны и без графа;
//   * регистр может не встречаться в коде вообще (движения формирует
//     универсальный механизм по имени из метаданных) — такие регистры попадают
//     в `registers_without_code`, и это содержательный ответ, а не ошибка.
//
// Защита контекста: `declared` ≤ `CAP_DECLARED`, `path` ≤ `CAP_PATH` файлов и
// процедур, `writes` ≤ `CAP_WRITES` строк, `mentions` ≤ `CAP_MENTIONS` строк.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::mcp::cap::{next_call_hint, page_by_bytes, resolve_request_budget};
use code_index_core::mcp::page;
use rusqlite::{params, params_from_iter, OptionalExtension};
use serde_json::{json, Value};

/// Потолок регистров в блоке `declared`.
const CAP_DECLARED: i64 = 500;
/// Потолок файлов и процедур в блоке `path`.
const CAP_PATH: usize = 200;
/// Потолок строк в блоке `mentions` по умолчанию.
const CAP_MENTIONS: i64 = 200;
/// Потолок строк в блоке `writes`.
const CAP_WRITES: usize = 200;
/// Потолок строк вызовов, вычитываемых из `calls` одним запросом (страховка от
/// репозитория, где `Движения.*` зовут десятки тысяч раз; на живой конфигурации
/// таких вызовов около тысячи).
const CAP_CALL_ROWS: i64 = 20_000;
/// Глубина обхода графа вызовов по умолчанию и её максимум.
const DEFAULT_DEPTH: i64 = 3;
const MAX_DEPTH: i64 = 6;
/// Обработчик проведения в русском и английском вариантах встроенного языка.
const POSTING_HANDLERS: &[&str] = &["ОбработкаПроведения", "Posting"];

/// Для текста предупреждений.
const POSTING_HANDLER: &str = "ОбработкаПроведения / Posting";
/// Предупреждение на время отложенной сборки полнотекста (`fts_build_pending`).
const FTS_PENDING_WARNING: &str = "полнотекстовый индекс ещё собирается после массовой индексации, а флаги 'Движения.<Регистр>.Записывать = Истина' отбираются по нему: слой writes может быть неполон, и регистр, у которого в коде есть только флаг, может оказаться в registers_without_code — повторите вызов позже";
/// Члены вызова, которыми движение записывается в набор, в русском и английском
/// вариантах языка (в нижнем регистре: сравнение регистронезависимое — в BSL
/// регистр не различается).
const WRITE_MEMBERS: [&str; 4] = ["добавить", "записать", "add", "write"];
/// Члены набора записей, которых нет у самой коллекции движений: запись только по
/// конкретному регистру. Заполнение из таблицы (`Движения.<Регистр>.Загрузить(Таблица)`)
/// запись на заданное место (`Вставить`) или сразу с видом движения (`ДобавитьПриход`,
/// `ДобавитьДебет`).
const SET_MEMBERS: [&str; 12] = [
    "загрузить",
    "load",
    "вставить",
    "insert",
    "добавитьприход",
    "добавитьрасход",
    "addreceipt",
    "addexpense",
    "добавитьдебет",
    "добавитькредит",
    "adddebit",
    "addcredit",
];
/// Флаг записи набора `Движения.<Регистр>.Записывать = Истина` /
/// `RegisterRecords.<Register>.Write = True`: имя свойства в нижнем регистре и
/// вид, в котором флаг попадает в `member`.
const WRITE_FLAGS: [(&str, &str); 2] = [
    ("записывать", "Записывать = Истина"),
    ("write", "Write = True"),
];
/// Коллекция движений документа: `Движения` / `RegisterRecords`.
const MOVEMENT_HEADS: [&str; 2] = ["движения", "registerrecords"];

/// Запись всего набора — `Движения.Записать` / `RegisterRecords.Write`.
fn is_whole_set_write(member: &str) -> bool {
    matches!(member.to_lowercase().as_str(), "записать" | "write")
}

pub struct PostingMapTool;

/// Строка фактической записи движения. `register = None` — действие по всей
/// коллекции движений: `Движения.Записать` (запись всего набора) или
/// `Движения.Добавить` (добавление набора в коллекцию по имени регистра — имя
/// лежит в аргументе вызова и статически недоступно).
struct WriteRow {
    register: Option<String>,
    member: String,
    procedure: String,
    file: String,
    line: i64,
    hits: i64,
    /// Обход графа вызовов дошёл до самой процедуры, а не только до её файла.
    reached: bool,
}

/// Строка упоминания регистра в коде: регистр → процедура → файл.
struct MentionRow {
    register: String,
    procedure: String,
    file: String,
    hits: i64,
    first_line: i64,
}

/// Результат слоя фактических записей.
struct Writes {
    rows: Vec<WriteRow>,
    scan_limited: bool,
    /// Регистры без найденных записей, чей набор движений код передаёт дальше:
    /// (регистр, где это происходит). Записан ли он там, статически не видно.
    unclear: Vec<(String, String)>,
}

/// Результат слоя упоминаний.
struct Mentions {
    rows: Vec<MentionRow>,
    truncated: bool,
    registers: HashSet<String>,
}

/// Область поиска фактических записей.
enum WriteScope<'a> {
    /// Обход графа нашёл точку входа: смотрим только достижимые файлы.
    Files(&'a HashSet<String>),
    /// Точки входа нет: все файлы, кроме форм и переопределяемых модулей.
    AllExceptForms,
}

impl IndexTool for PostingMapTool {
    fn name(&self) -> &str {
        "posting_map"
    }

    fn description(&self) -> &str {
        "Карта механизма проведения документа 1С: что документ пишет по метаданным \
         (recorder-рёбра; регистр вне состава движений не показывается, даже если \
         общий код пишет его для других документов), какой код достижим от обработчика проведения по графу \
         вызовов, где в этом коде движения ФАКТИЧЕСКИ записываются и где регистры \
         лишь упоминаются. Слой 'writes' — вызовы 'Движения.<Регистр>.Добавить' / \
         '.ДобавитьПриход' / '.ДобавитьРасход' / '.Записать' / '.Загрузить' (level=register), флаг '.Записывать = Истина' там, \
         где в процедуре нет прямой записи этого регистра (level=register, \
         member='Записывать = Истина'), 'Движения.Записать' (запись всего набора, \
         whole_set=true) и 'Движения.Добавить' (level=collection), в английском варианте \
         языка — 'RegisterRecords.<Register>.Add' / '.Write' / '.Load', флаг \
         '.Write = True' и т. д., с именем процедуры, файла и строки. Запись через \
         переменную (Набор = Движения.<Регистр>; Набор.Добавить()) тоже учитывается. \
         Набор, переданный в другую процедуру без видимой записи, назван в warnings, и \
         writes.complete=false. reached=false у строки writes: файл достижим, но до самой \
         процедуры обход на глубину depth не дошёл — при проведении она может не вызываться. \
         Слой 'mentions' — \
         обращения к регистрам из metadata_code_usages, \
         ограниченные достижимыми файлами (модуль менеджера по умолчанию исключён: \
         там запросы остатков). Слои не смешиваются: упоминание — не запись. Если \
         обработчика проведения в модулях объекта и менеджера нет, возвращает \
         heuristic=true и строит карту без ограничения по графу (записи видны и без \
          него). Если writes.has_more=true, передайте writes.next_offset как writes_offset \
          с теми же object и depth. В этом режиме возвращается только страница writes. \
          writes_offset=0 запрашивает её с начала, max_response_bytes задаёт бюджет страницы. \
          registers_without_code учитывает обращения за пределами видимых строк. \
          registers_without_code_complete=false означает неполное покрытие исходных данных. \
         For BSL/1C repositories only."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "object": {
                    "type": "string",
                    "description": "Документ, например 'Document.РеализацияТоваровУслуг'"
                },
                "depth": {
                    "type": "integer",
                    "description": "Глубина обхода графа вызовов от обработчика проведения, 1..6 (по умолчанию 3)"
                },
                "include_manager_module": {
                    "type": "boolean",
                    "description": "Включать модуль менеджера в слой УПОМИНАНИЙ (по умолчанию false: он даёт запросы остатков). На слой writes не влияет: записи в модуле менеджера видны, если проведение до этого модуля доходит"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Потолок строк mentions (по умолчанию 200, максимум 200)"
                },
                "writes_offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Смещение страницы записей. При указании возвращается только writes. Начало — 0, продолжение — writes.next_offset"
                },
                "list": crate::tools::list_schema(),
                "offset": crate::tools::offset_schema(),
                "max_response_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Байтовый бюджет страницы writes при указанном writes_offset либо страницы items при list=true"
                }
            },
            "required": ["repo", "object"]
        })
    }

    fn adopt_object_name(&self, args: &mut serde_json::Map<String, Value>) {
        crate::tools::adopt_object_name(self, "object", args);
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
            let object = match crate::tools::object_value(&args, "object") {
                Some(s) => crate::code_usages::normalize_object_ref(s).into_owned(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'object' (string) — ожидается документ, например 'Document.РеализацияТоваровУслуг'"
                    }));
                }
            };

            let depth = args
                .get("depth")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_DEPTH)
                .clamp(1, MAX_DEPTH);
            let include_manager_module = args
                .get("include_manager_module")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = args
                .get("limit")
                .and_then(Value::as_i64)
                .filter(|n| *n > 0)
                .unwrap_or(CAP_MENTIONS)
                .min(CAP_MENTIONS);
            let list_offset = crate::tools::offset_arg(&args);
            let list = list_offset > 0 || args.get("list").and_then(Value::as_bool) == Some(true);
            // Список отдаёт упоминания целиком: размер ответа держит страница.
            let limit = if list { i64::from(u32::MAX) } else { limit };
            let writes_offset = args
                .get("writes_offset")
                .and_then(Value::as_u64)
                .map(|offset| usize::try_from(offset).unwrap_or(usize::MAX));

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Имя приводим к записи из конфигурации: иначе иной регистр кириллицы
            // молча даёт пустые блоки («движений нет»).
            let object = crate::tools::canonical_object_name(conn, &object);

            let (declared, declared_truncated) = match declared_registers(conn, &object) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (declared): {}", e)
                    }))
                }
            };

            let mut warnings: Vec<String> = Vec::new();
            if declared.is_empty() {
                warnings.push(format!(
                    "у объекта '{}' нет декларативных движений (recorder-рёбер): либо это не документ, либо состав движений не заполнен в метаданных",
                    object
                ));
            }

            let entry = match resolve_entry_point(conn, &object, &mut warnings) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (entry point): {}", e)
                    }))
                }
            };

            let (reach_files, reach_procs, reach_keys) = match &entry {
                Some(key) => match reachable(conn, key, depth) {
                    Ok(v) => v,
                    Err(e) => {
                        return crate::tools::wrap_error(json!({
                            "error": format!("database error (call graph): {}", e)
                        }))
                    }
                },
                None => (Vec::new(), Vec::new(), HashSet::new()),
            };

            let heuristic = entry.is_none();
            if heuristic {
                warnings.push(format!(
                    "обработчик проведения ('{}') не найден ни в модуле объекта, ни в модуле менеджера: код проведения лежит в общем модуле, в модуле расширения или отсутствует в выгрузке; карта построена без ограничения по графу вызовов (исключены формы и переопределяемые модули), а слой записей показывает все записи по объявленным регистрам",
                    POSTING_HANDLER
                ));
            }

            let reach_set: HashSet<String> = reach_files.iter().cloned().collect();
            let scope = if heuristic {
                WriteScope::AllExceptForms
            } else {
                WriteScope::Files(&reach_set)
            };

            // Флаги `Записывать = Истина` отбираются полнотекстовым индексом. Пока
            // демон досчитывает его после массовой загрузки, слой записей неполон:
            // говорим об этом, а не отдаём регистр в `registers_without_code` молча.
            let fts_pending = !declared.is_empty() && storage.fts_build_pending();
            if fts_pending {
                warnings.push(FTS_PENDING_WARNING.to_string());
            }

            let mut writes = match collect_writes(conn, &declared, scope) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (writes): {}", e)
                    }))
                }
            };
            if writes.scan_limited {
                warnings.push(format!(
                    "поиск записей ограничен {CAP_CALL_ROWS} вызовами; набор writes может быть неполон"
                ));
            }
            if !heuristic {
                mark_unreached(&mut writes.rows, &reach_keys);
            }
            let code_complete = !declared_truncated && !fts_pending && !writes.scan_limited;
            // Набор движений передан дальше, а записи в него не видно: регистр
            // нельзя назвать ни записанным, ни оставшимся без кода (#169).
            for (register, place) in &writes.unclear {
                warnings.push(format!(
                    "{register}: набор движений используется в {place}, но запись в него не распознана — проверьте это место"
                ));
            }
            let writes_complete = code_complete && writes.unclear.is_empty();
            if let Some(offset) = writes_offset {
                let requested = args
                    .get("max_response_bytes")
                    .and_then(Value::as_u64)
                    .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
                return write_page(
                    &object,
                    ctx.repo,
                    depth,
                    writes.rows,
                    offset,
                    writes_complete,
                    requested,
                );
            }

            let mentions = match build_mentions(
                conn,
                &object,
                &reach_files,
                include_manager_module,
                heuristic,
                limit,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (mentions): {}", e)
                    }))
                }
            };

            // Регистры без обращений в коде — содержательный ответ: движения
            // формирует универсальный механизм по имени регистра из метаданных.
            let mut untouched =
                registers_without_code(&declared, &writes.rows, &mentions.registers);
            untouched.retain(|r| !writes.unclear.iter().any(|(register, _)| register == r));

            // Счётчики считаем ДО перемещения векторов в json! — модель цитирует
            // готовое число, а не пересчитывает массив.
            let declared_count = declared.len();
            let files_count = reach_files.len();
            let procs_count = reach_procs.len();
            let files_truncated = files_count > CAP_PATH;
            let procs_truncated = procs_count > CAP_PATH;
            let writes_total = writes.rows.len();
            let mentions_count = mentions.rows.len();
            let mentions_json: Vec<Value> = mentions.rows.into_iter().map(mention_json).collect();
            if list {
                let mut items = Vec::new();
                let mut push = |section: &str, rows: Vec<Value>| {
                    items.extend(rows.into_iter().map(|row| match row {
                        Value::Object(mut row) => {
                            row.insert("section".into(), json!(section));
                            Value::Object(row)
                        }
                        name => json!({"section": section, "value": name}),
                    }));
                };
                push("declared", declared.iter().map(|r| json!(r)).collect());
                push("path.files", reach_files.iter().map(|f| json!(f)).collect());
                push(
                    "path.procedures",
                    reach_procs.iter().map(|p| json!(p)).collect(),
                );
                push("writes", writes.rows.into_iter().map(write_json).collect());
                push("mentions", mentions_json);
                push(
                    "registers_without_code",
                    untouched.iter().map(|r| json!(r)).collect(),
                );
                let head = json!({
                    "object": object,
                    "depth": depth,
                    "scope": if heuristic { "heuristic" } else { "call_graph" },
                    "entry_point": entry,
                    "heuristic": heuristic,
                    "declared_count": declared_count,
                    "files_count": files_count,
                    "procedures_count": procs_count,
                    "writes_total": writes_total,
                    "writes_complete": writes_complete,
                    "mentions_count": mentions_count,
                    "registers_without_code_complete": code_complete,
                    "warnings": warnings,
                });
                let budget = resolve_request_budget(
                    args.get("max_response_bytes")
                        .and_then(Value::as_u64)
                        .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                );
                let answer = page::list_page(head, items, list_offset, budget.applied);
                return crate::tools::wrap_with_meta_structural(answer, Vec::new(), false);
            }

            let writes_json = writes
                .rows
                .into_iter()
                .take(CAP_WRITES)
                .map(write_json)
                .collect();
            let mut response = crate::tools::wrap_with_meta(
                "posting_map",
                json!({
                    "object": object,
                    "depth": depth,
                    "scope": if heuristic { "heuristic" } else { "call_graph" },
                    "entry_point": entry,
                    "heuristic": heuristic,
                    "declared": {
                        "registers": declared,
                        "count": declared_count,
                        "truncated": declared_truncated,
                    },
                    "path": {
                        "files": reach_files.iter().take(CAP_PATH).collect::<Vec<_>>(),
                        "files_count": files_count,
                        "files_truncated": files_truncated,
                        "procedures": reach_procs.iter().take(CAP_PATH).collect::<Vec<_>>(),
                        "procedures_count": procs_count,
                        "procedures_truncated": procs_truncated,
                    },
                    "writes": writes_response(writes_json, 0, writes_total, writes_complete),
                    "mentions": {
                        "rows": mentions_json,
                        "count": mentions_count,
                        "truncated": mentions.truncated,
                    },
                    "registers_without_code": untouched,
                    "registers_without_code_complete": code_complete,
                    "warnings": warnings,
                }),
                Vec::new(),
            );
            // Общий байтовый страж может дополнительно укоротить видимый префикс.
            set_write_cursor(&mut response["result"]["writes"], 0, writes_total);
            let writes = &response["result"]["writes"];
            if declared_truncated
                || files_truncated
                || procs_truncated
                || mentions.truncated
                || response["response_truncated"] == true
            {
                // Срезаны не только записи: продолжение — список всех разделов.
                let pin = json!({"list": true, "limit": null});
                response["result"]["page"] = page::first(None, pin);
            } else if writes["has_more"] == true {
                let page = json!({
                    "offset": 0, "shown": writes["count"], "total": writes_total,
                    "has_more": true, "pin": {"writes_offset": writes["next_offset"]},
                });
                response["result"]["page"] = page;
            }
            response
        })
    }
}

fn mention_json(row: MentionRow) -> Value {
    json!({
        "register": row.register,
        "procedure": row.procedure,
        "file": row.file,
        "hits": row.hits,
        "first_line": row.first_line,
    })
}

fn write_json(row: WriteRow) -> Value {
    let level = if row.register.is_some() {
        "register"
    } else {
        "collection"
    };
    let whole_set = row.register.is_none() && is_whole_set_write(&row.member);
    let mut value = json!({
        "register": row.register,
        "level": level,
        "whole_set": whole_set,
        "member": row.member,
        "procedure": row.procedure,
        "file": row.file,
        "line": row.line,
        "hits": row.hits,
    });
    if !row.reached {
        value["reached"] = json!(false);
    }
    value
}

/// Отметить записи из процедур, до которых обход графа не дошёл. Строки остаются в
/// ответе: ребро могло не разрешиться или оказаться глубже `depth`.
fn mark_unreached(rows: &mut [WriteRow], reached: &HashSet<(String, String)>) {
    for row in rows {
        let key = (row.file.clone(), row.procedure.to_lowercase());
        row.reached = reached.contains(&key);
    }
}

fn set_write_cursor(payload: &mut Value, offset: usize, total: usize) {
    let rows = payload["rows"]
        .as_array()
        .expect("writes contains a rows array");
    let shown = rows.len();
    let whole_set = rows.iter().filter(|row| row["whole_set"] == true).count();
    let next = offset + shown;
    let has_more = next < total;
    payload["count"] = json!(shown);
    payload["whole_set_count"] = json!(whole_set);
    payload["truncated"] = json!(has_more);
    payload["has_more"] = json!(has_more);
    payload["next_offset"] = json!(has_more.then_some(next));
}

fn writes_response(rows: Vec<Value>, offset: usize, total: usize, complete: bool) -> Value {
    let mut payload = json!({"rows": rows, "offset": offset, "total": total, "complete": complete});
    set_write_cursor(&mut payload, offset, total);
    payload
}

fn write_page(
    object: &str,
    repo: &str,
    depth: i64,
    rows: Vec<WriteRow>,
    offset: usize,
    complete: bool,
    requested: Option<usize>,
) -> Value {
    let total = rows.len();
    let offset = offset.min(total);
    let budget = resolve_request_budget(requested);
    let window = rows
        .into_iter()
        .skip(offset)
        .take(CAP_WRITES)
        .map(write_json)
        .collect();
    let page = page_by_bytes(window, 0, budget.applied);
    let mut result = json!({
        "object": object,
        "depth": depth,
        "writes": writes_response(page.items, offset, total, complete),
        "response_budget_applied": budget.applied,
    });
    if let Some(next) = result["writes"]["next_offset"].as_u64() {
        let mut args = vec![
            ("repo", json!(repo)),
            ("object", json!(object)),
            ("depth", json!(depth)),
            ("writes_offset", json!(next)),
        ];
        if let Some(requested) = budget.requested {
            args.push(("max_response_bytes", json!(requested)));
        }
        result["hint"] = json!(next_call_hint("posting_map", &args));
        result["page"] = json!({
            "offset": offset, "shown": result["writes"]["count"], "total": total,
            "has_more": true, "pin": {"writes_offset": next},
        });
    }
    let response = crate::tools::wrap_with_meta_structural(result, Vec::new(), false);
    if budget.applied != 0 && response.to_string().len() > budget.applied {
        return crate::tools::wrap_error(json!({
            "error": "страница writes превышает бюджет ответа",
            "hint": "Увеличьте max_response_bytes и повторите запрос с тем же writes_offset."
        }));
    }
    response
}

/// Регистры декларативного состава движений документа (recorder-рёбра).
/// Возвращает (имена регистров, truncated).
fn declared_registers(
    conn: &rusqlite::Connection,
    object: &str,
) -> rusqlite::Result<(Vec<String>, bool)> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT to_object FROM data_links \
         WHERE repo = 'default' AND link_kind = 'recorder' AND from_object = ?1 \
         ORDER BY to_object LIMIT ?2",
    )?;
    // CAP+1 — чтобы отличить «ровно CAP» от «есть ещё».
    let rows = stmt.query_map(params![object, CAP_DECLARED + 1], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    let truncated = out.len() as i64 > CAP_DECLARED;
    if truncated {
        out.truncate(CAP_DECLARED as usize);
    }
    Ok((out, truncated))
}

/// Модули объекта из `metadata_modules`: (module_type, code_path). Модуль объекта
/// идёт раньше модуля менеджера, основной конфигурации — раньше модулей расширений.
fn object_modules(
    conn: &rusqlite::Connection,
    object: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let (meta_type, name) = match object.split_once('.') {
        Some(v) => v,
        None => return Ok(Vec::new()),
    };
    let folder = match crate::tools::meta_type_to_folder(meta_type) {
        Some(f) => f,
        None => return Ok(Vec::new()),
    };
    // object_name в metadata_modules — «папка во множественном числе» + имя.
    let owner = format!("{}.{}", folder, name);
    let mut stmt = conn.prepare(
        "SELECT module_type, code_path FROM metadata_modules \
         WHERE repo = 'default' AND object_name = ?1 AND code_path IS NOT NULL \
           AND module_type IN ('ObjectModule', 'ManagerModule') \
         ORDER BY CASE WHEN extension_name IS NULL OR extension_name = '' THEN 0 ELSE 1 END, \
                  CASE module_type WHEN 'ObjectModule' THEN 0 ELSE 1 END, code_path",
    )?;
    let rows = stmt.query_map(params![owner], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Точка входа обхода — `ОбработкаПроведения` в модуле объекта или менеджера.
/// Возвращает ключ процедуры `<путь>::<Имя>`.
///
/// «Похожую по имени» процедуру точкой входа не подставляем: на регламентной
/// операции такая подстановка дала карту из двух файлов и нуля записей при
/// 97 объявленных регистрах — ответ выглядел точным (`scope = call_graph`),
/// будучи неверным. Нет обработчика — значит эвристический режим, а похожая по
/// имени процедура остаётся подсказкой в `warnings`.
fn resolve_entry_point(
    conn: &rusqlite::Connection,
    object: &str,
    warnings: &mut Vec<String>,
) -> rusqlite::Result<Option<String>> {
    let modules = object_modules(conn, object)?;
    if modules.is_empty() {
        warnings.push(format!(
            "в metadata_modules нет модулей объекта '{}' — выгрузка неполная либо объект не проиндексирован",
            object
        ));
        return Ok(None);
    }
    for (_, path) in &modules {
        for handler in POSTING_HANDLERS {
            if let Some(name) = find_proc(conn, path, handler)? {
                return Ok(Some(format!("{}::{}", path, name)));
            }
        }
    }
    for (module_type, path) in &modules {
        if let Some(name) = find_proc_like(conn, path)? {
            warnings.push(format!(
                "обработчик '{}' не найден; ближайшая по имени процедура — '{}' модуля {} ({})",
                POSTING_HANDLER, name, module_type, path
            ));
            break;
        }
    }
    Ok(None)
}

/// Первая процедура файла с этим именем в любом регистре. Порядок — по строке объявления.
fn find_proc(
    conn: &rusqlite::Connection,
    path: &str,
    name: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT f.name FROM functions f JOIN files fl ON fl.id = f.file_id \
         WHERE fl.path = ?1 AND length(f.name) = length(?2) \
           AND lower(f.name) = lower(?2) ORDER BY f.line_start LIMIT 1",
        params![path, name],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

/// Первая процедура файла с «Проведен» или «Posting» в имени — только для подсказки
/// в `warnings`, точкой входа она не становится.
fn find_proc_like(conn: &rusqlite::Connection, path: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT f.name FROM functions f JOIN files fl ON fl.id = f.file_id \
         WHERE fl.path = ?1 AND (lower(f.name) LIKE '%проведен%' OR f.name LIKE '%Posting%') \
         ORDER BY f.line_start LIMIT 1",
        params![path],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

/// Достижимые из точки входа файлы, имена процедур и их пары.
type Reach = (Vec<String>, Vec<String>, HashSet<(String, String)>);

/// Достижимые из точки входа файлы и имена процедур (обход в ширину средствами
/// recursive CTE). Возвращает (файлы, процедуры) — оба отсортированы и без дублей — и
/// пары (файл, имя процедуры в нижнем регистре).
fn reachable(conn: &rusqlite::Connection, entry: &str, depth: i64) -> rusqlite::Result<Reach> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE chain(key, depth) AS ( \
             SELECT ?1, 0 \
             UNION \
             SELECT c.callee_proc_key, ch.depth + 1 \
               FROM proc_call_graph c JOIN chain ch ON c.caller_proc_key = ch.key \
              WHERE c.repo = 'default' AND c.callee_proc_key IS NOT NULL AND ch.depth < ?2 \
         ) \
         SELECT DISTINCT key FROM chain",
    )?;
    let rows = stmt.query_map(params![entry, depth], |r| r.get::<_, String>(0))?;
    let mut files: Vec<String> = Vec::new();
    let mut procs: Vec<String> = Vec::new();
    let mut keys = HashSet::new();
    let mut seen = HashSet::new();
    for row in rows {
        let key = row?;
        let (path, name) = split_proc_key(&key);
        keys.insert((path.clone(), name.to_lowercase()));
        if !path.is_empty() && seen.insert(path.clone()) {
            files.push(path);
        }
        if !name.is_empty() {
            procs.push(name);
        }
    }
    files.sort();
    procs.sort();
    procs.dedup();
    Ok((files, procs, keys))
}

/// `<путь>::<Имя>` → (путь, имя). Ключ без разделителя остаётся путём.
fn split_proc_key(key: &str) -> (String, String) {
    match key.split_once("::") {
        Some((path, name)) => (path.to_string(), name.to_string()),
        None => (key.to_string(), String::new()),
    }
}

/// Разобрать имя вызова: `Движения.<Регистр>.<Член>` или `Движения.<Член>`.
/// Возвращает (имя регистра, член) только для записи движения — чтение и
/// настройка набора отсеиваются здесь, а не подстрочным фильтром.
fn parse_movement_call(callee: &str) -> Option<(Option<&str>, &str)> {
    let mut parts = callee.split('.');
    let head = parts.next()?;
    if !MOVEMENT_HEADS.contains(&head.to_lowercase().as_str()) {
        return None;
    }
    let second = parts.next()?;
    let third = parts.next();
    let member = third.unwrap_or(second);
    let member_lc = member.to_lowercase();
    let of_set = third.is_some() && SET_MEMBERS.contains(&member_lc.as_str());
    if !(of_set || WRITE_MEMBERS.contains(&member_lc.as_str())) {
        return None;
    }
    // Глубже двух сегментов после `Движения` — это свойство набора
    // (`Движения.Хозрасчетный.ДополнительныеСвойства.Вставить`), не запись.
    if third.is_some() && parts.next().is_some() {
        return None;
    }
    Some(match third {
        Some(_) => (Some(second), member),
        None => (None, member),
    })
}

/// Отбор файлов области записей: SQL-условие по `fl.path` и его параметры —
/// общий для вызовов (`calls`) и тел процедур (`functions`).
#[derive(Default)]
struct ScopeFilter {
    sql: String,
    binds: Vec<rusqlite::types::Value>,
    /// Область — перечень достижимых файлов, а не вся конфигурация.
    listed: bool,
}

impl ScopeFilter {
    /// Запрос тел процедур области, подходящих под полнотекстовый образец.
    ///
    /// Перечень файлов обходится первым. Если начать с полнотекста, читаются строки
    /// сотен процедур всей конфигурации: они вытесняют из кэша соединения страницы,
    /// нужные слою упоминаний, и карта небольшого документа строится вдвое дольше.
    fn bodies_sql(&self, pattern: &str) -> String {
        let columns = "SELECT f.file_id, fl.path, f.name, f.line_start, f.body";
        if self.listed {
            format!(
                "{columns} FROM files fl CROSS JOIN functions f ON f.file_id = fl.id \
                  WHERE f.id IN (SELECT rowid FROM fts_functions \
                                  WHERE fts_functions MATCH 'body : ({pattern})'){}",
                self.sql
            )
        } else {
            format!(
                "{columns} FROM fts_functions ft \
                   JOIN functions f ON f.id = ft.rowid \
                   JOIN files fl ON fl.id = f.file_id \
                  WHERE fts_functions MATCH 'body : ({pattern})'{}",
                self.sql
            )
        }
    }
}

/// Флаг `Движения.<Регистр>.Записывать = Истина`, найденный в теле процедуры.
struct WriteFlag {
    file_id: i64,
    path: String,
    procedure: String,
    register: String,
    member: String,
    line: i64,
}

/// Имена свойства-флага из [`WRITE_FLAGS`] через разделитель — для регулярного
/// выражения и для полнотекстового запроса.
fn write_flag_names(separator: &str) -> String {
    let names: Vec<&str> = WRITE_FLAGS.iter().map(|(name, _)| *name).collect();
    names.join(separator)
}

/// Флаг записи набора в начале строки: `Движения.<Регистр>.Записывать = Истина`
/// / `RegisterRecords.<Register>.Write = True`, без учёта регистра букв.
fn write_flag_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        // After the literal, require the statement to end. A Boolean expression
        // can continue on the next line, including after an inline comment.
        regex::Regex::new(&format!(
            concat!(
                r"(?im)^[ \t]*(?:{heads})\.([\p{{L}}\p{{N}}_]+)",
                r"\.({flags})[ \t]*=[ \t]*(?:Истина|True)\b",
                r"(?:[ \t\r\n]|//[^\r\n]*)*(?:;|(?:КонецПроцедуры|EndProcedure|КонецФункции|EndFunction",
                r"|КонецЕсли|EndIf|ИначеЕсли|ElsIf|Иначе|Else|КонецЦикла|EndDo|КонецПопытки|EndTry|Исключение|Except)\b)",
            ),
            heads = MOVEMENT_HEADS.join("|"),
            flags = write_flag_names("|"),
        ))
        .expect("write flag regex")
    })
}

/// Флаги `Записывать = Истина` в телах процедур области записей. Тела
/// отбираются полнотекстовым индексом — в теле есть и коллекция движений, и имя
/// флага, — точная проверка — регулярным выражением. Отбор через `LIKE` без
/// точки входа перебирает все процедуры конфигурации: на ERP УХ это секунды на
/// вызов против сотых долей.
fn collect_write_flags(
    conn: &rusqlite::Connection,
    scope: &ScopeFilter,
) -> rusqlite::Result<Vec<WriteFlag>> {
    // Токенайзер unicode61 сворачивает регистр и кириллицы, и латиницы, а точка
    // для него разделитель: `Движения.<Регистр>.Записывать` даёт оба слова.
    let sql = scope.bodies_sql(&format!(
        "({}) AND ({})",
        MOVEMENT_HEADS.join(" OR "),
        write_flag_names(" OR ")
    ));
    let re = write_flag_regex();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(scope.binds.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (file_id, path, procedure, line_start, body) = row?;
        for caps in re.captures_iter(&body) {
            let start = caps.get(0).map_or(0, |m| m.start());
            let name = caps[2].to_lowercase();
            let Some((_, member)) = WRITE_FLAGS.iter().find(|(flag, _)| *flag == name) else {
                continue;
            };
            out.push(WriteFlag {
                file_id,
                path: path.clone(),
                procedure: procedure.clone(),
                register: caps[1].to_string(),
                member: (*member).to_string(),
                line: line_start + body[..start].matches('\n').count() as i64,
            });
        }
    }
    Ok(out)
}

/// Запись через переменную с набором движений.
struct SetWrite {
    file_id: i64,
    path: String,
    procedure: String,
    register: String,
    member: String,
    line: i64,
    flag: bool,
}

/// Что делает код с наборами движений вне прямой записи.
#[derive(Default)]
struct RecordSets {
    writes: Vec<SetWrite>,
    /// Регистр → место, где его набор передан дальше: параметром, в структуру, в
    /// переменную без последующей записи.
    passed_on: BTreeMap<String, String>,
}

/// Код строки без комментария и содержимого строковых литералов. Продолжение
/// многострочного литерала (`|…`) — текст, а не код.
fn code_of_line(line: &str) -> String {
    if line.trim_start().starts_with('|') {
        return String::new();
    }
    let mut out = String::with_capacity(line.len());
    let mut in_literal = false;
    let mut rest = line.chars().peekable();
    while let Some(ch) = rest.next() {
        match ch {
            '"' => in_literal = !in_literal,
            '/' if !in_literal && rest.peek() == Some(&'/') => break,
            _ if in_literal => {}
            _ => out.push(ch),
        }
    }
    out
}

fn record_set_regexes() -> &'static (regex::Regex, regex::Regex, regex::Regex) {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex, regex::Regex)> =
        std::sync::OnceLock::new();
    RE.get_or_init(|| {
        let word = r"[\p{L}_][\p{L}\p{N}_]*";
        let build = |pattern: String| regex::Regex::new(&pattern).expect("record set regex");
        (
            // Присваивание переменной; вторая группа — правая часть.
            build(format!(r"(?i)^\s*({word})\s*=\s*(.*?)\s*$")),
            // Набор регистра в коллекции движений.
            build(format!(
                r"(?i)(?:^|[^\p{{L}}\p{{N}}_])(?:{})\s*\.\s*({word})",
                MOVEMENT_HEADS.join("|")
            )),
            // Обращение к члену переменной.
            build(format!(
                r"(?i)(?:^|[^\p{{L}}\p{{N}}_.])({word})\s*\.\s*({word})\s*(\(|=\s*(?:Истина|True)\s*$)?"
            )),
        )
    })
}

/// Набор движений, взятый сам по себе: после имени регистра нет ни `.`, ни `[`.
fn bare_set_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(&format!(
            r"(?i)(?:{})\s*\.\s*[\p{{L}}_][\p{{L}}\p{{N}}_]*(?:[ \t]*[^.\[ \t\p{{L}}\p{{N}}_]|[ \t]+[\p{{L}}\p{{N}}_]|[ \t]*\z)",
            MOVEMENT_HEADS.join("|")
        ))
        .expect("bare record set regex")
    })
}

/// Есть ли в строке коллекция движений.
fn names_movements(line: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(&format!("(?i)(?:{})", MOVEMENT_HEADS.join("|"))).expect("heads regex")
    })
    .is_match(line)
}

/// Записи через переменные с наборами движений и наборы, переданные дальше.
/// Переменная прослеживается внутри одной процедуры: новое присваивание меняет её
/// набор, как при выполнении сверху вниз.
///
/// Построчный разбор дороже самой карты, поэтому тело без отдельно взятого набора
/// (`Движения.<Регистр>` без члена после него) отсеивает одно выражение.
fn collect_record_sets(
    conn: &rusqlite::Connection,
    scope: &ScopeFilter,
    declared_by_name: &HashMap<String, String>,
) -> rusqlite::Result<RecordSets> {
    let mut stmt = conn.prepare(&scope.bodies_sql(&MOVEMENT_HEADS.join(" OR ")))?;
    let mut rows = stmt.query(params_from_iter(scope.binds.iter()))?;
    let bare_set = bare_set_regex();
    let mut out = RecordSets::default();
    while let Some(row) = rows.next()? {
        let body = row.get_ref(4)?.as_str().unwrap_or_default();
        if !bare_set.is_match(body) {
            continue;
        }
        let (file_id, path): (i64, String) = (row.get(0)?, row.get(1)?);
        let (procedure, start): (String, i64) = (row.get(2)?, row.get(3)?);
        scan_record_sets(body, declared_by_name, &mut |register, line, found| {
            let line = start + line as i64;
            match found {
                Some((member, flag)) => out.writes.push(SetWrite {
                    file_id,
                    path: path.clone(),
                    procedure: procedure.clone(),
                    register: register.to_string(),
                    member,
                    line,
                    flag,
                }),
                None => {
                    out.passed_on
                        .entry(register.to_string())
                        .or_insert_with(|| format!("{procedure} ({path}:{line})"));
                }
            }
        });
    }
    Ok(out)
}

/// Приёмник находок: регистр, номер строки тела и запись — член набора с признаком
/// флага. `None` вместо записи — набор передан дальше.
type SetReport<'a> = dyn FnMut(&str, usize, Option<(String, bool)>) + 'a;

/// Разобрать тело одной процедуры.
fn scan_record_sets(
    body: &str,
    declared_by_name: &HashMap<String, String>,
    report: &mut SetReport<'_>,
) {
    /// Переменная с набором: регистр, строка присваивания, была ли запись.
    struct SetVariable<'a> {
        register: &'a str,
        line: usize,
        written: bool,
    }
    let (assignment, movement_set, member_access) = record_set_regexes();
    let mut variables: HashMap<String, SetVariable<'_>> = HashMap::new();
    for (number, line) in body.lines().enumerate() {
        // Пока набора в переменной нет, интересна только строка с самой коллекцией.
        if variables.is_empty() && !names_movements(line) {
            continue;
        }
        let code = code_of_line(line);
        for statement in code.split(';') {
            for access in member_access.captures_iter(statement) {
                let Some(variable) = variables.get_mut(&access[1].to_lowercase()) else {
                    continue;
                };
                let member = access[2].to_lowercase();
                let tail = access.get(3).map_or("", |m| m.as_str());
                if tail == "("
                    && (WRITE_MEMBERS.contains(&member.as_str())
                        || SET_MEMBERS.contains(&member.as_str()))
                {
                    variable.written = true;
                    report(
                        variable.register,
                        number,
                        Some((access[2].to_string(), false)),
                    );
                } else if tail.starts_with('=') {
                    if let Some((_, shown)) = WRITE_FLAGS.iter().find(|(flag, _)| *flag == member) {
                        variable.written = true;
                        report(variable.register, number, Some((shown.to_string(), true)));
                    }
                }
            }
            let assigned = assignment.captures(statement);
            let mut taken = None;
            for set in movement_set.captures_iter(statement) {
                let Some(register) = declared_by_name.get(&set[1].to_lowercase()) else {
                    continue;
                };
                let end = set.get(0).map_or(0, |m| m.end());
                // `Движения.<Регистр>.Член` разбирают `calls` и поиск флагов, а обход
                // строк набора его никуда не передаёт.
                let start = set.get(0).map_or(0, |m| m.start());
                let before = statement[..start].trim_end().to_lowercase();
                if statement[end..].trim_start().starts_with(['.', '['])
                    || before.ends_with(" из")
                    || before.ends_with(" in")
                {
                    continue;
                }
                let whole = assigned.as_ref().is_some_and(|a| {
                    a.get(2).is_some_and(|value| {
                        value.end() == end && !value.as_str().contains(['(', ',', ' '])
                    })
                });
                if whole {
                    taken = Some(register.as_str());
                } else {
                    report(register, number, None);
                }
            }
            if let Some(target) = assigned {
                let name = target[1].to_lowercase();
                let previous = match taken {
                    Some(register) => variables.insert(
                        name,
                        SetVariable {
                            register,
                            line: number,
                            written: false,
                        },
                    ),
                    None => variables.remove(&name),
                };
                if let Some(previous) = previous.filter(|v| !v.written) {
                    report(previous.register, previous.line, None);
                }
            }
        }
    }
    for variable in variables.into_values().filter(|v| !v.written) {
        report(variable.register, variable.line, None);
    }
}

/// Фактические записи движений по объявленным регистрам документа.
///
/// Источник — таблица `calls` ядра: `Движения.<Регистр>.Добавить` хранится там
/// именем вызова целиком, поэтому имя регистра не нужно угадывать. Совпадение с
/// объявленным составом регистронезависимое (BSL), сравнение делается в Rust —
/// SQLite `lower()` кириллицу не сворачивает.
///
/// Вызовы по всей коллекции (`Движения.Записать` — запись набора, `Движения.Добавить`
/// — добавление набора по имени) к регистру не привязаны: они остаются в ответе
/// только из файлов, где уже найдены записи по регистрам этого документа, — иначе
/// в ответ попадали бы чужие документы.
fn collect_writes(
    conn: &rusqlite::Connection,
    declared: &[String],
    scope: WriteScope<'_>,
) -> rusqlite::Result<Writes> {
    let mut declared_by_name: HashMap<String, String> = HashMap::new();
    for full in declared {
        if let Some((_, name)) = full.split_once('.') {
            declared_by_name.insert(name.to_lowercase(), full.clone());
        }
    }
    // Без объявленных регистров запись привязать не к чему: строки по регистру
    // отсеются все, а вызовы по коллекции остаются только рядом с ними.
    if declared_by_name.is_empty() {
        return Ok(Writes {
            rows: Vec::new(),
            scan_limited: false,
            unclear: Vec::new(),
        });
    }

    // Коллекция движений во всех написаниях из кода: `LIKE` регистр кириллицы различает.
    let mut heads = vec![
        "'Движения.%'".to_string(),
        "'RegisterRecords.%'".to_string(),
    ];
    let written = code_index_core::storage::bsl_prefix_spellings(conn, "callee", "Движения.");
    for head in written.unwrap_or_default() {
        if head != "Движения." {
            heads.push(format!("'{head}%'"));
        }
    }
    let mut sql = format!(
        "SELECT c.file_id, fl.path, c.callee, c.line, c.caller \
           FROM calls c JOIN files fl ON fl.id = c.file_id \
          WHERE (c.callee LIKE {})",
        heads.join(" OR c.callee LIKE ")
    );
    let mut scope_filter = ScopeFilter::default();
    match scope {
        WriteScope::Files(files) => {
            if files.is_empty() {
                return Ok(Writes {
                    rows: Vec::new(),
                    scan_limited: false,
                    unclear: Vec::new(),
                });
            }
            let placeholders = vec!["?"; files.len()].join(",");
            scope_filter.listed = true;
            scope_filter.sql = format!(" AND fl.path IN ({})", placeholders);
            let mut sorted: Vec<&String> = files.iter().collect();
            sorted.sort();
            for path in sorted {
                scope_filter
                    .binds
                    .push(rusqlite::types::Value::Text(path.clone()));
            }
        }
        WriteScope::AllExceptForms => {
            scope_filter.sql = " AND fl.path NOT LIKE '%/Forms/%' \
                  AND fl.path NOT LIKE '%/Form/%' \
                  AND fl.path NOT LIKE '%Переопределяемый%' \
                  AND fl.path NOT LIKE '%Overridable%'"
                .to_string();
        }
    }
    sql.push_str(&scope_filter.sql);
    let mut binds = scope_filter.binds.clone();
    sql.push_str(" LIMIT ?");
    binds.push(rusqlite::types::Value::Integer(CAP_CALL_ROWS + 1));

    /// Одна найденная запись до агрегации.
    struct Pending {
        file_id: i64,
        path: String,
        register: Option<String>,
        member: String,
        line: i64,
        caller: String,
        /// Флаг `Записывать = Истина`, а не вызов.
        flag: bool,
    }

    let mut pending: Vec<Pending> = Vec::new();
    let mut scan_limited = false;
    {
        let mut stmt = conn.prepare(&sql)?;
        let raw = stmt.query_map(params_from_iter(binds.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for (index, row) in raw.enumerate() {
            let (file_id, path, callee, line, caller) = row?;
            if index == CAP_CALL_ROWS as usize {
                scan_limited = true;
                break;
            }
            let Some((register, member)) = parse_movement_call(&callee) else {
                continue;
            };
            match register {
                Some(name) => match declared_by_name.get(&name.to_lowercase()) {
                    Some(full) => pending.push(Pending {
                        file_id,
                        path,
                        register: Some(full.clone()),
                        member: member.to_string(),
                        line,
                        caller,
                        flag: false,
                    }),
                    // Регистр, которого нет в объявленном составе этого документа.
                    None => continue,
                },
                None => pending.push(Pending {
                    file_id,
                    path,
                    register: None,
                    member: member.to_string(),
                    line,
                    caller,
                    flag: false,
                }),
            }
        }
    }

    // Флаг записи набора `Движения.<Регистр>.Записывать = Истина` — присваивание,
    // а не вызов, в `calls` его нет: ищем в телах процедур той же области. Набор
    // с этим флагом платформа записывает после проведения; типовой код так
    // готовит регистры, которые затем заполняет общий механизм по имени.
    for flag in collect_write_flags(conn, &scope_filter)? {
        let Some(full) = declared_by_name.get(&flag.register.to_lowercase()) else {
            continue;
        };
        pending.push(Pending {
            file_id: flag.file_id,
            path: flag.path,
            register: Some(full.clone()),
            member: flag.member,
            line: flag.line,
            caller: flag.procedure,
            flag: true,
        });
    }

    // Набор движений в переменной: `Набор = Движения.<Регистр>`, дальше запись
    // через неё. В `calls` у такого вызова имени коллекции нет (#169).
    let sets = collect_record_sets(conn, &scope_filter, &declared_by_name)?;
    for write in sets.writes {
        pending.push(Pending {
            file_id: write.file_id,
            path: write.path,
            register: Some(write.register),
            member: write.member,
            line: write.line,
            caller: write.procedure,
            flag: write.flag,
        });
    }

    // «Движения.Записать» оставляем только там, где пишутся регистры этого
    // документа: иначе в ответ попадут записи чужих документов.
    let files_with_registers: HashSet<String> = pending
        .iter()
        .filter(|p| p.register.is_some())
        .map(|p| p.path.clone())
        .collect();
    pending.retain(|p| p.register.is_some() || files_with_registers.contains(&p.path));

    // Процедура по диапазону строк: функции читаем один раз на файл, а не
    // запросом на каждую запись.
    let mut ids: Vec<i64> = pending.iter().map(|p| p.file_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut by_file: HashMap<i64, Vec<(i64, i64, String)>> = HashMap::new();
    if !ids.is_empty() {
        let placeholders = vec!["?"; ids.len()].join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT file_id, name, line_start, line_end FROM functions \
             WHERE file_id IN ({})",
            placeholders
        ))?;
        let rows = stmt.query_map(params_from_iter(ids.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (file_id, name, start, end) = row?;
            by_file.entry(file_id).or_default().push((start, end, name));
        }
    }

    let resolved: Vec<(Pending, String)> = pending
        .into_iter()
        .map(|p| {
            let procedure = by_file
                .get(&p.file_id)
                .and_then(|fns| {
                    fns.iter()
                        .filter(|(start, end, _)| *start <= p.line && p.line <= *end)
                        .max_by_key(|(start, _, _)| *start)
                        .map(|(_, _, name)| name.clone())
                })
                .unwrap_or_else(|| p.caller.clone());
            (p, procedure)
        })
        .collect();

    // Флаг рядом с прямой записью того же регистра в той же процедуре нового
    // места не называет, а строку занимает: на документах с сотнями записей
    // такие дубли вытесняют настоящие вызовы за `CAP_WRITES` и за бюджет размера
    // ответа. Строку даёт только флаг, у которого в процедуре прямой записи нет.
    let direct: HashSet<(&str, &str, &str)> = resolved
        .iter()
        .filter(|(p, _)| !p.flag)
        .filter_map(|(p, procedure)| {
            let register = p.register.as_deref()?;
            Some((register, procedure.as_str(), p.path.as_str()))
        })
        .collect();

    // Агрегат: (регистр, член, процедура, файл) → (число вхождений, первая строка).
    let mut agg: BTreeMap<(String, String, String, String), (i64, i64)> = BTreeMap::new();
    for (p, procedure) in &resolved {
        let register = p.register.as_deref().unwrap_or_default();
        if p.flag && direct.contains(&(register, procedure.as_str(), p.path.as_str())) {
            continue;
        }
        let key = (
            register.to_string(),
            p.member.clone(),
            procedure.clone(),
            p.path.clone(),
        );
        let entry = agg.entry(key).or_insert((0, p.line));
        entry.0 += 1;
        if p.line < entry.1 {
            entry.1 = p.line;
        }
    }

    let mut rows: Vec<WriteRow> = agg
        .into_iter()
        .map(
            |((register, member, procedure, file), (hits, line))| WriteRow {
                register: if register.is_empty() {
                    None
                } else {
                    Some(register)
                },
                member,
                procedure,
                file,
                line,
                hits,
                reached: true,
            },
        )
        .collect();
    rows.sort_by(|a, b| {
        b.hits
            .cmp(&a.hits)
            .then_with(|| a.register.cmp(&b.register))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    let written: HashSet<&str> = rows.iter().filter_map(|r| r.register.as_deref()).collect();
    let unclear = sets
        .passed_on
        .into_iter()
        .filter(|(register, _)| !written.contains(register.as_str()))
        .collect();
    Ok(Writes {
        rows,
        scan_limited,
        unclear,
    })
}

/// Карта «регистр → процедура → файл» по обращениям к регистрам в коде. Без
/// точки входа граф не ограничивает выборку: тогда (и только тогда) отсекаем
/// формы и переопределяемые модули. Модуль менеджера исключается, пока
/// `include_manager_module` не выставлен, — и только здесь: фактические записи
/// движений в достижимом модуле менеджера видны и без него (слой `writes`).
fn build_mentions(
    conn: &rusqlite::Connection,
    object: &str,
    reach_files: &[String],
    include_manager_module: bool,
    heuristic: bool,
    limit: i64,
) -> rusqlite::Result<Mentions> {
    let mut scope = String::from(
        "FROM metadata_code_usages u \
           JOIN data_links d ON d.repo = u.repo AND d.to_object_key = u.object_ref_key \
                            AND d.link_kind = 'recorder' AND d.from_object = ?1 \
           JOIN files fl ON fl.path = u.file_path \
           JOIN functions f ON f.file_id = fl.id AND u.line BETWEEN f.line_start AND f.line_end \
          WHERE u.repo = 'default'",
    );
    let mut binds: Vec<String> = vec![object.to_string()];

    if reach_files.is_empty() {
        if heuristic {
            scope.push_str(
                " AND u.file_path NOT LIKE '%/Forms/%' \
                  AND u.file_path NOT LIKE '%Переопределяемый%' \
                  AND u.file_path NOT LIKE '%Overridable%'",
            );
        }
    } else {
        let placeholders = vec!["?"; reach_files.len()].join(",");
        scope.push_str(&format!(" AND u.file_path IN ({})", placeholders));
        binds.extend(reach_files.iter().cloned());
    }
    if !include_manager_module {
        scope.push_str(" AND u.file_path NOT LIKE '%/Ext/ManagerModule.bsl'");
    }
    // Both the examples and coverage come from one grouping of the same usage
    // rows. Repeating the joins for coverage makes large documents much slower.
    let sql = format!(
        "WITH grouped AS MATERIALIZED (
             SELECT d.to_object AS register, f.name AS procedure, u.file_path AS file,
                    COUNT(*) AS hits, MIN(u.line) AS first_line
             {scope} GROUP BY d.to_object, f.name, u.file_path
         ), sample AS (
             SELECT * FROM grouped ORDER BY hits DESC, register, procedure, file LIMIT ?
         )
         SELECT register, procedure, file, hits, first_line, 0 AS coverage FROM sample
         UNION ALL
         SELECT register, NULL, NULL, 0, 0, 1 FROM grouped GROUP BY register
         ORDER BY coverage, hits DESC, register, procedure, file"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut args: Vec<rusqlite::types::Value> = binds.into_iter().map(Into::into).collect();
    args.push((limit + 1).into());
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut out = Vec::new();
    let mut registers = HashSet::new();
    while let Some(row) = rows.next()? {
        let register = row.get(0)?;
        if row.get::<_, bool>(5)? {
            registers.insert(register);
        } else {
            out.push(MentionRow {
                register,
                procedure: row.get(1)?,
                file: row.get(2)?,
                hits: row.get(3)?,
                first_line: row.get(4)?,
            });
        }
    }
    let truncated = out.len() as i64 > limit;
    out.truncate(limit as usize);
    Ok(Mentions {
        rows: out,
        truncated,
        registers,
    })
}

/// Объявленные регистры, которых нет ни в записях, ни в упоминаниях.
fn registers_without_code(
    declared: &[String],
    writes: &[WriteRow],
    mentions: &HashSet<String>,
) -> Vec<String> {
    let mut touched: HashSet<&str> = HashSet::new();
    for w in writes {
        if let Some(r) = &w.register {
            touched.insert(r.as_str());
        }
    }
    declared
        .iter()
        .filter(|r| !touched.contains(r.as_str()) && !mentions.contains(*r))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_index_core::storage::Storage;
    use tempfile::TempDir;

    const DOC: &str = "Document.ТестовыйДокумент";
    const REG_ACC: &str = "AccumulationRegister.РегНакопления";
    const REG_ACC_OTHER: &str = "AccumulationRegister.ЧужойРегистр";
    const REG_ACC_SILENT: &str = "AccumulationRegister.РегБезКода";
    const REG_BUH: &str = "AccountingRegister.РегБухгалтерии";
    const OBJ_MODULE: &str = "base/Documents/ТестовыйДокумент/Ext/ObjectModule.bsl";
    const MGR_MODULE: &str = "base/Documents/ТестовыйДокумент/Ext/ManagerModule.bsl";
    const COM_MODULE: &str = "base/CommonModules/УчетТоваров/Ext/Module.bsl";
    const FORM_MODULE: &str = "base/Documents/ТестовыйДокумент/Forms/Форма/Ext/Form/Module.bsl";

    /// Срез реальной конфигурации: записи движений в общем модуле (типовой
    /// случай — 72 % записей), запись в модуле менеджера, чтение вместо записи,
    /// запись по чужому регистру, упоминание без записи и объявленный регистр
    /// вообще без кода.
    fn fixture() -> (TempDir, Storage) {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let conn = storage.conn();

        let add_file = |path: &str| -> i64 {
            conn.execute(
                "INSERT INTO files (path, content_hash, language, lines_total) \
                 VALUES (?1, 'h', 'bsl', 100)",
                params![path],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let f_obj = add_file(OBJ_MODULE);
        let f_mgr = add_file(MGR_MODULE);
        let f_com = add_file(COM_MODULE);
        let f_form = add_file(FORM_MODULE);

        for (file_id, name, start, end) in [
            (f_obj, "ОбработкаПроведения", 10_i64, 30_i64),
            (f_com, "СформироватьДвижения", 20, 40),
            (f_mgr, "СформироватьПроводки", 5, 15),
            (f_form, "ПриЗаписи", 1, 10),
        ] {
            conn.execute(
                "INSERT INTO functions (file_id, name, line_start, line_end) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![file_id, name, start, end],
            )
            .unwrap();
        }

        // Граф: обработчик проведения зовёт общий модуль (типовой случай) и
        // модуль менеджера — второй нужен, чтобы проверить, что слой записей
        // его не исключает, а слой упоминаний исключает.
        for (caller, callee, file) in [
            (
                format!("{}::ОбработкаПроведения", OBJ_MODULE),
                "СформироватьДвижения",
                COM_MODULE,
            ),
            (
                format!("{}::ОбработкаПроведения", OBJ_MODULE),
                "СформироватьПроводки",
                MGR_MODULE,
            ),
        ] {
            conn.execute(
                "INSERT INTO proc_call_graph \
                     (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
                 VALUES ('default', ?1, ?2, ?3, 'direct')",
                params![caller, callee, format!("{}::{}", file, callee)],
            )
            .unwrap();
        }

        for (path, callee, line, caller) in [
            (
                COM_MODULE,
                "Движения.РегНакопления.Добавить",
                25_i64,
                "СформироватьДвижения",
            ),
            (
                COM_MODULE,
                "Движения.РегНакопления.Найти",
                27,
                "СформироватьДвижения",
            ),
            (
                COM_MODULE,
                "Движения.ЧужойРегистр.Добавить",
                26,
                "СформироватьДвижения",
            ),
            (COM_MODULE, "Движения.Записать", 28, "СформироватьДвижения"),
            (MGR_MODULE, "Движения.Добавить", 14, "СформироватьПроводки"),
            (
                MGR_MODULE,
                "Движения.РегБухгалтерии.Добавить",
                12,
                "СформироватьПроводки",
            ),
            (
                MGR_MODULE,
                "Движения.РегБухгалтерии.ДополнительныеСвойства.Вставить",
                13,
                "СформироватьПроводки",
            ),
            (
                FORM_MODULE,
                "Движения.РегНакопления.Добавить",
                6,
                "ПриЗаписи",
            ),
        ] {
            let file_id: i64 = conn
                .query_row("SELECT id FROM files WHERE path = ?1", params![path], |r| {
                    r.get(0)
                })
                .unwrap();
            conn.execute(
                "INSERT INTO calls (file_id, caller, callee, line) VALUES (?1, ?2, ?3, ?4)",
                params![file_id, caller, callee, line],
            )
            .unwrap();
        }

        // Декларативный состав движений: три регистра, один из них — без кода.
        for register in [REG_ACC, REG_BUH, REG_ACC_SILENT] {
            conn.execute(
                "INSERT INTO data_links \
                     (repo, from_object, from_path, to_object, to_object_key, link_kind) \
                 VALUES ('default', ?1, '', ?2, ?3, 'recorder')",
                params![DOC, register, register.to_lowercase()],
            )
            .unwrap();
        }
        // Упоминания: общий модуль (запись), модуль менеджера (шум запросов) и
        // обращение к регистру, которого нет в составе движений документа.
        for (register, path, line) in [
            (REG_ACC, COM_MODULE, 25_i64),
            (REG_BUH, MGR_MODULE, 12),
            (REG_ACC_OTHER, COM_MODULE, 26),
        ] {
            conn.execute(
                "INSERT INTO metadata_code_usages \
                     (repo, object_ref, object_ref_key, usage_kind, file_path, line) \
                 VALUES ('default', ?1, ?2, 'manager', ?3, ?4)",
                params![register, register.to_lowercase(), path, line],
            )
            .unwrap();
        }

        // Модули объекта: код проведения документа.
        for (object_name, module_type, path) in [
            ("Documents.ТестовыйДокумент", "ObjectModule", OBJ_MODULE),
            ("Documents.ТестовыйДокумент", "ManagerModule", MGR_MODULE),
        ] {
            conn.execute(
                "INSERT INTO metadata_modules \
                     (repo, full_name, object_name, module_type, object_id, property_id, code_path) \
                 VALUES ('default', ?1, ?2, ?3, 'oid', 'pid', ?4)",
                params![
                    format!("{}.{}", object_name, module_type),
                    object_name,
                    module_type,
                    path
                ],
            )
            .unwrap();
        }

        (tmp, storage)
    }

    fn declared(conn: &rusqlite::Connection) -> Vec<String> {
        declared_registers(conn, DOC).unwrap().0
    }

    fn reach_set(conn: &rusqlite::Connection) -> HashSet<String> {
        let entry = resolve_entry_point(conn, DOC, &mut Vec::new())
            .unwrap()
            .expect("обработчик проведения в фикстуре есть");
        reachable(conn, &entry, DEFAULT_DEPTH)
            .unwrap()
            .0
            .into_iter()
            .collect()
    }

    #[test]
    fn parse_movement_call_takes_writes_only() {
        assert_eq!(
            parse_movement_call("Движения.РегНакопления.Добавить"),
            Some((Some("РегНакопления"), "Добавить"))
        );
        assert_eq!(
            parse_movement_call("Движения.Хозрасчетный.Записать"),
            Some((Some("Хозрасчетный"), "Записать"))
        );
        assert_eq!(
            parse_movement_call("Движения.Записать"),
            Some((None, "Записать"))
        );
        // Добавление набора в коллекцию по имени — тоже действие по коллекции,
        // а не запись в базу: имя регистра лежит в аргументе и не индексируется.
        assert_eq!(
            parse_movement_call("Движения.Добавить"),
            Some((None, "Добавить"))
        );
        // Загрузка набора из таблицы значений — запись по регистру; у самой
        // коллекции движений метода загрузки нет.
        assert_eq!(
            parse_movement_call("Движения.РегНакопления.Загрузить"),
            Some((Some("РегНакопления"), "Загрузить"))
        );
        assert_eq!(
            parse_movement_call("RegisterRecords.Answers.Load"),
            Some((Some("Answers"), "Load"))
        );
        assert_eq!(parse_movement_call("Движения.Загрузить"), None);
        // Запись сразу с видом движения.
        for member in ["ДобавитьПриход", "ДОБАВИТЬРАСХОД", "AddReceipt", "Вставить"]
        {
            assert_eq!(
                parse_movement_call(&format!("Движения.РегНакопления.{member}")),
                Some((Some("РегНакопления"), member))
            );
            assert_eq!(parse_movement_call(&format!("Движения.{member}")), None);
        }
        // Чтение, поиск и свойства набора записью не считаются.
        assert_eq!(parse_movement_call("Движения.РегНакопления.Найти"), None);
        assert_eq!(
            parse_movement_call("Движения.РегНакопления.Количество"),
            None
        );
        assert_eq!(
            parse_movement_call("Движения.РегБухгалтерии.ДополнительныеСвойства.Вставить"),
            None
        );
        // Не про движения — не наше.
        assert_eq!(parse_movement_call("Запрос.Выполнить"), None);
    }

    #[test]
    fn writes_are_attributed_to_procedure_and_register() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let hit = writes
            .rows
            .iter()
            .find(|r| r.register.as_deref() == Some(REG_ACC))
            .expect("запись движения в общем модуле должна быть найдена");
        assert_eq!(hit.procedure, "СформироватьДвижения");
        assert_eq!(hit.file, COM_MODULE);
        assert_eq!(hit.line, 25);
        assert_eq!(hit.member, "Добавить");
        assert_eq!(hit.hits, 1);
    }

    #[test]
    fn write_flag_in_body_is_a_register_write() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        // Регистр без вызовов в `calls`: набор готовит флаг, заполняет общий
        // механизм по имени. Закомментированный флаг, флаг чужого регистра и
        // `Ложь` записью не считаются.
        conn.execute(
            "UPDATE functions SET body = ?1 WHERE name = 'СформироватьДвижения'",
            params![
                "Процедура СформироватьДвижения()\r\n\
                 \tДвижения.РегБезКода.Записывать = Истина;\r\n\
                 \t// Движения.РегНакопления.Записывать = Истина;\r\n\
                 \tДвижения.ЧужойРегистр.Записывать = Истина;\r\n\
                 \tДвижения.РегНакопления.Записывать = Ложь;\r\n\
                 \tregisterrecords.РегБухгалтерии.WRITE=true;\r\n\
                 КонецПроцедуры"
            ],
        )
        .unwrap();

        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let flags: Vec<(&str, &str, i64)> = writes
            .rows
            .iter()
            .filter(|r| r.member.contains('='))
            .map(|r| {
                (
                    r.register.as_deref().unwrap_or(""),
                    r.member.as_str(),
                    r.line,
                )
            })
            .collect();
        assert_eq!(
            flags,
            vec![
                (REG_BUH, "Write = True", 25),
                (REG_ACC_SILENT, "Записывать = Истина", 21),
            ]
        );
        let silent = writes
            .rows
            .iter()
            .find(|r| r.register.as_deref() == Some(REG_ACC_SILENT))
            .unwrap();
        assert_eq!(silent.procedure, "СформироватьДвижения");
        assert_eq!(silent.file, COM_MODULE);

        // Без точки входа (эвристика) флаг тоже виден.
        let all = collect_writes(conn, &declared, WriteScope::AllExceptForms).unwrap();
        assert!(all
            .rows
            .iter()
            .any(|r| r.register.as_deref() == Some(REG_ACC_SILENT)));
    }

    /// Флаг рядом с прямой записью того же регистра в той же процедуре строки
    /// не даёт: место записи уже названо вызовом. Флаг регистра без вызовов
    /// остаётся — в любом регистре букв, кириллица в том числе.
    #[test]
    fn write_flag_next_to_direct_write_adds_no_row() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        // В `calls` у этой процедуры уже есть `Движения.РегНакопления.Добавить`.
        conn.execute(
            "UPDATE functions SET body = ?1 WHERE name = 'СформироватьДвижения'",
            params![
                "Процедура СформироватьДвижения()\r\n\
                 \tДвижения.РегНакопления.Записывать = Истина;\r\n\
                 \tДВИЖЕНИЯ.РЕГБЕЗКОДА.ЗАПИСЫВАТЬ = ИСТИНА;\r\n\
                 КонецПроцедуры"
            ],
        )
        .unwrap();

        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let of_register = |register: &str| -> Vec<(&str, i64)> {
            writes
                .rows
                .iter()
                .filter(|r| r.register.as_deref() == Some(register))
                .map(|r| (r.member.as_str(), r.line))
                .collect()
        };
        assert_eq!(of_register(REG_ACC), vec![("Добавить", 25)]);
        assert_eq!(
            of_register(REG_ACC_SILENT),
            vec![("Записывать = Истина", 22)]
        );
    }

    /// Пока полнотекст не собран, флаги находятся не все — ответ говорит об этом.
    #[test]
    fn pending_fulltext_is_reported_in_warnings() {
        let warnings_of = |pending: bool| -> Vec<String> {
            let (_tmp, storage) = fixture();
            storage.set_fts_build_pending(pending).unwrap();
            let pool = code_index_core::storage::StoragePool::single(storage);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let out = runtime.block_on(PostingMapTool.execute(
                json!({ "repo": "default", "object": DOC }),
                ToolContext {
                    repo: "default",
                    root_path: None,
                    language: Some("bsl"),
                    storage: &pool,
                },
            ));
            out["result"]["warnings"]
                .as_array()
                .expect("warnings — массив")
                .iter()
                .filter_map(|w| w.as_str().map(str::to_string))
                .collect()
        };
        assert!(warnings_of(true)
            .iter()
            .any(|w| w.as_str() == FTS_PENDING_WARNING));
        assert!(warnings_of(false).is_empty());
    }

    #[test]
    fn write_flag_requires_a_standalone_true_literal() {
        let body = concat!(
            "Движения.Рег.Записывать = Истина И Ложь;\n",
            "RegisterRecords.Reg.Write = True // the expression continues\n",
            "    And False;\n",
            "Движения.Рег.Записывать = Истина; // literal\n",
            "RegisterRecords.Last.Write = True\n",
            "EndProcedure",
        );
        let registers: Vec<_> = write_flag_regex()
            .captures_iter(body)
            .map(|capture| capture.get(1).unwrap().as_str())
            .collect();
        assert_eq!(registers, ["Рег", "Last"]);
    }

    #[test]
    fn writes_ignore_reads_and_undeclared_registers() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        // Чужой регистр — не состав движений этого документа.
        assert!(!writes
            .rows
            .iter()
            .any(|r| r.register.as_deref() == Some(REG_ACC_OTHER)));
        // `.Найти` — чтение, а не запись.
        assert!(writes.rows.iter().all(|r| r.member != "Найти"));
        // Свойство набора записью не считается.
        assert!(writes
            .rows
            .iter()
            .all(|r| r.file != MGR_MODULE || r.line != 13));
    }

    #[test]
    fn writes_keep_manager_module_while_mentions_drop_it() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);

        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let mgr_write = writes
            .rows
            .iter()
            .find(|r| r.register.as_deref() == Some(REG_BUH))
            .expect("запись в модуле менеджера должна остаться в слое writes");
        assert_eq!(mgr_write.procedure, "СформироватьПроводки");
        assert_eq!(mgr_write.file, MGR_MODULE);

        // Слой упоминаний модуль менеджера исключает по умолчанию…
        let reach: Vec<String> = files.iter().cloned().collect();
        let mentions = build_mentions(conn, DOC, &reach, false, false, CAP_MENTIONS).unwrap();
        assert!(mentions.rows.iter().all(|r| r.file != MGR_MODULE));
        assert!(mentions.rows.iter().any(|r| r.file == COM_MODULE));

        // …а с явным флагом — включает.
        let mentions = build_mentions(conn, DOC, &reach, true, false, CAP_MENTIONS).unwrap();
        assert!(mentions.rows.iter().any(|r| r.file == MGR_MODULE));
    }

    #[test]
    fn whole_set_write_kept_only_next_to_register_writes() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let whole: Vec<&WriteRow> = writes
            .rows
            .iter()
            .filter(|r| r.register.is_none())
            .collect();
        // Коллекционные вызовы видны из файлов, где пишутся регистры этого
        // документа: `Движения.Записать` — в общем модуле (запись всего набора),
        // `Движения.Добавить` — в модуле менеджера (добавление набора по имени).
        assert_eq!(whole.len(), 2);
        let flush = whole
            .iter()
            .find(|r| r.member == "Записать")
            .expect("запись всего набора");
        assert_eq!(flush.file, COM_MODULE);
        assert!(flush.register.is_none());
        let add = whole
            .iter()
            .find(|r| r.member == "Добавить")
            .expect("добавление набора в коллекцию");
        assert_eq!(add.file, MGR_MODULE);
        assert!(add.register.is_none());
    }

    #[test]
    fn parse_movement_call_understands_english_variant() {
        assert_eq!(
            parse_movement_call("RegisterRecords.РегНакопления.Add"),
            Some((Some("РегНакопления"), "Add"))
        );
        assert_eq!(
            parse_movement_call("registerrecords.Sales.write"),
            Some((Some("Sales"), "write"))
        );
        assert_eq!(
            parse_movement_call("RegisterRecords.Write"),
            Some((None, "Write"))
        );
        assert_eq!(parse_movement_call("RegisterRecords.Sales.Find"), None);
        assert!(is_whole_set_write("Write") && is_whole_set_write("ЗАПИСАТЬ"));
        assert!(!is_whole_set_write("Add"));
    }

    /// Английский вариант языка: те же записи, что в срезе, но `RegisterRecords.*`
    /// с `Add`/`Write`. Модуль `…Overridable` в эвристике отсекается так же, как
    /// `…Переопределяемый`.
    #[test]
    fn english_register_records_are_writes() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        for (ru, en) in [
            ("Движения.", "RegisterRecords."),
            (".Добавить", ".Add"),
            (".Записать", ".Write"),
        ] {
            conn.execute(
                "UPDATE calls SET callee = replace(callee, ?1, ?2)",
                params![ru, en],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO files (path, content_hash, language, lines_total) \
             VALUES ('base/CommonModules/PostingOverridable/Ext/Module.bsl', 'h', 'bsl', 10)",
            [],
        )
        .unwrap();
        let overridable = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO calls (file_id, caller, callee, line) \
             VALUES (?1, 'OnPosting', 'RegisterRecords.РегНакопления.Add', 3)",
            params![overridable],
        )
        .unwrap();

        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let hit = writes
            .rows
            .iter()
            .find(|r| r.register.as_deref() == Some(REG_ACC))
            .expect("запись RegisterRecords.<Регистр>.Add должна быть найдена");
        assert_eq!(hit.file, COM_MODULE);
        assert_eq!(hit.member, "Add");
        assert!(
            writes
                .rows
                .iter()
                .any(|r| r.register.is_none() && is_whole_set_write(&r.member)),
            "RegisterRecords.Write — запись всего набора"
        );

        let all = collect_writes(conn, &declared, WriteScope::AllExceptForms).unwrap();
        assert!(all
            .rows
            .iter()
            .any(|r| r.register.as_deref() == Some(REG_ACC)));
        assert!(
            all.rows.iter().all(|r| !r.file.contains("Overridable")),
            "модуль …Overridable в эвристике не участвует"
        );
    }

    /// Обход доходит до файла через одну процедуру, а запись лежит в соседней,
    /// которую никто не вызывает: строка остаётся, но отмечена (#169).
    #[test]
    fn write_in_unreached_procedure_of_reached_file_is_marked() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) \
             SELECT id, 'НиктоНеВызывает', 50, 60 FROM files WHERE path = ?1",
            params![MGR_MODULE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO calls (file_id, caller, callee, line) \
             SELECT id, 'НиктоНеВызывает', 'Движения.РегБезКода.Добавить', 55 \
               FROM files WHERE path = ?1",
            params![MGR_MODULE],
        )
        .unwrap();
        // Регистр букв в ключе графа и в `functions` может различаться.
        conn.execute(
            "UPDATE functions SET name = 'СФОРМИРОВАТЬПРОВОДКИ' WHERE name = 'СформироватьПроводки'",
            [],
        )
        .unwrap();

        let entry = resolve_entry_point(conn, DOC, &mut Vec::new())
            .unwrap()
            .unwrap();
        let (files, _, keys) = reachable(conn, &entry, DEFAULT_DEPTH).unwrap();
        let files: HashSet<String> = files.into_iter().collect();
        let mut writes = collect_writes(conn, &declared(conn), WriteScope::Files(&files)).unwrap();
        mark_unreached(&mut writes.rows, &keys);

        let rows: Vec<Value> = writes.rows.into_iter().map(write_json).collect();
        let marked: Vec<&Value> = rows.iter().filter(|r| r["reached"] == false).collect();
        assert_eq!(marked.len(), 1, "{rows:?}");
        assert_eq!(marked[0]["procedure"], "НиктоНеВызывает");
        assert_eq!(marked[0]["register"], REG_ACC_SILENT);
        assert!(rows
            .iter()
            .any(|r| r["procedure"] == "СФОРМИРОВАТЬПРОВОДКИ" && r.get("reached").is_none()));
    }

    #[test]
    fn form_module_writes_are_outside_call_graph_scope() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        // Форма не достижима от обработчика проведения — её записи в карту не идут.
        assert!(writes.rows.iter().all(|r| r.file != FORM_MODULE));
    }

    #[test]
    fn write_pages_preserve_all_rows_across_both_caps() {
        let rows = || {
            (0..CAP_WRITES + 5)
                .map(|line| WriteRow {
                    register: Some(REG_ACC.to_string()),
                    member: "Добавить".to_string(),
                    procedure: "ОбработкаПроведения".to_string(),
                    file: OBJ_MODULE.to_string(),
                    line: line as i64,
                    hits: 1,
                    reached: true,
                })
                .collect()
        };
        let response = write_page(
            DOC,
            "default",
            DEFAULT_DEPTH,
            rows(),
            0,
            true,
            Some(100_000),
        );
        assert_eq!(response["result"]["writes"]["count"], CAP_WRITES);
        assert_eq!(response["result"]["writes"]["next_offset"], CAP_WRITES);

        let mut delivered = Vec::new();
        let mut offset = 0;
        loop {
            let response = write_page(
                DOC,
                "default",
                DEFAULT_DEPTH,
                rows(),
                offset,
                true,
                Some(4_096),
            );
            assert!(response.to_string().len() <= 4_096);
            let page = &response["result"]["writes"];
            let items = page["rows"].as_array().unwrap();
            assert!(!items.is_empty() && items.len() < CAP_WRITES);
            delivered.extend(items.iter().map(|row| row["line"].as_u64().unwrap()));
            let Some(next) = page["next_offset"].as_u64() else {
                assert_eq!(page["has_more"], false);
                break;
            };
            assert_eq!(next as usize, offset + items.len());
            assert!(response["result"]["hint"]
                .as_str()
                .unwrap()
                .contains("max_response_bytes=4096"));
            offset = next as usize;
        }
        assert_eq!(delivered, (0..(CAP_WRITES + 5) as u64).collect::<Vec<_>>());
        let after_end = write_page(
            DOC,
            "default",
            DEFAULT_DEPTH,
            rows(),
            usize::MAX,
            true,
            None,
        );
        assert_eq!(after_end["result"]["writes"]["count"], 0);
        assert_eq!(after_end["result"]["writes"]["has_more"], false);
        let tiny = write_page(DOC, "default", DEFAULT_DEPTH, rows(), 0, true, Some(64));
        assert!(tiny["result"]["error"].as_str().unwrap().contains("бюджет"));
    }

    #[test]
    fn summary_write_cursor_follows_rows_delivered_after_generic_cap() {
        let rows = (0..CAP_WRITES)
            .map(|line| {
                json!({"line": line, "whole_set": false,
                                                        "file": "x".repeat(220)})
            })
            .collect();
        let payload = json!({"writes": writes_response(rows, 0, CAP_WRITES + 5, true)});
        let (mut output, capped) = code_index_core::mcp::cap::cap_response(payload, 8_000);
        assert!(capped);
        set_write_cursor(&mut output["writes"], 0, CAP_WRITES + 5);
        let delivered = output["writes"]["rows"].as_array().unwrap().len();
        assert!(delivered > 0 && delivered < CAP_WRITES);
        assert_eq!(output["writes"]["next_offset"], delivered);
        assert_eq!(output["writes"]["count"], delivered);
        assert_eq!(output["writes"]["total"], CAP_WRITES + 5);
    }

    #[test]
    fn mentions_beyond_the_row_limit_still_count_as_code() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let reach: Vec<_> = files.into_iter().collect();
        let mentions = build_mentions(conn, DOC, &reach, true, false, 1).unwrap();
        assert!(mentions.truncated);
        assert_eq!(mentions.rows.len(), 1);
        assert!(mentions.registers.contains(REG_ACC));
        assert!(mentions.registers.contains(REG_BUH));
        let silent = registers_without_code(&declared(conn), &[], &mentions.registers);
        assert_eq!(silent, [REG_ACC_SILENT]);
    }

    #[test]
    fn registers_without_code_lists_registers_without_writes_and_mentions() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let files = reach_set(conn);
        let declared = declared(conn);
        let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
        let reach: Vec<String> = files.iter().cloned().collect();
        let mentions = build_mentions(conn, DOC, &reach, true, false, CAP_MENTIONS).unwrap();
        let silent = registers_without_code(&declared, &writes.rows, &mentions.registers);
        assert_eq!(silent, vec![REG_ACC_SILENT.to_string()]);
    }

    #[test]
    fn english_posting_handler_is_the_entry_point() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        // Английский вариант встроенного языка: обработчик проведения — `Posting`.
        conn.execute(
            "UPDATE functions SET name = 'pOsTiNg' WHERE name = 'ОбработкаПроведения'",
            [],
        )
        .unwrap();

        let mut warnings = Vec::new();
        let entry = resolve_entry_point(conn, DOC, &mut warnings).unwrap();
        assert_eq!(
            entry.as_deref(),
            Some(format!("{}::pOsTiNg", OBJ_MODULE).as_str()),
            "Posting — точка входа, как ОбработкаПроведения: {:?}",
            warnings
        );
    }

    /// Обработчик, записанный другим регистром, — та же точка входа (#234).
    #[test]
    fn posting_handler_in_any_case_is_the_entry_point() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        conn.execute(
            "UPDATE functions SET name = 'ОБРАБОТКАПРОВЕДЕНИЯ' WHERE name = 'ОбработкаПроведения'",
            [],
        )
        .unwrap();
        let mut warnings = Vec::new();
        let entry = resolve_entry_point(conn, DOC, &mut warnings).unwrap();
        let expected = format!("{OBJ_MODULE}::ОБРАБОТКАПРОВЕДЕНИЯ");
        assert_eq!(entry.as_deref(), Some(expected.as_str()), "{warnings:?}");
    }

    /// Записи и упоминания, записанные в коде другим регистром, — те же (#234).
    #[test]
    fn writes_and_mentions_ignore_case() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        let declared = declared(conn);
        let files = reach_set(conn);
        let reach: Vec<String> = files.iter().cloned().collect();
        let show = || {
            let writes = collect_writes(conn, &declared, WriteScope::Files(&files)).unwrap();
            let mut rows: Vec<_> = writes
                .rows
                .iter()
                .map(|w| (w.register.clone(), w.member.to_lowercase(), w.line))
                .collect();
            rows.sort();
            let mentions = build_mentions(conn, DOC, &reach, true, false, CAP_MENTIONS).unwrap();
            let mut registers: Vec<_> = mentions.registers.into_iter().collect();
            registers.sort();
            (rows, registers)
        };
        let before = show();
        assert!(!before.0.is_empty() && !before.1.is_empty(), "{before:?}");
        conn.execute_batch(
            "UPDATE calls SET callee = upper(callee);
             UPDATE metadata_code_usages SET object_ref =
                 substr(object_ref, 1, instr(object_ref, '.')) ||
                 upper(substr(object_ref, instr(object_ref, '.') + 1));",
        )
        .unwrap();
        assert_eq!(show(), before);
    }

    #[test]
    fn missing_posting_handler_goes_to_heuristic_with_hint() {
        let (_tmp, storage) = fixture();
        let conn = storage.conn();
        // Убираем обработчик проведения и добавляем процедуру с «Проведен» в
        // имени: точкой входа она стать не должна — только подсказкой, иначе
        // карта выглядит точной, описывая пару файлов.
        conn.execute(
            "DELETE FROM functions WHERE name = 'ОбработкаПроведения'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) \
             SELECT id, 'ПодготовитьПроведение', 20, 25 FROM files WHERE path = ?1",
            params![MGR_MODULE],
        )
        .unwrap();

        let mut warnings = Vec::new();
        let entry = resolve_entry_point(conn, DOC, &mut warnings).unwrap();
        assert!(
            entry.is_none(),
            "точки входа быть не должно — уходим в эвристику"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("ПодготовитьПроведение") && w.contains("не найден")),
            "ожидалась подсказка о похожей процедуре: {:?}",
            warnings
        );
    }
}
