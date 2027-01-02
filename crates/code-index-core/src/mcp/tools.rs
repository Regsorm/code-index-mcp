// Реализации MCP-инструментов (v0.5+): read-only, с проверкой статуса папки у демона.
//
// Multi-repo: каждая функция принимает `&RepoEntry` (конкретный репозиторий, выбранный
// через `resolve_repo` в mod.rs по параметру `repo`). Диагностические инструменты
// `get_stats` и `health` принимают весь `&CodeIndexServer`, чтобы собрать сводку
// по всем подключённым репо.
//
// Перед каждым data-tool функция спрашивает у демона статус `root_path` этого репо.
// Если папка не `Ready` — возвращается `ToolUnavailable` JSON, и реальный запрос
// к БД не выполняется.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::page::{self, PageInfo, Window};
use super::{CodeIndexServer, RepoEntry};
use crate::daemon_core::client;
use crate::daemon_core::ipc::{PathStatus, ToolUnavailable};
use crate::storage::models::{CallRecord, ClassRecord, FileRecord, FunctionRecord};

/// Soft-cap: число строк в одном `read_file` (по умолчанию).
pub(crate) const READ_FILE_SOFT_CAP_LINES: usize = 5_000;
/// Soft-cap: размер ответа `read_file` в байтах (по умолчанию).
pub(crate) const READ_FILE_SOFT_CAP_BYTES: usize = 500 * 1024;
const READ_FILE_WITHOUT_RANGE_CAP_BYTES: usize = 32 * 1024;
/// Hard-cap: абсолютный максимум для `read_file`, даже с line_start/line_end.
pub(crate) const READ_FILE_HARD_CAP_BYTES: usize = 2 * 1024 * 1024;
/// Hard-cap: суммарный размер ответа grep_text/grep_body.
pub(crate) const GREP_TOTAL_BYTES_CAP: usize = 1024 * 1024;
/// Default-limit grep_text если path_glob и language не заданы.
pub(crate) const GREP_TEXT_FULL_SCAN_DEFAULT_LIMIT: usize = 30;
/// Default-limit grep_code по числу совпадений, если `limit` не передан.
/// Занижен до 30 (раньше было 500 с фильтром): по статистике использования
/// модель сама задаёт limit ~20-40, а 500 раздувал ответ вдвое против нативного
/// Grep (head_limit 250). При обрезке в ответе выставляется `truncated=true`.
pub(crate) const GREP_CODE_DEFAULT_LIMIT: usize = 30;

/// Default-cap на размер графа вызовов (get_callers/get_callees) и списков
/// импортов (get_imports). «Горячая» утилита вызывается из десятков тысяч мест →
/// без капа ответ раздувается на мегабайты (упор в лимит MCP-результата). При
/// обрезке в ответ добавляется {truncated, total, limit}. Перекрывается limit=.
pub(crate) const CALL_GRAPH_DEFAULT_LIMIT: usize = 200;
pub(crate) const IMPORTS_DEFAULT_LIMIT: usize = 200;

/// Default-limit list_files по числу файлов, если `limit` не передан. При упоре
/// в потолок ответ помечается `truncated` и несёт общее число файлов (M-12):
/// раньше обрезка была молчаливой и 500 записей выглядели полным перечнем.
pub(crate) const LIST_FILES_DEFAULT_LIMIT: usize = 500;

// ── Подсказки на пустой результат ────────────────────────────────────────────
//
// По статистике прогона на УТ-11 (анализ сырых транскриптов): при пустом ответе
// без подсказки модель повторяет тот же неподходящий вызов ×3, не понимая, что
// инструмент не тот. Поле `hint` рядом с `result` направляет к правильному
// инструменту (поле добавляется ТОЛЬКО при пустом результате — на непустых
// форма ответа не меняется, JSON-потребители не ломаются).

/// search_function / search_class вернул 0 — куда идти дальше.
pub(crate) const HINT_SEARCH_EMPTY: &str =
    "0 совпадений: этих слов нет ни в имени, ни в docstring, ни в теле. \
Точное имя — find_symbol, regex по коду — grep_code, текст xml/md/yaml — grep_text.";
/// search_function вернул 0 на BSL-репо — дополнительно подсказываем search_terms
/// (термы есть только у BSL; по находке бенча 11.06 модель до него сама не доходит).
pub(crate) const HINT_SEARCH_EMPTY_BSL: &str =
    "0 совпадений: этих слов нет ни в имени, ни в docstring, ни в теле. \
Синоним объекта и комментарий к процедуре ищет search_terms: 1-3 слова, лучше основа слова. \
Точное имя — find_symbol, regex по коду — grep_code.";

/// Пусто при заданном `language` или `path_glob`: слово может быть в другом месте (#211).
pub(crate) const HINT_SEARCH_EMPTY_FILTERED: &str =
    "С этим language/path_glob совпадений нет. Снимите фильтр, чтобы проверить весь \
репозиторий: слово может быть на другом языке или в другой папке.";

/// Выбор hint'а пустого search_function по языку репо (search_terms есть только на BSL).
pub(crate) fn search_empty_hint(language: Option<&str>) -> &'static str {
    if language == Some("bsl") {
        HINT_SEARCH_EMPTY_BSL
    } else {
        HINT_SEARCH_EMPTY
    }
}
/// get_function / get_class по точному имени вернул 0.
pub(crate) const HINT_GET_EMPTY: &str = "0 символов с таким ТОЧНЫМ именем (регистр игнорируется). \
Для нечёткого поиска по словам — search_function('<слова>') / search_class('<слова>'); универсально (функции+классы+переменные+импорты) — find_symbol('<имя>').";

/// get_callers / get_callees вернул 0 рёбер.
pub(crate) const HINT_CALL_GRAPH_EMPTY: &str = "0 рёбер в графе вызовов. Имя должно быть ТОЧНЫМ \
(без скобок и имени модуля-владельца) — проверьте через get_function/find_symbol. \
Пусто также когда функцию реально никто не вызывает / она ничего не вызывает. \
ВАЖНО: 0 вызовов ≠ мёртвый код — функция может вызываться ДИНАМИЧЕСКИ \
(Выполнить/Вычислить со сборкой имени из строк, типовой паттерн диспетчеров) — \
проверьте grep_code по фрагменту имени: он найдёт и строковые литералы.";

/// get_callers / get_callees вернул 0 рёбер при заданном фильтре по пути.
///
/// Отдельно от [`HINT_CALL_GRAPH_EMPTY`]: там пустота объясняется именем или
/// отсутствием вызовов, а здесь её мог дать сам фильтр — и подсказка обязана
/// назвать именно его, иначе отправляет искать ошибку в имени (issue #22).
pub(crate) const HINT_CALL_GRAPH_EMPTY_WITH_GLOB: &str = "0 рёбер при заданном path_glob= — \
фильтр по пути файла-ИСТОЧНИКА вызова мог убрать все записи: снимите его или расширьте образец. \
Имя тоже проверьте — оно должно быть ТОЧНЫМ (без скобок и имени модуля-владельца): get_function/find_symbol.";

/// get_callers вернул декларативные привязки — записи с полем `kind`.
pub(crate) const HINT_DECLARATIVE_CALLERS: &str = "Часть записей — декларативные привязки \
(поле kind): вызова в коде у них нет, процедуру выполняет платформа по записи в описании \
объекта. Строка привязки — в файле из поля path. kind=callback_registration — место, где код \
передал имя процедуры платформе (ОписаниеОповещения, ПодключитьОбработчикОжидания).";

/// list_files вернул 0 файлов.
pub(crate) const HINT_LIST_FILES_EMPTY: &str = "0 файлов. pattern — glob от корня репо \
(например '**/*.bsl', '**/Documents/**'). Проверьте path_prefix=/language=; \
файлы без расширения не индексируются.";

/// get_imports(path=…): у файла нет import-конструкций.
pub(crate) const HINT_IMPORTS_FILE_EMPTY: &str = "0 импортов: в файле нет import-конструкций. \
Для BSL это норма — в языке нет импортов; зависимости кода — get_callers/get_callees/get_file_summary.";

/// get_imports(module=…): никто не импортирует модуль с таким именем.
pub(crate) const HINT_IMPORTS_MODULE_EMPTY: &str = "0 импортов. module — ИМЯ импортируемого \
модуля как в import-операторе ('os', 'serde_json'), НЕ путь к файлу. Импорты внутри \
конкретного файла — get_imports(path=…) или get_file_summary(path). Для BSL импортов \
нет в принципе — зависимости через get_callers/get_callees.";

/// get_function/get_class: совпадений больше порога MULTI_DEF_THRESHOLD — тела опущены
/// (иначе на горячем имени ответ раздувается телами всех совпадений до сотен K токенов).
pub(crate) const HINT_GET_MULTI: &str = "Совпадений больше порога — тела опущены, показаны локации \
(имя/путь/строки/сигнатура). Тело конкретного — get_function/get_class с path_glob к нужному файлу, \
либо read_file(line_start,line_end). Навигация без тел — find_symbol.";

/// Порог числа одноимённых определений, выше которого get_function/get_class
/// опускают тела и возвращают локации (защита от взрыва токенов на горячих именах).
pub(crate) const MULTI_DEF_THRESHOLD: usize = 5;
/// Максимум ЛОКАЦИЙ в ответе get_function/get_class(multi)/find_symbol. На
/// сверхгорячем имени (сотни одноимённых определений) даже локации без тел
/// раздувают ответ (352 шт ≈ 32K токенов). Показываем первые, число всего — в totals.
pub(crate) const LOCATION_CAP: usize = 50;
/// find_symbol вернул 0 по всем категориям.
///
/// Регистр не различает только 1С, у неё своя подсказка.
pub(crate) const HINT_FIND_SYMBOL_EMPTY: &str = "Символ не найден среди функций/классов/переменных/импортов (точное имя, регистр важен). \
Имя в другом регистре находят get_function/get_class, по словам ищут search_function/search_class, по коду — grep_code.";
/// Подсказка пустого ответа под отбором по пути. Без неё верное имя с неверной маской
/// читалось бы как «имени нет».
fn under_mask(storage: &crate::storage::Storage, hint: &str, path_glob: Option<&str>) -> String {
    let Some(mask) = path_glob else {
        return hint.to_string();
    };
    if matches!(storage.has_files_matching(Some(mask), None), Ok(false)) {
        return format!(
            "path_glob '{mask}' не подошёл ни к одному файлу индекса, поэтому само имя не \
             проверялось. Путь считается от корня индекса: проверьте маску через list_files \
             или уберите её."
        );
    }
    format!("{hint} Действует отбор path_glob '{mask}': без него может найтись.")
}

/// grep_code вернул 0 совпадений.
///
/// Пустых поисков подряд бывает много, и каждый ответ остаётся в контексте модели,
/// поэтому здесь одна фраза. Про фильтры и размер файлов говорится, только когда они
/// касаются этого запроса (#183).
pub(crate) const HINT_GREP_CODE_EMPTY: &str =
    "0 совпадений в коде. Тексты xml/md/yaml/json ищет grep_text.";
/// grep_body вернул 0 совпадений.
pub(crate) const HINT_GREP_BODY_EMPTY: &str = "0 совпадений в телах функций/классов. Код вне тел и комментарии ищет grep_code, тексты xml/md/yaml — grep_text.";
/// grep_text вернул 0 совпадений.
pub(crate) const HINT_GREP_TEXT_EMPTY: &str =
    "0 совпадений в text-файлах (md/yaml/json/toml и прочий текст). \
Для кода .bsl/.py/.rs и т.п. — grep_code(regex=…) или grep_body. Проверьте path_glob=/language=. \
▸ XML-дескрипторы объектов 1С (например, Catalogs/Имя.xml и Forms/Имя.xml) ищет grep_code. \
Разметку формы (Ext/Form.xml), Configuration.xml и другие текстовые XML ищет grep_text.";
/// search_text вернул 0 совпадений.
pub(crate) const HINT_SEARCH_TEXT_EMPTY: &str =
    "0 совпадений в text-файлах. Это нечёткий FTS-поиск по словам. \
Для regex по тексту — grep_text(regex=…); для кода — grep_code(regex=…)/grep_body.";

// ── BSL-варианты пустых hint'ов поиска процедур (бенч 11.06) ────────────────
// Код часто живёт в общем модуле БСП под другим именем. Совет про search_terms
// приклеен к КАЖДОМУ пустому ответу, чтобы оборвать серию слепых grep'ов.
pub(crate) const HINT_GREP_CODE_EMPTY_BSL: &str = "0 совпадений в коде. По смыслу ищет search_terms: 1-3 слова, лучше основа слова. Тексты xml/md/yaml/json — grep_text.";
pub(crate) const HINT_GREP_BODY_EMPTY_BSL: &str = "0 совпадений в телах функций/классов. По смыслу ищет search_terms: 1-3 слова, лучше основа слова. \
Код вне тел и комментарии — grep_code, тексты xml/md/yaml — grep_text.";
pub(crate) const HINT_FIND_SYMBOL_EMPTY_BSL: &str = "Символ не найден среди функций/классов/переменных/импортов (точное имя; у имён 1С регистр игнорируется, у других языков важен). \
По смыслу ищет search_terms: 1-3 слова, лучше основа слова. По коду — grep_code.";

/// Дополнение к пустому grep_body, когда искали составное имя.
const HINT_COMPOSITE_NAME: &str = " Составное имя (Объект.Поле) в коде и в тексте запроса бывает \
разорвано переносом: возьмите одно слово или regex Объект\\s*\\.\\s*Поле.";

/// Выбор hint'а пустого grep_code по языку репо.
pub(crate) fn grep_code_empty_hint(language: Option<&str>) -> &'static str {
    if language == Some("bsl") {
        HINT_GREP_CODE_EMPTY_BSL
    } else {
        HINT_GREP_CODE_EMPTY
    }
}
/// Дополнение к пустому grep_code и grep_text, когда в шаблоне перевод строки.
const HINT_GREP_LINE_BREAK: &str =
    " Шаблон сравнивается с каждой строкой отдельно, поэтому \\n в нём \
ничего не найдёт. Код на нескольких строках функции ищет grep_body.";

/// Ищет ли шаблон перевод строки: `\n` вне `[…]`.
fn wants_line_break(regex: &str) -> bool {
    let (mut chars, mut class) = (regex.chars(), false);
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.next() == Some('n') && !class => return true,
            '\n' if !class => return true,
            '[' => class = true,
            ']' => class = false,
            _ => {}
        }
    }
    false
}

/// Hint пустого построчного поиска: с пояснением, если шаблону нужны две строки.
fn empty_line_hint(mut hint: String, regex: &str) -> String {
    if wants_line_break(regex) {
        hint.push_str(HINT_GREP_LINE_BREAK);
    }
    hint
}

/// Выбор hint'а пустого grep_body по языку репо.
pub(crate) fn grep_body_empty_hint(language: Option<&str>) -> &'static str {
    if language == Some("bsl") {
        HINT_GREP_BODY_EMPTY_BSL
    } else {
        HINT_GREP_BODY_EMPTY
    }
}
/// Выбор hint'а пустого find_symbol по языку репо.
pub(crate) fn find_symbol_empty_hint(language: Option<&str>) -> &'static str {
    if language == Some("bsl") {
        HINT_FIND_SYMBOL_EMPTY_BSL
    } else {
        HINT_FIND_SYMBOL_EMPTY
    }
}

/// Сериализовать `ToolUnavailable` в JSON-строку.
pub fn format_unavailable(value: ToolUnavailable) -> String {
    match serde_json::to_string(&value) {
        Ok(s) => s,
        Err(e) => format!(
            "{{\"status\":\"error\",\"message\":\"Сериализация: {}\"}}",
            e
        ),
    }
}

/// Инструмент расширения вызван для репозитория другого языка: данных для него
/// нет и не появится, поэтому отвечаем ошибкой, а не «слой досчитывается» и не
/// отсутствием таблиц. Язык берём у процессора — по нему же надстройку собирал
/// демон; репозиторий без процессора не отклоняем.
pub(crate) fn language_mismatch_response(
    tool: &str,
    applicable: Option<&[&str]>,
    repo: &str,
    entry: &RepoEntry,
) -> Option<serde_json::Value> {
    let applicable = applicable?;
    let language = entry.processor.as_ref()?.name();
    if applicable.contains(&language) {
        return None;
    }
    Some(serde_json::json!({
        "error": format!(
            "{tool} работает только с репозиториями на языке {}, а язык репозитория '{repo}' — {language}",
            applicable.join(", ")
        ),
    }))
}

/// Тяжёлый слой надстройки репо ещё строится? Тогда extension-tools отдают
/// структурированное «слой в работе» вместо неполных метаданных/термов/графа.
///
/// Нужен из-за прогрессивной готовности: демон объявляет папку `Ready` сразу
/// после базовой индексации, пока надстройка досчитывается минутами. Флаг
/// `extras_build_complete` лежит в самой базе репо; отсутствие ключа — «слой
/// завершён» (база прежней версии или репозиторий без надстройки).
pub async fn extras_building_response(
    storage: &std::sync::Arc<crate::storage::StoragePool>,
) -> Option<serde_json::Value> {
    let state = storage
        .read_state(|s| s.extras_build_complete_state())
        .await
        .ok()?;
    let building = match state {
        Ok(Some(false)) => true,
        Ok(_) => false,
        Err(e) => {
            // Не знаем состояние слоя — считаем, что он ещё строится: отдать
            // неполные метаданные хуже, чем попросить повторить вызов.
            tracing::warn!("отметка завершённости надстройки не прочитана: {}", e);
            true
        }
    };
    if !building {
        return None;
    }
    Some(serde_json::json!({
        "status": "indexing",
        "layer": "extras",
        "message": "Досчитывается слой надстройки (метаданные/термы/граф). \
            Инструменты ядра (search_function, get_function, grep_code и др.) \
            уже доступны; этот инструмент заработает после завершения слоя — \
            повторите вызов через минуту или проверьте health.",
    }))
}

// ── Ожидание двух ступеней готовности папки ──────────────────────────────────
//
// Текстовым инструментам хватает зафиксированного ядра (`ReindexingExtras`),
// инструментам графа и расширений нужна полная готовность (`Ready`). Serve ждёт
// нужной ступени до `[mcp].batch_wait_ms`, опрашивая статус демона. Первичную
// индексацию не ждём.
//
// `check_path_status` вызывается ДО взятия соединения из пула, поэтому ожидание
// соединение не держит.

/// Предел ожидания окончания пачки изменений в миллисекундах, выставляется при
/// старте serve из `[mcp].batch_wait_ms`. 0 — ожидание выключено. До
/// инициализации действует дефолт.
static BATCH_WAIT_MS: AtomicU64 = AtomicU64::new(5000);

/// Шаг опроса статуса демона при ожидании пачки, мс.
const BATCH_WAIT_POLL_MS: u64 = 25;

/// Выставить предел ожидания (serve-init по `[mcp].batch_wait_ms`).
/// 0 — ожидание выключено: один запрос статуса, как раньше.
pub fn set_batch_wait_ms(ms: u64) {
    BATCH_WAIT_MS.store(ms, Ordering::Relaxed);
    if ms == 0 {
        tracing::info!("serve не ждёт окончания пачки изменений (batch_wait_ms = 0)");
    } else {
        tracing::info!("serve ждёт окончания пачки изменений до {} мс", ms);
    }
}

/// Текущий предел ожидания в миллисекундах (0 — выключено).
fn batch_wait_ms() -> u64 {
    BATCH_WAIT_MS.load(Ordering::Relaxed)
}

/// Ждать ли полной готовности: пачка или надстройка ещё работают, а предел не вышел.
fn should_wait_for_batch(status: &PathStatus, waited: Duration, limit: Duration) -> bool {
    matches!(
        status,
        PathStatus::ReindexingBatch | PathStatus::ReindexingExtras
    ) && waited < limit
}

fn should_wait_for_text(status: &PathStatus, waited: Duration, limit: Duration) -> bool {
    *status == PathStatus::ReindexingBatch && waited < limit
}

/// `Text` — хватает зафиксированного ядра; `Full` — нужна и надстройка. По умолчанию `Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadyStage {
    Text,
    #[default]
    Full,
}

fn stage_admits(status: &PathStatus, stage: ReadyStage) -> bool {
    matches!(status, PathStatus::Ready)
        || (*status == PathStatus::ReindexingExtras && stage == ReadyStage::Text)
}

/// Проверить у демона статус папки репо для нужной ступени. `None` — можно продолжать.
/// `Some(json)` — нужно отдать клиенту этот ToolUnavailable-ответ вместо данных.
///
/// Нужную ступень ждём до `[mcp].batch_wait_ms`, опрашивая
/// статус с шагом `BATCH_WAIT_POLL_MS`. Предел 0 → ровно один запрос.
pub async fn check_path_status_for(entry: &RepoEntry, stage: ReadyStage) -> Option<String> {
    let root = entry.local_root();
    let limit = Duration::from_millis(batch_wait_ms());
    let started = Instant::now();
    let mut resp = client::path_status_async(root).await;
    loop {
        let keep_waiting = match &resp {
            Ok(attempt) => match stage {
                ReadyStage::Full => {
                    should_wait_for_batch(&attempt.status, started.elapsed(), limit)
                }
                ReadyStage::Text => should_wait_for_text(&attempt.status, started.elapsed(), limit),
            },
            Err(_) => false,
        };
        if !keep_waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(BATCH_WAIT_POLL_MS)).await;
        resp = client::path_status_async(root).await;
    }
    match resp {
        Ok(resp) if stage_admits(&resp.status, stage) => None,
        Ok(resp) => match resp.status {
            PathStatus::Ready => None,
            PathStatus::ReindexingExtras => Some(format_unavailable(ToolUnavailable::Indexing {
                progress: resp.progress.unwrap_or_default(),
                message: "Досчитываются граф вызовов и метаданные после правки — повторите запрос"
                    .into(),
            })),
            PathStatus::InitialIndexing | PathStatus::ReindexingBatch => {
                Some(format_unavailable(ToolUnavailable::Indexing {
                    progress: resp.progress.unwrap_or_default(),
                    message: match resp.status {
                        PathStatus::InitialIndexing => "Первичная индексация в процессе".into(),
                        _ => "Применяется батч изменений".into(),
                    },
                }))
            }
            PathStatus::NotStarted => Some(format_unavailable(ToolUnavailable::NotStarted {
                message: not_started_message(root, resp.error.is_none()),
            })),
            PathStatus::Error => Some(format_unavailable(ToolUnavailable::Error {
                message: resp
                    .error
                    .unwrap_or_else(|| "Неизвестная ошибка индексации".into()),
            })),
        },
        Err(e) => Some(format_unavailable(client::path_status_unavailable(&e))),
    }
}

/// Отказ `not_started`. Папка из `daemon.toml`, до которой обход ещё не дошёл, и
/// папка, которой там нет, — разные случаи: в первом надо подождать, во втором
/// править конфигурацию. Причину демон присылает только для второго.
fn not_started_message(root: &std::path::Path, tracked: bool) -> String {
    if tracked {
        format!(
            "Путь {} есть в конфигурации демона и ждёт очереди на обход: после запуска демон \
             проверяет папки по нескольку за раз. Менять daemon.toml не нужно, повторите запрос \
             позже. Ход обхода показывает health.",
            root.display()
        )
    } else {
        format!(
            "Путь {} не отслеживается демоном. Добавьте его в daemon.toml и вызовите 'code-index daemon reload'.",
            root.display()
        )
    }
}

/// Проверка полной готовности (ступень по умолчанию): ждёт и пачку, и надстройку.
pub async fn check_path_status(entry: &RepoEntry) -> Option<String> {
    check_path_status_for(entry, ReadyStage::default()).await
}

/// Проверка ступени «текст»: хватает зафиксированного ядра, надстройку не ждёт.
pub async fn check_path_status_text(entry: &RepoEntry) -> Option<String> {
    check_path_status_for(entry, ReadyStage::Text).await
}

/// Макрос-хелпер: если папка не Ready — вернуть unavailable JSON немедленно.
macro_rules! bail_if_not_ready {
    ($entry:expr) => {{
        if let Some(json) = crate::mcp::tools::check_path_status($entry).await {
            return json;
        }
    }};
}

/// Папка уже `Ready`, но граф вызовов ещё строит надстройка: пустой ответ читался бы
/// как «никто не вызывает» (#179). У языка без своей надстройки отметку возвращает демон.
macro_rules! bail_if_extras_building {
    ($entry:expr) => {{
        if let Some(value) = extras_building_response($entry.storage_pool()).await {
            return value.to_string();
        }
    }};
}

/// Только для инструментов, читающих данные ядра; новый инструмент ставит `bail_if_not_ready!`.
macro_rules! bail_if_text_not_ready {
    ($entry:expr) => {{
        if let Some(json) = crate::mcp::tools::check_path_status_text($entry).await {
            return json;
        }
    }};
}

/// Макрос-хелпер: полнотекст ещё собирается (отложенная сборка демона) —
/// `search_*` закрыты, остальные инструменты работают. `$storage` — уже взятое
/// соединение из пула, чтобы не проверять флаг лишним checkout'ом.
macro_rules! bail_if_fts_building {
    ($storage:expr) => {{
        if $storage.fts_build_pending() {
            return serde_json::json!({
                "status": "indexing",
                "layer": "fts",
                "message": "Полнотекстовый поиск ещё собирается после первичной индексации. \
                    Остальные инструменты (get_*, grep_*, read_file, list_files) уже работают; \
                    повторите вызов через минуту или проверьте health.",
            })
            .to_string();
        }
    }};
}

/// Макрос-хелпер: взять read-only соединение из пула репо. При ошибке открытия
/// (битый/недоступный файл индекса) — немедленно вернуть error-JSON. Заменяет
/// прежний `entry.local_storage().lock().await` (один мьютекс → пул соединений).
macro_rules! acquire_storage {
    ($entry:expr) => {
        acquire_storage!(@result $entry.storage_pool().get().await)
    };
    ($entry:expr, $path_glob:expr) => {
        acquire_storage!(@result acquire_scan_storage($entry, $path_glob).await)
    };
    (@result $result:expr) => {
        match $result {
            Ok(s) => s,
            Err(e) => return error_json(format_args!("storage pool: {e}")),
        }
    };
}

async fn acquire_scan_storage(
    entry: &RepoEntry,
    path_glob: Option<&str>,
) -> anyhow::Result<crate::storage::PooledStorage> {
    let pool = entry.storage_pool();
    // Точный путь не требует обхода группы файлов. Лимит строк и фильтр языка
    // сами по себе не ограничивают объём сканирования при редком совпадении.
    if !pool.reserves_connection_for_short_reads()
        || path_glob
            .is_some_and(|path| !path.trim().is_empty() && !path.contains(['*', '?', '[', '{']))
    {
        pool.get().await
    } else {
        pool.get_heavy().await
    }
}

/// Конкуррентное исполнение mass-mode (`names[]`/`full_names[]`): на каждый
/// элемент — checkout соединения из пула + `spawn_blocking` (rusqlite синхронный,
/// блокировать общий async-runtime нельзя). Параллелизм естественно ограничен
/// семафором пула (`max_size`). Порядок результатов = порядок `items`: задачи
/// запускаются конкуррентно, а handles собираются последовательно.
pub async fn mass_map<T, R, F>(
    pool: &std::sync::Arc<crate::storage::StoragePool>,
    items: Vec<T>,
    f: F,
) -> Vec<Result<R, String>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(&crate::storage::Storage, T) -> R + Send + Sync + 'static,
{
    let f = std::sync::Arc::new(f);
    let handles: Vec<_> = items
        .into_iter()
        .map(|it| {
            let pool = pool.clone();
            let f = f.clone();
            tokio::spawn(async move {
                let storage = pool
                    .get()
                    .await
                    .map_err(|e| format!("storage pool: {}", e))?;
                tokio::task::spawn_blocking(move || f(&storage, it))
                    .await
                    .map_err(|e| format!("task join: {}", e))
            })
        })
        .collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(match h.await {
            Ok(r) => r,
            Err(e) => Err(format!("task join: {}", e)),
        });
    }
    out
}

/// Ответ об ошибке. Собирает его serde: в тексте причины бывают кавычки и
/// переводы строк, и подстановка в готовую строку дала бы неверный JSON.
fn error_json(message: impl std::fmt::Display) -> String {
    serde_json::json!({ "error": message.to_string() }).to_string()
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    // Второй (помимо `wrap_with_meta_extra`) путь сериализации модель-facing
    // ответов: stat_file/get_stats/health/local_stats отдают плоский JSON без
    // `{result, _meta}`-обёртки. Срезаем те же внутренние техполя, чтобы охват
    // класса A был исчерпывающим (stat_file несёт content_hash/indexed_at).
    let mut v = match serde_json::to_value(value) {
        Ok(v) => v,
        Err(e) => return error_json(format_args!("Сериализация: {e}")),
    };
    strip_plumbing_recursive(&mut v);
    serde_json::to_string(&v).unwrap_or_else(|e| error_json(format_args!("Сериализация: {e}")))
}

// ── Event-based invalidation helpers (Phase 2) ──────────────────────────────

/// Завернуть результат tool'а в `{result, _meta: {dependent_files: [...]}}`.
///
/// Целевой потребитель — `mcp-cache-ci`: при cache-fill он парсит payload и
/// регистрирует связи `cache_key → file_path` в `reverse_index`. По
/// последующему `POST /invalidate {file_paths: [...]}` от daemon после
/// `transaction.commit()` SQLite (этап 3) cache-ci мгновенно сносит ровно те
/// entries, что зависят от изменённых файлов — не задевая соседних.
///
/// `dependent_files` пустой → entry попадёт в кэш без file-зависимостей и будет
/// чиститься только по TTL (как раньше). Это нормально для tools без явной
/// привязки к файлам (часть BSL-инструментов).
///
/// Дубликаты в `dependent_files` дедуплицируются (HashSet → Vec, без гарантии
/// порядка — cache-ci порядок не использует).
///
/// Дополнительно в `_meta` кладётся `file_mtimes: {<rel_path>: <i64>}` — индексный
/// mtime (unix-секунды) каждого зависимого файла. Это вход для write-triggered
/// ленивой ревалидации в `mcp-cache-ci`: прокси сверяет его с observed-mtime из
/// `mark-dirty` и кладёт ответ в кэш только когда индекс реально догнал диск
/// (`index_mtime >= observed_mtime`). См. карточку #1471. Файлы, для которых mtime
/// в индексе отсутствует, просто не попадают в карту (cache-ci трактует это как
/// «не могу сверить» → продолжает форвардить, пока путь dirty).
pub(crate) fn wrap_with_meta<T: serde::Serialize>(
    storage: &crate::storage::Storage,
    result: &T,
    dependent_files: Vec<String>,
) -> String {
    wrap_with_meta_hint(storage, result, dependent_files, None)
}

/// Как [`wrap_with_meta`], но с опциональной подсказкой `hint` на верхнем уровне.
/// Используется, когда результат ПУСТ: модель часто повторяет тот же неподходящий
/// вызов ×3. На непустом результате `hint=None` — форма ответа не меняется.
pub(crate) fn wrap_with_meta_hint<T: serde::Serialize>(
    storage: &crate::storage::Storage,
    result: &T,
    dependent_files: Vec<String>,
    hint: Option<&str>,
) -> String {
    let extra = hint.map(|h| serde_json::json!({ "hint": h }));
    wrap_with_meta_extra(storage, result, dependent_files, extra)
}

/// Базовая обёртка `{result, _meta, <extra…>}`. `extra` (если задан — объект)
/// подмешивает свои ключи на верхний уровень рядом с `result`/`_meta`.
/// Используется для `hint` (пустой результат) и для `{truncated,total,limit}`
/// (cap на крупных списках — get_callers/get_callees/get_imports).
pub(crate) fn wrap_with_meta_extra<T: serde::Serialize>(
    storage: &crate::storage::Storage,
    result: &T,
    dependent_files: Vec<String>,
    extra: Option<serde_json::Value>,
) -> String {
    use std::collections::HashSet;
    let deps: Vec<String> = dependent_files
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut file_mtimes = serde_json::Map::with_capacity(deps.len());
    for p in &deps {
        if let Some(m) = storage.mtime_for_path(p) {
            file_mtimes.insert(p.clone(), serde_json::json!(m));
        }
    }
    let mut result_value = match serde_json::to_value(result) {
        Ok(v) => v,
        Err(e) => return error_json(format_args!("Сериализация result: {e}")),
    };
    // Срез внутренних техполей (класс A: id/хэши/таймстемпы) ДО пристёгивания
    // `_meta`. Бесполезны модели в любом core-инструменте, амплифицируются
    // cache_read'ом каждый ход. `_meta` собирается отдельно ниже — не задет.
    strip_plumbing_recursive(&mut result_value);
    let mut wrapped = serde_json::json!({
        "result": result_value,
        "_meta": { "dependent_files": deps, "file_mtimes": file_mtimes },
    });
    if let (Some(serde_json::Value::Object(m)), Some(obj)) = (extra, wrapped.as_object_mut()) {
        for (k, v) in m {
            obj.insert(k, v);
        }
    }
    serde_json::to_string(&wrapped)
        .unwrap_or_else(|e| error_json(format_args!("Сериализация wrap: {e}")))
}

/// Рекурсивно удалить внутренние «плумбинг»-поля из сериализованного результата
/// ДО пристёгивания `_meta`. Эти 6 ключей (внутренние id, хэши узла/контента/AST,
/// таймстемп индексации) бесполезны модели в любом core-инструменте и
/// амплифицируются cache_read'ом каждый ход. Обходит и объекты, и массивы —
/// верхний уровень многих tool'ов это `Vec<Record>` (get_function/get_class/
/// get_callers сериализуются в JSON-массив, а не объект). `mtime`/`file_size`
/// НЕ трогаем намеренно — их смысл несёт stat_file.
fn strip_plumbing_recursive(v: &mut serde_json::Value) {
    const PLUMBING_KEYS: [&str; 4] = ["id", "file_id", "node_hash", "content_hash"];
    match v {
        serde_json::Value::Object(map) => {
            for k in PLUMBING_KEYS {
                map.remove(k);
            }
            for child in map.values_mut() {
                strip_plumbing_recursive(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                strip_plumbing_recursive(item);
            }
        }
        _ => {}
    }
}

/// Собрать `dependent_files` из vec'а записей через extractor file_id.
/// Применяется к Vec<FunctionRecord>, Vec<ClassRecord>, Vec<CallRecord> и т.п.
/// Дубликаты не нужно дедуплицировать здесь — `wrap_with_meta` сам сделает.
pub(crate) fn collect_paths_via<R>(
    storage: &crate::storage::Storage,
    records: &[R],
    extract: impl Fn(&R) -> i64,
) -> Vec<String> {
    records
        .iter()
        .map(|r| lookup_path(storage, extract(r)))
        .filter(|p| !p.is_empty())
        .collect()
}

// ── Phase 1 helpers ─────────────────────────────────────────────────────────

/// Скомпилировать образец пути в набор сопоставителей через `globset`.
/// Применяется к результатам после SQL-выборки в search_*/get_*.
///
/// Образец сначала раскрывается тем же способом, что и для SQL-пушдауна
/// (`storage::expand_glob_variants`: brace-альтернативы `{a,b}` и сегменты
/// `**/`), и только потом каждый вариант нормализуется под семантику `*`.
/// Без раскрытия `**/` пост-фильтр терял файлы в корне репозитория так же,
/// как их терял SQL-фильтр (находка M-6).
pub(crate) fn build_path_matcher(glob: &str) -> Result<globset::GlobSet, String> {
    let mut builder = globset::GlobSetBuilder::new();
    for variant in crate::storage::expand_glob_variants(glob) {
        let normalized = crate::storage::normalize_glob(&variant);
        let compiled = globset::Glob::new(&normalized)
            .map_err(|e| format!("невалидный glob '{}': {}", glob, e))?;
        builder.add(compiled);
    }
    builder
        .build()
        .map_err(|e| format!("невалидный glob '{}': {}", glob, e))
}

/// Спросить у процессора языка декларативные привязки процедуры — вызовы,
/// которых нет в графе вызовов кода (обработчик события формы и т.п.).
/// Для репо без процессора (remote, неизвестный язык) — пусто.
pub(crate) fn declarative_callers_of(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    function_name: &str,
) -> Vec<serde_json::Value> {
    let Some(p) = entry.processor.as_ref() else {
        return Vec::new();
    };
    let mut found = p.declarative_callers(storage, function_name);
    found.extend(p.registered_callers(storage, function_name));
    found
}

/// Имя процедуры передано платформе в коде (#251): запись `get_callers`, а не ребро.
fn is_registered_in_code(binding: &serde_json::Value) -> bool {
    binding["kind"] == "callback_registration"
}

/// Декларативные привязки как записи графа вызовов — для инструментов, которые
/// ходят по рёбрам (`get_call_tree`), а не отдают готовые записи (`get_callers`).
/// `path` задан — привязки только этого определения, иначе всех одноимённых.
///
/// Источник ребра берётся по `path` из самой привязки: в `CallRecord` путь
/// хранится идентификатором файла. Файла в индексе нет — ребро остаётся без
/// источника, но привязку не выбрасываем: она и есть ответ.
pub(crate) fn declarative_call_records(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    function_name: &str,
    path: Option<&str>,
) -> Vec<CallRecord> {
    let Some(p) = entry.processor.as_ref() else {
        return Vec::new();
    };
    let bindings = match path {
        Some(path) => p.bindings_of_definition(storage, function_name, path),
        None => p.declarative_callers(storage, function_name),
    };
    bindings
        .into_iter()
        .filter_map(|v| {
            let caller = v.get("caller")?.as_str()?.to_string();
            let file_id = v
                .get("path")
                .and_then(|p| p.as_str())
                .and_then(|p| storage.get_file_id_by_path(p).ok().flatten())
                .unwrap_or(0);
            Some(CallRecord {
                id: None,
                file_id,
                caller,
                callee: function_name.to_string(),
                line: 0,
            })
        })
        .collect()
}

/// Вызовы с квалификатором от процессора репо (1С). Для репо без процессора — пусто.
pub(crate) fn qualified_callers_of(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    function_name: &str,
) -> Vec<CallRecord> {
    match entry.processor.as_ref() {
        Some(p) => p.qualified_callers(storage, function_name),
        None => Vec::new(),
    }
}

/// Все вызовы процедуры `caller` из файла `caller_path` с адресом определения
/// (`ОбработкаОбъект.Метод`), который знает граф вызовов языка процессора.
/// Для репо без процессора — пусто.
pub(crate) fn bound_callees_of(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    caller_path: &str,
    caller: &str,
) -> crate::storage::BoundCallees {
    match entry.processor.as_ref() {
        Some(p) => p.bound_callees(storage, caller_path, caller),
        None => Default::default(),
    }
}

/// Подсказка для поисковых инструментов: найдено одно-два вхождения имени, и
/// это выглядит как «процедура нигде не используется», хотя у неё есть
/// декларативная привязка вне кода. Возвращает `None`, если `candidate` — не
/// голое имя (регулярное выражение со спецсимволами) или привязок нет.
pub(crate) fn declarative_binding_hint(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    candidate: &str,
) -> Option<String> {
    if entry.processor.is_none() || !is_plain_identifier(candidate) {
        return None;
    }
    let found = declarative_callers_of(entry, storage, candidate);
    let first = found.first()?;
    // Имя неоднозначно — расширение само назвало следующий шаг (обработчики
    // конкретной формы), повторять его своими словами незачем.
    if let Some(next) = first.get("hint").and_then(|v| v.as_str()) {
        return Some(format!(
            "У «{}» есть привязка вне кода, вызова в коде нет. {}",
            candidate, next
        ));
    }
    if found.iter().all(is_registered_in_code) {
        return Some(format!(
            "Имя «{candidate}» код передаёт платформе строкой (ОписаниеОповещения, \
             ПодключитьОбработчикОжидания), и вызывает процедуру она. Где — \
             get_callers(function_name='{candidate}')."
        ));
    }
    Some(format!(
        "У «{}» есть привязка вне кода: процедуру выполняет платформа по записи в описании \
         объекта, вызова в коде нет. Кто и по какому событию — \
         get_callers(function_name='{}').",
        candidate, candidate
    ))
}

/// Порог «мало совпадений» для подсказки о декларативных привязках. Одно-два
/// вхождения имени — типичная картина обработчика: только объявление в модуле.
/// На массовой выдаче подсказка не нужна и стоила бы лишнего запроса.
pub(crate) const DECLARATIVE_HINT_MAX_HITS: usize = 3;

/// Голое имя без спецсимволов регулярного выражения: буква/подчёркивание в
/// начале, дальше буквы, цифры и подчёркивания. Кириллица считается буквой.
fn is_plain_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// Lookup пути по file_id через storage. Любая ошибка/отсутствие → пустая строка
/// (она не пройдёт ни один matcher, так что результат честно отбросится).
/// Storage уже заблокирован вызывающей стороной (передаётся через `&MutexGuard`).
pub(crate) fn lookup_path(storage: &crate::storage::Storage, file_id: i64) -> String {
    storage
        .get_path_by_file_id(file_id)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Добавка к пустому ответу: смещение подтверждается и тогда, когда строк нет.
fn with_page(page: Option<page::PageInfo>, extra: serde_json::Value) -> Option<serde_json::Value> {
    match page {
        Some(page) => page.put_extra(Some(extra)),
        None => Some(extra),
    }
}

/// Оставить записи на языке `language`. Не осталось ничего только из-за языка —
/// вернуть подсказку с файлами, где это имя есть.
fn retain_language<T>(
    storage: &crate::storage::Storage,
    records: &mut Vec<T>,
    language: Option<&str>,
    file_id: impl Fn(&T) -> i64,
) -> Option<String> {
    let language = language.filter(|l| !l.is_empty())?;
    let mut other = Vec::new();
    records.retain(|record| {
        let id = file_id(record);
        let found = storage.get_language_by_file_id(id).ok().flatten();
        let keep = found.as_deref() == Some(language);
        if !keep && other.len() < 5 {
            other.push(format!(
                "{} ({})",
                lookup_path(storage, id),
                found.unwrap_or_default()
            ));
        }
        keep
    });
    (records.is_empty() && !other.is_empty()).then(|| {
        format!(
            "Определений на языке '{language}' нет. Это имя есть на другом языке: {}. \
             Снимите language= или укажите нужный язык.",
            other.join(", ")
        )
    })
}

pub(crate) fn matches_with(matcher: &globset::GlobSet, path: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    if path.is_empty() {
        return false;
    }
    matcher.is_match(path.nfc().collect::<String>())
}

/// Добавка к ПУСТОМУ ответу поиска (M-8).
///
/// `path_glob` в `search_*` фильтрует уже отобранные по релевантности записи:
/// из индекса берётся `sql_limit` штук, и только потом применяется путь. Если
/// предвыборка упёрлась в свой потолок, а после фильтрации не осталось ничего —
/// «пусто» НЕ означает «совпадений нет»: подходящее могло стоять ниже в
/// ранжировании. Без этой пометки такой ответ неотличим от честного нуля.
///
/// Когда потолок не достигнут (или сужения по пути не было) — обычная подсказка.
fn empty_search_extra(
    base_hint: &str,
    has_glob: bool,
    prefetched: usize,
    sql_limit: usize,
) -> serde_json::Value {
    if has_glob && prefetched >= sql_limit {
        serde_json::json!({
            "hint": format!(
                "{} ▸ ВАЖНО: сужение по path_glob применялось к первым {} записям, \
                 отобранным по релевантности, и все они отсеялись по пути — \
                 совпадения могут быть ниже в ранжировании. Уточните query, \
                 поднимите limit либо возьмите grep_code/grep_text с тем же \
                 path_glob: они фильтруют путь в самом запросе, а не после выборки.",
                base_hint, sql_limit
            ),
            "prefilter_exhausted": true,
            "prefetched": prefetched,
        })
    } else {
        serde_json::json!({ "hint": base_hint })
    }
}

/// Добавка к НЕПУСТОМУ ответу поиска, когда сужение по пути применялось к
/// исчерпанной предвыборке (M-11).
///
/// [`empty_search_extra`] помечает только пустую выдачу. Но неполнота ничем не
/// отличается от полноты и когда что-то нашлось: в ответе может оказаться
/// горстка записей из многих сотен, потому что путь фильтровался ПОСЛЕ выборки
/// первых `sql_limit` штук по релевантности. Такой ответ выглядит как полный —
/// на нём строят вывод «в этом каталоге всего N таких функций», который неверен.
///
/// Признак кладётся рядом с `result`, а НЕ в `_meta`: служебное поле снимается
/// с ответа перед отдачей клиенту (`strip_meta` в `CodeIndexServer::finish`),
/// и всё, что туда положено, до модели не доходит.
fn prefilter_exhausted_extra(
    prefetched: usize,
    sql_limit: usize,
    shown: usize,
) -> serde_json::Value {
    serde_json::json!({
        "prefilter_exhausted": true,
        "prefetched": prefetched,
        "shown": shown,
        "hint": format!(
            "ВНИМАНИЕ: показано {} записей, но это НЕ весь результат. Сужение по path_glob \
             применялось к первым {} записям, отобранным по релевантности, и предвыборка \
             упёрлась в свой потолок — подходящие совпадения могут быть ниже в ранжировании. \
             Поднимите limit либо возьмите grep_code/grep_text с тем же path_glob: они \
             фильтруют путь в самом запросе, а не после выборки.",
            shown, sql_limit
        ),
    })
}

/// Выбор добавки к ответу поиска с сужением по пути: пусто → подсказка M-8,
/// непусто на исчерпанной предвыборке → признак неполноты M-11, иначе ничего.
fn search_extra(
    storage: &crate::storage::Storage,
    base_hint: &str,
    has_glob: bool,
    prefetched: usize,
    sql_limit: usize,
    shown: usize,
) -> Option<serde_json::Value> {
    if shown == 0 {
        if prefetched == 0 && index_empty(storage) == Some(true) {
            return Some(serde_json::json!({ "hint": HINT_EMPTY_INDEX }));
        }
        return Some(empty_search_extra(
            base_hint, has_glob, prefetched, sql_limit,
        ));
    }
    if has_glob && prefetched >= sql_limit {
        return Some(prefilter_exhausted_extra(prefetched, sql_limit, shown));
    }
    None
}

/// Отметить, что совпадений больше `limit`.
fn with_truncated(
    extra: Option<serde_json::Value>,
    truncated: bool,
    limit: usize,
) -> Option<serde_json::Value> {
    if !truncated {
        return extra;
    }
    let mut extra = extra.unwrap_or_else(|| serde_json::json!({}));
    extra["truncated"] = serde_json::json!(true);
    extra["limit"] = serde_json::json!(limit);
    Some(extra)
}

/// Имя операции C++ так, как оно записано в этом индексе. С версии данных 27 лишних
/// пробелов в нём нет, и `operator <<` ищется как `operator<<` (#221). В индексе прежней
/// версии имя могло остаться с пробелом: если оно там есть, запрос не меняется.
fn indexed_symbol(storage: &crate::storage::Storage, name: String) -> String {
    match crate::parser::c::canonical_operator(&name) {
        Some(canonical)
            if canonical != name && !storage.symbol_known(&name, None).unwrap_or(false) =>
        {
            canonical
        }
        _ => match renamed_symbol(&name) {
            Some(now)
                if !storage.full_name_known(&name).unwrap_or(false)
                    && storage.full_name_known(&now).unwrap_or(false) =>
            {
                now
            }
            _ => name,
        },
    }
}

/// Нынешнее имя символа, который прежние версии данных называли иначе:
/// - до 29 метод из `class << self` в Ruby — `self#метод`;
/// - до 30 метод обобщённого типа Go — `Set[K].Len`, теперь `Set.Len`.
fn renamed_symbol(name: &str) -> Option<String> {
    if let Some(method) = name.strip_prefix("self#") {
        return Some(method.to_string());
    }
    let (owner, method) = name.rsplit_once("].")?;
    let (owner, _) = owner.split_once('[')?;
    Some(format!("{owner}.{method}"))
}

// ── Реализации инструментов ─────────────────────────────────────────────────

/// Обрезка docstring для компактных выдач (карта файла, поисковые hit'ы):
/// схлопывание пробелов + ограничение DOC_CAP символов. Тело символа не входит.
pub(crate) fn truncate_doc(d: &Option<String>) -> Option<String> {
    const DOC_CAP: usize = 200;
    d.as_ref().map(|raw| {
        let one = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > DOC_CAP {
            let cut: String = one.chars().take(DOC_CAP).collect();
            format!("{cut}…")
        } else {
            one
        }
    })
}

/// Облегчённая проекция функции для ПОИСКОВОЙ выдачи (search_function): без тела
/// (body), docstring обрезан, добавлен file_path. Тело конкретной функции агент
/// берёт точечным get_function(name)/read_file. Без этого search_function отдавал
/// до 20 полных тел = 20-45K символов на запрос и раздувал контекст (УТ-11).
fn function_search_hit(fr: &FunctionRecord, path: &str) -> serde_json::Value {
    serde_json::json!({
        "name": fr.name,
        "qualified_name": fr.qualified_name,
        "file_path": path,
        "line_start": fr.line_start,
        "line_end": fr.line_end,
        "args": fr.args,
        "return_type": fr.return_type,
        "docstring": truncate_doc(&fr.docstring),
        "override_type": fr.override_type,
        "override_target": fr.override_target,
    })
}

/// Облегчённая проекция класса/структуры для ПОИСКОВОЙ выдачи (search_class):
/// без тела, docstring обрезан, добавлен file_path.
fn class_search_hit(cr: &ClassRecord, path: &str) -> serde_json::Value {
    serde_json::json!({
        "name": cr.name,
        "file_path": path,
        "line_start": cr.line_start,
        "line_end": cr.line_end,
        "bases": cr.bases,
        "docstring": truncate_doc(&cr.docstring),
    })
}

pub async fn search_function(
    entry: &RepoEntry,
    query: String,
    window: impl Into<Window>,
    language: Option<String>,
    path_glob: Option<String>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    // Запрос из слов остаётся как есть: `operator + docs` — не имя операции.
    let query = match crate::parser::c::canonical_operator(&query) {
        Some(name) if storage.symbol_known(&name, None).unwrap_or(false) => name,
        _ => query,
    };
    bail_if_fts_building!(storage);
    let Window { limit, offset } = window.into();
    let want = limit.unwrap_or(20);
    // Если path_glob задан — берём с запасом (5×, до 500), потом фильтруем по пути,
    // потом обрезаем до want. Это компромисс между точностью и нагрузкой.
    // Без сужения — на строку больше: по ней видно, что показано не всё (#211).
    let sql_limit = if path_glob.is_some() {
        (want.saturating_mul(5)).min(500)
    } else {
        want.saturating_add(1)
    };
    let matcher = match path_glob.as_deref().map(build_path_matcher).transpose() {
        Ok(m) => m,
        Err(e) => return error_json(format_args!("path_glob: {e}")),
    };
    let in_path = path_glob
        .as_deref()
        .zip(matcher.as_ref())
        .map(|(glob, m)| (glob, move |path: &str| matches_with(m, path)));
    match find_functions(
        &storage,
        &query,
        offset,
        want.saturating_add(1),
        language.as_deref(),
        in_path,
    ) {
        // `prefetched` — размер предвыборки ДО сужения по пути, вход для пометки M-8.
        Ok((mut r, prefetched, exhausted)) => {
            let page = page::cut(&mut r, offset, want);
            let truncated = page.has_more;
            // Просмотрено всё подходящее — ответ полон, сколько бы ни было предвыборки.
            let sql_limit = if exhausted { usize::MAX } else { sql_limit };
            let deps = collect_paths_via(&storage, &r, |fr| fr.file_id);
            // W-бенч 11.06: на BSL-репо пустой результат ведёт в search_terms.
            // M-8: плюс признак, что пусто из-за исчерпанной предвыборки.
            // M-11: и то же самое, когда результат непуст, но неполон.
            let extra = search_extra(
                &storage,
                if language.is_some() || path_glob.is_some() {
                    HINT_SEARCH_EMPTY_FILTERED
                } else {
                    search_empty_hint(entry.language.as_deref())
                },
                path_glob.is_some(),
                prefetched,
                sql_limit,
                r.len(),
            );
            let extra = page.put_extra(with_truncated(extra, truncated, want));
            // Одно-два совпадения по имени процедуры — типичная картина
            // обработчика: только объявление. Подсказываем про привязку вне кода.
            let extra = extra.or_else(|| {
                (r.len() <= DECLARATIVE_HINT_MAX_HITS)
                    .then(|| declarative_binding_hint(entry, &storage, &query))
                    .flatten()
                    .map(|h| serde_json::json!({ "hint": h }))
            });
            // Поисковая выдача БЕЗ тел функций: только имя/путь/строки/сигнатура +
            // обрезанный docstring. Полные тела 20 результатов раздували ответ до
            // 20-45K символов (слабое место прогона УТ-11). Тело — get_function.
            let hits: Vec<serde_json::Value> = r
                .iter()
                .map(|fr| function_search_hit(fr, &lookup_path(&storage, fr.file_id)))
                .collect();
            // #35: пометки производных файлов по исходным путям находок.
            let extra = collect_derived_annotations(
                &storage,
                crate::storage::search_support::IndexedCategory::Code,
                deps.clone(),
            )
            .merge_into_extra(extra);
            wrap_with_meta_extra(&storage, &hits, deps, extra)
        }
        Err(e) => error_json(format_args!("search_function: {e}")),
    }
}

/// Выдача `search_function` со смещения `offset`: `want` записей, число просмотренных
/// для подсказок M-8/M-11 и признак, что подходящее просмотрено целиком. Без сужения
/// по пути — выдача хранилища, точное имя первым. С сужением впереди точные имена
/// под путём по возрастанию `id`, за ними остальные в порядке `bm25`. Путь отбирается
/// по мере обхода, а не из первых сотен записей, поэтому страницы не обрываются.
#[allow(clippy::too_many_arguments)]
fn find_functions(
    storage: &crate::storage::Storage,
    query: &str,
    offset: usize,
    want: usize,
    language: Option<&str>,
    in_path: Option<(&str, impl Fn(&str) -> bool)>,
) -> anyhow::Result<(Vec<crate::storage::models::FunctionRecord>, usize, bool)> {
    let Some((glob, in_path)) = in_path else {
        let rows = storage.search_functions_page(query, want, offset, language)?;
        let prefetched = rows.len();
        return Ok((rows, prefetched, true));
    };
    let need = offset.saturating_add(want);
    let exact = storage.search_functions_named(query, language, need, glob, &in_path)?;
    let exact: Vec<i64> = exact.iter().filter_map(|f| f.id).collect();
    let (ids, scanned, complete) = page_ids(
        storage,
        crate::storage::RankedKind::Functions,
        query,
        glob,
        (offset, want),
        language,
        exact,
        &in_path,
    )?;
    Ok((storage.functions_by_ids(&ids)?, scanned, complete))
}

/// Выдача `search_class` — зеркало [`find_functions`].
#[allow(clippy::too_many_arguments)]
fn find_classes(
    storage: &crate::storage::Storage,
    query: &str,
    offset: usize,
    want: usize,
    language: Option<&str>,
    in_path: Option<(&str, impl Fn(&str) -> bool)>,
) -> anyhow::Result<(Vec<crate::storage::models::ClassRecord>, usize, bool)> {
    let Some((glob, in_path)) = in_path else {
        let rows = storage.search_classes_page(query, want, offset, language)?;
        let prefetched = rows.len();
        return Ok((rows, prefetched, true));
    };
    let need = offset.saturating_add(want);
    let exact = storage.search_classes_named(query, language, need, glob, &in_path)?;
    let exact: Vec<i64> = exact.iter().filter_map(|c| c.id).collect();
    let (ids, scanned, complete) = page_ids(
        storage,
        crate::storage::RankedKind::Classes,
        query,
        glob,
        (offset, want),
        language,
        exact,
        &in_path,
    )?;
    Ok((storage.classes_by_ids(&ids)?, scanned, complete))
}

/// `id` страницы: точные имена, за ними ранжированные записи под путём без повторов.
#[allow(clippy::too_many_arguments)]
fn page_ids(
    storage: &crate::storage::Storage,
    kind: crate::storage::RankedKind,
    query: &str,
    glob: &str,
    (offset, want): (usize, usize),
    language: Option<&str>,
    mut ids: Vec<i64>,
    in_path: &impl Fn(&str) -> bool,
) -> anyhow::Result<(Vec<i64>, usize, bool)> {
    let need = offset.saturating_add(want);
    let (mut scanned, mut complete) = (0, false);
    if ids.len() < need {
        let seen: std::collections::HashSet<i64> = ids.iter().copied().collect();
        let rest = need - ids.len();
        let (ranked, looked, all) =
            storage.ranked_ids_in_path(kind, query, glob, rest, language, &seen, &in_path)?;
        ids.extend(ranked);
        (scanned, complete) = (looked, all);
    }
    ids.truncate(need);
    ids.drain(..offset.min(ids.len()));
    // Страница набрана: предел обхода её не задел.
    let complete = complete || ids.len() >= want;
    Ok((ids, scanned, complete))
}

pub async fn search_class(
    entry: &RepoEntry,
    query: String,
    window: impl Into<Window>,
    language: Option<String>,
    path_glob: Option<String>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    bail_if_fts_building!(storage);
    let Window { limit, offset } = window.into();
    let want = limit.unwrap_or(20);
    let sql_limit = if path_glob.is_some() {
        (want.saturating_mul(5)).min(500)
    } else {
        want.saturating_add(1)
    };
    let matcher = match path_glob.as_deref().map(build_path_matcher).transpose() {
        Ok(m) => m,
        Err(e) => return error_json(format_args!("path_glob: {e}")),
    };
    let in_path = path_glob
        .as_deref()
        .zip(matcher.as_ref())
        .map(|(glob, m)| (glob, move |path: &str| matches_with(m, path)));
    match find_classes(
        &storage,
        &query,
        offset,
        want.saturating_add(1),
        language.as_deref(),
        in_path,
    ) {
        // `prefetched` — размер предвыборки ДО сужения по пути, вход для пометки M-8.
        Ok((mut r, prefetched, exhausted)) => {
            let page = page::cut(&mut r, offset, want);
            let truncated = page.has_more;
            // Просмотрено всё подходящее — ответ полон, сколько бы ни было предвыборки.
            let sql_limit = if exhausted { usize::MAX } else { sql_limit };
            let deps = collect_paths_via(&storage, &r, |cr| cr.file_id);
            let extra = search_extra(
                &storage,
                if language.is_some() || path_glob.is_some() {
                    HINT_SEARCH_EMPTY_FILTERED
                } else {
                    HINT_SEARCH_EMPTY
                },
                path_glob.is_some(),
                prefetched,
                sql_limit,
                r.len(),
            );
            let extra = page.put_extra(with_truncated(extra, truncated, want));
            // Поисковая выдача БЕЗ тел классов: имя/путь/строки/базы + обрезанный
            // docstring. Тело — get_class/read_file.
            let hits: Vec<serde_json::Value> = r
                .iter()
                .map(|cr| class_search_hit(cr, &lookup_path(&storage, cr.file_id)))
                .collect();
            // #35: пометки производных файлов по исходным путям находок.
            let extra = collect_derived_annotations(
                &storage,
                crate::storage::search_support::IndexedCategory::Code,
                deps.clone(),
            )
            .merge_into_extra(extra);
            wrap_with_meta_extra(&storage, &hits, deps, extra)
        }
        Err(e) => error_json(format_args!("search_class: {e}")),
    }
}

/// Навигационный кап тела записи (function/class): если тело длиннее порога
/// `cap::function_body_cap()` символов — заменить полное тело стабом
/// «голова + хвост + маркер + точный диапазон строк для read_file» и добавить
/// поля `body_truncated`/`body_lines_total`/`body_chars_total`. Иначе — запись
/// как есть. Тело — связный код, поэтому НЕ режем серединой (потеря логики):
/// голова сохраняет сигнатуру/начало, хвост — финал (часто запись движений),
/// а полный текст/середина достаются точечным `read_file(line_start..line_end)`.
/// Цель — не отдавать клиенту громадный tool_result, который harness сбросит в
/// файл на диск (порог MAX_MCP_OUTPUT_TOKENS).
fn cap_record_body(
    mut record: serde_json::Value,
    body: &str,
    path: &str,
    line_start: usize,
    line_end: usize,
) -> serde_json::Value {
    const HEAD_LINES: usize = 60;
    const TAIL_LINES: usize = 40;
    let cap = crate::mcp::cap::function_body_cap();
    let chars = body.chars().count();
    if cap == 0 || chars <= cap {
        return record;
    }
    let lines: Vec<&str> = body.lines().collect();
    let total = lines.len();
    // Если строк не больше, чем голова+хвост — усекать нечего (всё равно показали бы целиком).
    if total <= HEAD_LINES + TAIL_LINES {
        return record;
    }
    let head = lines[..HEAD_LINES].join("\n");
    let tail = lines[total - TAIL_LINES..].join("\n");
    let stub = format!(
        "{head}\n\n…[ТЕЛО УСЕЧЕНО до головы+хвоста: всего {total} строк ({chars} симв.). \
         Показаны первые {HEAD_LINES} и последние {TAIL_LINES}. Нужен фрагмент середины: \
         по СМЫСЛУ (надёжнее — работает и без #Область) — grep_body(repo=<этот repo>, \
         regex=\"<ключевое слово>\", path_glob=\"{path}\", context_lines=20); по СТРОКАМ — \
         read_file(repo=<этот repo>, path=\"{path}\", line_start={line_start}, \
         line_end={line_end}) (сузьте диапазон, иначе вернётся всё тело).]…\n\n{tail}"
    );
    if let Some(obj) = record.as_object_mut() {
        obj.insert("body".to_string(), serde_json::json!(stub));
        obj.insert("body_truncated".to_string(), serde_json::json!(true));
        obj.insert("body_lines_total".to_string(), serde_json::json!(total));
        obj.insert("body_chars_total".to_string(), serde_json::json!(chars));
    }
    record
}

pub async fn get_function(
    entry: &RepoEntry,
    name: String,
    path_glob: Option<String>,
    language: Option<String>,
    offset: usize,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    get_function_page(
        &storage,
        entry.local_root(),
        name,
        path_glob,
        language.as_deref(),
        entry.language.as_deref() == Some("bsl"),
        entry.processor.as_deref(),
        offset,
    )
}

/// Метаданные индексной записи и проверка соответствующего файла на диске.
/// Если сравнить не удалось, отсутствие `stale` означает неизвестное состояние.
pub fn file_freshness(
    root: &Path,
    file: &FileRecord,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    out.insert(
        "indexed_at".into(),
        serde_json::json!(indexed_at_utc(&file.indexed_at)),
    );
    if let Some(mtime) = file.mtime {
        out.insert("mtime".into(), serde_json::json!(mtime));
    }
    let stale = match std::fs::metadata(root.join(&file.path)) {
        Ok(disk) if disk.is_file() => {
            let disk_mtime = disk
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|time| i64::try_from(time.as_secs()).ok());
            let size_changed = file
                .file_size
                .and_then(|size| u64::try_from(size).ok())
                .is_some_and(|size| size != disk.len());
            if size_changed {
                Some(true)
            } else {
                file.mtime.zip(disk_mtime).map(|(idx, disk)| idx != disk)
            }
        }
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    };
    if let Some(stale) = stale {
        out.insert("stale".into(), serde_json::json!(stale));
    }
    out
}

/// Сколько перехватов расширений показывает `get_function` у базового метода.
const EXTENSION_OVERRIDES_SHOWN: usize = 5;

/// Функции с этим именем: точное написание, для 1С и на пустом ответе — ещё и
/// написание в другом регистре.
fn functions_by_name(
    storage: &crate::storage::Storage,
    name: &str,
    bsl: bool,
) -> anyhow::Result<Vec<FunctionRecord>> {
    let mut r = storage.get_function_by_name(name)?;
    if bsl || r.is_empty() {
        if let Ok(ci) = storage.get_function_by_name_ci(name) {
            let exact: std::collections::HashSet<_> = r.iter().map(|f| f.id).collect();
            r.extend(ci.into_iter().filter(|f| !exact.contains(&f.id)));
        }
    }
    Ok(r)
}

/// Функции по полному имени, каким его отдают другие инструменты: `Тип::метод`
/// (`qualified_name`), `путь::Метод` (`proc_key`), `[Вид.]Объект.Метод` (граф
/// вызовов 1С). Подходит несколько — возвращаются все.
fn functions_by_full_name(
    storage: &crate::storage::Storage,
    name: &str,
    bsl: bool,
) -> anyhow::Result<Vec<FunctionRecord>> {
    let qualified = storage.find_symbol(name, None)?.functions;
    if !qualified.is_empty() {
        return Ok(qualified);
    }
    if let Some((owner, short)) = name.rsplit_once("::") {
        let owner = owner.to_lowercase();
        let mut r = functions_by_name(storage, short, bsl)?;
        r.retain(|f| lookup_path(storage, f.file_id).to_lowercase() == owner);
        return Ok(r);
    }
    let Some((owner, short)) = name.rsplit_once('.') else {
        return Ok(Vec::new());
    };
    // Вид (`Справочники.`) не сверяется: в пути он назван иначе (`Catalogs`).
    let object = owner.rsplit('.').next().unwrap_or(owner);
    let folder = format!("/{}/", object.to_lowercase());
    // Другое написание нужно и при точном совпадении: оно может быть в чужом модуле.
    let mut r = functions_by_name(storage, short, true)?;
    r.retain(|f| {
        let path = lookup_path(storage, f.file_id).to_lowercase();
        path.ends_with(".bsl") && path.contains(&folder)
    });
    Ok(r)
}

/// Sync-ядро get_function: вся работа на уже взятом соединении. Вызывается
/// inline одиночным путём и из `spawn_blocking` массовым (`mass_map`).
pub fn get_function_with(
    storage: &crate::storage::Storage,
    root: &Path,
    name: String,
    path_glob: Option<String>,
    language: Option<&str>,
    bsl: bool,
    processor: Option<&dyn crate::extension::LanguageProcessor>,
) -> String {
    get_function_page(storage, root, name, path_glob, language, bsl, processor, 0)
}

/// [`get_function_with`] со смещения `offset`: страницами идёт список одноимённых
/// определений, когда их больше порога.
#[allow(clippy::too_many_arguments)]
pub fn get_function_page(
    storage: &crate::storage::Storage,
    root: &Path,
    name: String,
    path_glob: Option<String>,
    language: Option<&str>,
    bsl: bool,
    processor: Option<&dyn crate::extension::LanguageProcessor>,
    offset: usize,
) -> String {
    let name = indexed_symbol(storage, name);
    // Тело функции и метаданные файла должны относиться к одному снимку SQLite.
    let _snapshot = match storage.conn().unchecked_transaction() {
        Ok(snapshot) => snapshot,
        Err(e) => return serde_json::json!({"error": format!("get_function: {e}")}).to_string(),
    };
    let with_freshness = |mut value: serde_json::Value, path: &str| {
        if let (Some(record), Ok(Some(file))) =
            (value.as_object_mut(), storage.get_file_by_path(path))
        {
            record.extend(file_freshness(root, &file));
        }
        // Файл разобран неполно (#138): соседние процедуры могли не попасть в
        // индекс, а границы этой — сместиться.
        if let Some((_, issue)) = storage.file_parse_issues(Some(&[path])).into_iter().next() {
            value["parse_incomplete"] = parse_incomplete_json(&issue);
        }
        value
    };
    let found = functions_by_name(storage, &name, bsl).and_then(|r| {
        if r.is_empty() {
            functions_by_full_name(storage, &name, bsl)
        } else {
            Ok(r)
        }
    });
    match found {
        Ok(mut r) => {
            if let Some(ref g) = path_glob {
                let matcher = match build_path_matcher(g) {
                    Ok(m) => m,
                    Err(e) => return error_json(format_args!("path_glob: {e}")),
                };
                r.retain(|fr| matches_with(&matcher, &lookup_path(storage, fr.file_id)));
            }
            let other_language = retain_language(storage, &mut r, language, |fr| fr.file_id);
            let mut deps = collect_paths_via(storage, &r, |fr| fr.file_id);
            // Путь файла — в КАЖДОЙ записи: при нескольких одноимённых телах
            // `line_start`/`line_end` без файла не адресуют ничего, и ответ
            // читается как две функции в одном модуле (issue #23).
            for fr in r.iter_mut() {
                fr.path = Some(lookup_path(storage, fr.file_id));
            }
            // Горячее имя (много одноимённых определений): тела опускаем — иначе ответ
            // раздувается телами всех совпадений до сотен K токенов. Возвращаем локации.
            if r.len() > MULTI_DEF_THRESHOLD {
                let page = page::slice(&mut r, offset, LOCATION_CAP);
                let total = page.total.unwrap_or_default();
                let hits: Vec<serde_json::Value> = r
                    .iter()
                    .map(|fr| {
                        let path = fr.path.as_deref().unwrap_or_default();
                        with_freshness(function_search_hit(fr, path), path)
                    })
                    .collect();
                let extra = serde_json::json!({
                    "hint": HINT_GET_MULTI,
                    "total": total,
                    "shown": hits.len(),
                    "truncated": page.has_more,
                });
                return wrap_with_meta_extra(storage, &hits, deps, page.put_extra(Some(extra)));
            }
            // Определений немного: страница несёт те же записи с телами.
            let found = !r.is_empty();
            let page = (offset > 0).then(|| page::slice(&mut r, offset, usize::MAX));
            if !found {
                let hint = empty_index_hint(storage).map(String::from);
                if let Some(hint) = hint.or(other_language) {
                    let extra = with_page(page, serde_json::json!({ "hint": hint }));
                    return wrap_with_meta_extra(storage, &r, deps, extra);
                }
                // 0 после точного и ci-поиска → did_you_mean с похожими именами
                // (префикс-LIKE + FTS, ранжирование Левенштейном). Экономит модели
                // повторные слепые вызовы с вариациями имени.
                let sugg = storage.suggest_function_names(&name, 5).unwrap_or_default();
                let hint = under_mask(storage, HINT_GET_EMPTY, path_glob.as_deref());
                let mut extra = serde_json::json!({ "hint": hint });
                if !sugg.is_empty() {
                    extra["did_you_mean"] = serde_json::json!(sugg);
                }
                // Процедура объявлена в тексте файла, но разбор её потерял (#138):
                // это не «такой процедуры нет».
                let lost = lost_function_files(storage, &name, path_glob.as_deref());
                if !lost.is_empty() {
                    deps.extend(
                        lost.iter()
                            .filter_map(|v| v["path"].as_str().map(String::from)),
                    );
                    extra["hint"] = serde_json::json!(HINT_GET_LOST);
                    extra["parse_incomplete"] = serde_json::Value::Array(lost);
                }
                return wrap_with_meta_extra(storage, &r, deps, with_page(page, extra));
            }
            // Навигационный кап оверсайз-тел (защита от disk-offload у клиента).
            let records: Vec<serde_json::Value> = r
                .iter()
                .map(|fr| {
                    let path = fr.path.as_deref().unwrap_or_default();
                    let mut record = cap_record_body(
                        serde_json::to_value(fr).unwrap_or_else(|_| serde_json::json!({})),
                        &fr.body,
                        path,
                        fr.line_start,
                        fr.line_end,
                    );
                    if let Some(processor) = processor {
                        let mut overrides = processor.function_overrides(storage, &fr.name, path);
                        if overrides.len() > EXTENSION_OVERRIDES_SHOWN {
                            overrides.truncate(EXTENSION_OVERRIDES_SHOWN);
                            record["extension_overrides_truncated"] = true.into();
                        }
                        if !overrides.is_empty() {
                            deps.extend(
                                overrides
                                    .iter()
                                    .filter_map(|row| row["path"].as_str().map(String::from)),
                            );
                            record["extension_overrides"] = serde_json::Value::Array(overrides);
                        }
                    }
                    with_freshness(record, path)
                })
                .collect();
            let extra = page.and_then(|page| page.put_extra(None));
            wrap_with_meta_extra(storage, &records, deps, extra)
        }
        Err(e) => error_json(format_args!("get_function: {e}")),
    }
}

pub async fn get_class(
    entry: &RepoEntry,
    name: String,
    path_glob: Option<String>,
    language: Option<String>,
    offset: usize,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    get_class_page(
        &storage,
        name,
        path_glob,
        language.as_deref(),
        entry.language.as_deref() == Some("bsl"),
        offset,
    )
}

/// Sync-ядро get_class — зеркало [`get_function_with`].
pub fn get_class_with(
    storage: &crate::storage::Storage,
    name: String,
    path_glob: Option<String>,
    language: Option<&str>,
    bsl: bool,
) -> String {
    get_class_page(storage, name, path_glob, language, bsl, 0)
}

/// [`get_class_with`] со смещения `offset`, как у [`get_function_page`].
pub fn get_class_page(
    storage: &crate::storage::Storage,
    name: String,
    path_glob: Option<String>,
    language: Option<&str>,
    bsl: bool,
    offset: usize,
) -> String {
    match storage.get_class_by_name(&name) {
        Ok(mut r) => {
            if bsl || r.is_empty() {
                if let Ok(ci) = storage.get_class_by_name_ci(&name) {
                    let exact: std::collections::HashSet<_> = r.iter().map(|c| c.id).collect();
                    r.extend(ci.into_iter().filter(|c| !exact.contains(&c.id)));
                }
            }
            if let Some(ref g) = path_glob {
                let matcher = match build_path_matcher(g) {
                    Ok(m) => m,
                    Err(e) => return error_json(format_args!("path_glob: {e}")),
                };
                r.retain(|cr| matches_with(&matcher, &lookup_path(storage, cr.file_id)));
            }
            let other_language = retain_language(storage, &mut r, language, |cr| cr.file_id);
            let deps = collect_paths_via(storage, &r, |cr| cr.file_id);
            // Путь файла в каждой записи — см. get_function_with (issue #23).
            for cr in r.iter_mut() {
                cr.path = Some(lookup_path(storage, cr.file_id));
            }
            if r.len() > MULTI_DEF_THRESHOLD {
                let page = page::slice(&mut r, offset, LOCATION_CAP);
                let total = page.total.unwrap_or_default();
                let hits: Vec<serde_json::Value> = r
                    .iter()
                    .map(|cr| class_search_hit(cr, &lookup_path(storage, cr.file_id)))
                    .collect();
                let extra = serde_json::json!({
                    "hint": HINT_GET_MULTI,
                    "total": total,
                    "shown": hits.len(),
                    "truncated": page.has_more,
                });
                return wrap_with_meta_extra(storage, &hits, deps, page.put_extra(Some(extra)));
            }
            // Определений немного: страница несёт те же записи с телами.
            let found = !r.is_empty();
            let page = (offset > 0).then(|| page::slice(&mut r, offset, usize::MAX));
            if !found {
                if let Some(hint) = other_language {
                    let extra = with_page(page, serde_json::json!({ "hint": hint }));
                    return wrap_with_meta_extra(storage, &r, deps, extra);
                }
                // did_you_mean — зеркало get_function_with.
                let sugg = storage.suggest_class_names(&name, 5).unwrap_or_default();
                let hint = under_mask(storage, HINT_GET_EMPTY, path_glob.as_deref());
                let mut extra = serde_json::json!({ "hint": hint });
                if !sugg.is_empty() {
                    extra["did_you_mean"] = serde_json::json!(sugg);
                }
                return wrap_with_meta_extra(storage, &r, deps, with_page(page, extra));
            }
            // Навигационный кап оверсайз-тел (защита от disk-offload у клиента).
            let records: Vec<serde_json::Value> = r
                .iter()
                .map(|cr| {
                    cap_record_body(
                        serde_json::to_value(cr).unwrap_or_else(|_| serde_json::json!({})),
                        &cr.body,
                        &lookup_path(storage, cr.file_id),
                        cr.line_start,
                        cr.line_end,
                    )
                })
                .collect();
            let extra = page.and_then(|page| page.put_extra(None));
            wrap_with_meta_extra(storage, &records, deps, extra)
        }
        Err(e) => error_json(format_args!("get_class: {e}")),
    }
}

fn bsl_definition(
    storage: &crate::storage::Storage,
    short: &str,
    module: Option<&str>,
) -> anyhow::Result<Option<(String, usize)>> {
    let conn = storage.conn();
    let mut query=conn.prepare_cached("SELECT f.path,p.line_start FROM functions p JOIN files f ON f.id=p.file_id WHERE p.name=?1 AND f.language='bsl'")?;
    let owner = module
        .filter(|m| !m.is_empty())
        .map(|m| format!("/{}/", m.to_lowercase()));
    let mut found = None;
    for spelling in crate::storage::bsl_spellings(conn, "function", short)? {
        let mut rows = query.query([spelling])?;
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            if owner
                .as_ref()
                .is_some_and(|o| !path.to_lowercase().contains(o))
            {
                continue;
            }
            if found.is_some() {
                return Ok(None);
            }
            found = Some((path, usize::try_from(row.get::<_, i64>(1)?)?));
        }
    }
    Ok(found)
}

fn has_bsl_definition(definitions: &[serde_json::Value]) -> bool {
    definitions.iter().any(|d| {
        d["path"]
            .as_str()
            .and_then(|path| path.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("bsl"))
    })
}

#[test]
fn bsl_caller_hint_needs_a_visible_bsl_path() {
    let python = serde_json::json!({"path":"src/main.py"});
    let bsl = serde_json::json!({"path":"Module.BSL"});
    assert!(!has_bsl_definition(std::slice::from_ref(&python)));
    assert!(has_bsl_definition(&[python, bsl]));
}

/// Сколько определений показывать у неоднозначного имени (`ambiguous_name`).
const AMBIGUOUS_DEFS_SHOWN: usize = 10;

/// Признак неоднозначности имени — общий для `get_callers` и `get_callees`.
///
/// В ребре графа вызовов имя — единственный ключ: у `Dispose`, `RunAsync`,
/// `new` (и у любого обработчика по соглашению в 1С) вызовы РАЗНЫХ функций
/// ложатся в один список, а различить их внутри записи нечем — ни класса, ни
/// типа приёмника там нет. Отдаём перечень найденных определений: по нему
/// видно, сколько функций делят имя, а `path_glob=` даёт отбор по файлу.
/// `None` — имя однозначно либо не найдено вовсе (внешняя библиотечная
/// функция: определение живёт вне репозитория).
fn ambiguous_name_note(
    storage: &crate::storage::Storage,
    function_name: &str,
    bsl_callers: bool,
) -> Option<serde_json::Value> {
    // Квалифицированное имя (`Модуль.Метод` у 1С) неоднозначным быть не может:
    // именно оно и лежит в `calls.callee`, отбор идёт по полному совпадению.
    if function_name.contains('.') {
        return None;
    }
    let (total, defs) = storage
        .definition_places(function_name, AMBIGUOUS_DEFS_SHOWN)
        .ok()?;
    if total < 2 {
        return None;
    }
    let shown: Vec<serde_json::Value> = defs
        .into_iter()
        .map(|(file_id, line, qualified_name)| {
            let mut item = serde_json::Map::new();
            item.insert(
                "path".into(),
                serde_json::json!(lookup_path(storage, file_id)),
            );
            item.insert("line".into(), serde_json::json!(line));
            if let Some(q) = qualified_name {
                item.insert("qualified_name".into(), serde_json::json!(q));
            }
            serde_json::Value::Object(item)
        })
        .collect();
    Some(serde_json::json!({
        "name": function_name,
        "definitions_total": total,
        "definitions": shown,
        "note": if bsl_callers && has_bsl_definition(&shown) {
            "Для прямых вызовов конкретного метода BSL передайте в callee_path_glob путь нужного определения из definitions[].path. \
             В ответ войдут только вызовы с подтверждённым адресом. path_glob ограничивает файлы вызывающих."
        } else {
            "Имя носят несколько функций: вызовы разных определений идут одним списком. \
             Сузьте отбор — path_glob= (glob по файлу вызова) или language=."
        },
    }))
}

/// Имена внутри найденной цепочки, где вызвана могла быть и другая функция с тем же
/// именем (#177). Для языков без записанного приёмника: у 1С адрес вызова даёт граф.
fn unconfirmed_joints(
    storage: &crate::storage::Storage,
    path: &[crate::storage::models::CallEdge],
    to_file: Option<i64>,
) -> Vec<serde_json::Value> {
    let id = |path: &Option<String>| {
        let path = path.as_deref()?;
        storage.get_file_id_by_path(path).ok().flatten()
    };
    let mut out: Vec<serde_json::Value> = Vec::new();
    for (i, edge) in path.iter().enumerate() {
        // Цель задана именем — подходит любая функция с ним.
        let target = match path.get(i + 1) {
            Some(next) => id(&next.path),
            None if to_file.is_none() => break,
            None => to_file,
        };
        let certain = id(&edge.path)
            .filter(|file| !is_bsl_file(storage, *file))
            .and_then(|file| {
                storage
                    .call_is_certain(file, edge.line, &edge.callee, target)
                    .ok()
            })
            .unwrap_or(true);
        if certain {
            continue;
        }
        if let Some(mut note) = ambiguous_name_note(storage, &edge.callee, false) {
            note["note"] = serde_json::json!(
                "Цепочка проходит через имя с несколькими определениями, и вызвана могла быть не та \
                 функция, что продолжает путь. Сверьте файлы соседних звеньев в path."
            );
            out.push(note);
        }
    }
    out
}

fn is_bsl_file(storage: &crate::storage::Storage, file_id: i64) -> bool {
    storage
        .conn()
        .prepare_cached("SELECT 1 FROM files WHERE id = ?1 AND language = 'bsl'")
        .and_then(|mut stmt| stmt.exists([file_id]))
        .unwrap_or(false)
}

/// Конец пути `find_path`: имя либо `путь::имя` — функция этого файла. В репозитории
/// 1С (`bsl`) имя принимается в любом регистре.
fn call_node(storage: &crate::storage::Storage, text: &str, bsl: bool) -> crate::storage::CallNode {
    let exact = text.rsplit_once("::").and_then(|(path, name)| {
        let path = storage.resolve_user_path(path).ok().flatten()?;
        let file = storage.get_file_id_by_path(&path).ok().flatten()?;
        let declared = bsl
            .then(|| storage.bsl_declared_in_file(file, name).ok().flatten())
            .flatten();
        Some((declared.unwrap_or_else(|| name.to_string()), Some(file)))
    });
    exact.unwrap_or_else(|| (declared_symbol(storage, text, bsl), None))
}

/// Имя так, как оно объявлено в коде 1С; в других репозиториях — как передано.
fn declared_symbol(storage: &crate::storage::Storage, name: &str, bsl: bool) -> String {
    bsl.then(|| storage.bsl_declared_name(name).ok())
        .flatten()
        .unwrap_or_else(|| name.to_string())
}

/// Пропускает ли фильтр по пути ребро с этим файлом-источником.
///
/// `None` (фильтр не задан) — пропускает всё. Ребро без файла в индексе
/// (`file_id = 0` — источник не разрешился) при заданном фильтре отбрасывается:
/// подтвердить его путь нечем, а «фильтр применён не ко всем записям» — ровно
/// тот молчаливый исход, из-за которого заведена issue #22.
fn keep_by_path(
    matcher: &Option<globset::GlobSet>,
    storage: &crate::storage::Storage,
    file_id: i64,
) -> bool {
    match matcher {
        Some(m) => matches_with(m, &lookup_path(storage, file_id)),
        None => true,
    }
}

/// Есть ли определение функции с этим неквалифицированным именем.
///
/// То же разрешение имени, что у `find_symbol`: точное совпадение в NFC,
/// а в репозитории BSL ещё и написание другим регистром, но только в файлах
/// BSL (язык 1С регистр не различает, остальные языки различают).
fn function_name_defined(
    storage: &crate::storage::Storage,
    name: &str,
    bsl: bool,
) -> anyhow::Result<bool> {
    if !storage.get_function_by_name(name)?.is_empty() {
        return Ok(true);
    }
    if !bsl {
        return Ok(false);
    }
    Ok(storage.get_function_by_name_ci(name)?.iter().any(|f| {
        storage
            .conn()
            .query_row(
                "SELECT language = 'bsl' FROM files WHERE id = ?1",
                [f.file_id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }))
}

/// Признак `found` и подсказка для ПУСТОГО ответа графа вызовов (issue #110).
/// Вызывается только на пустом пути, обычный непустой ответ лишнего запроса
/// не получает.
fn empty_call_graph_extra(
    storage: &crate::storage::Storage,
    name: &str,
    bsl: bool,
    hint: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut extra = serde_json::Map::new();
    extra.insert("hint".into(), hint.into());
    // Квалифицированное написание вызова (`Модуль.Метод`) не обязано быть
    // именем в индексе определений: `found` для него не выставляется.
    if name.contains('.') {
        return extra;
    }
    if let Ok(found) = function_name_defined(storage, name, bsl) {
        extra.insert("found".into(), found.into());
        if !found {
            extra.insert(
                "hint".into(),
                "Определение функции с таким именем отсутствует в индексе репозитория. Вызовите get_function для вариантов имени.".into(),
            );
        }
    }
    extra
}

/// Пути определений BSL с этим именем — те же, по которым `callee_path_glob`
/// отбирает вызовы.
fn bsl_definition_paths(
    storage: &crate::storage::Storage,
    name: &str,
) -> anyhow::Result<Vec<String>> {
    let conn = storage.conn();
    let mut stmt = conn.prepare(
        "SELECT DISTINCT f.path FROM functions p JOIN files f ON f.id = p.file_id \
         WHERE p.name = ?1 AND f.language = 'bsl' ORDER BY f.path",
    )?;
    let mut paths = std::collections::BTreeSet::new();
    for spelling in crate::storage::bsl_spellings(conn, "function", name)? {
        for path in stmt.query_map([&spelling], |row| row.get::<_, String>(0))? {
            paths.insert(path?);
        }
    }
    Ok(paths.into_iter().collect())
}

/// Дополнение к ПУСТОМУ ответу `get_callers` с `callee_path_glob`: имя
/// определено, но glob не отобрал ни одного определения. Без признака такой
/// ответ не отличить от «у метода нет вызовов».
fn mark_callee_path(
    storage: &crate::storage::Storage,
    name: &str,
    target: &globset::GlobSet,
    extra: &mut serde_json::Map<String, serde_json::Value>,
) {
    let Ok(paths) = bsl_definition_paths(storage, name) else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let found = paths.iter().any(|path| matches_with(target, path));
    extra.insert("callee_path_found".into(), found.into());
    if found {
        return;
    }
    extra.insert("definitions_total".into(), paths.len().into());
    extra.insert(
        "definitions".into(),
        paths
            .iter()
            .take(AMBIGUOUS_DEFS_SHOWN)
            .map(|path| serde_json::json!({ "path": path }))
            .collect(),
    );
    extra.insert(
        "hint".into(),
        format!(
            "callee_path_glob не отобрал ни одного определения '{name}', поэтому пустой ответ не \
             означает, что вызовов нет. Пути определений — в definitions, они считаются от корня индекса."
        )
        .into(),
    );
}

pub async fn get_callers(entry: &RepoEntry, params: super::CallerParams) -> String {
    bail_if_not_ready!(entry);
    get_callers_ready(entry, params).await
}

async fn get_callers_ready(entry: &RepoEntry, params: super::CallerParams) -> String {
    bail_if_extras_building!(entry);
    let storage = acquire_storage!(entry);
    let super::FunctionNameParams {
        function_name,
        language,
        limit,
        path_glob,
        offset,
        ..
    } = params.function;
    let function_name = indexed_symbol(&storage, function_name);
    let compile = |pattern: Option<&str>| {
        pattern
            .filter(|g| !g.trim().is_empty())
            .map(build_path_matcher)
            .transpose()
    };
    let matcher = match compile(path_glob.as_deref()) {
        Ok(m) => m,
        Err(e) => return serde_json::json!({"error":e}).to_string(),
    };
    let target = match compile(params.callee_path_glob.as_deref()) {
        Ok(m) => m,
        Err(e) => return serde_json::json!({"error":e}).to_string(),
    };
    let calls = if let Some(target) = &target {
        let Some(processor) = entry
            .processor
            .as_ref()
            .filter(|_| language.as_deref().is_none_or(|lang| lang == "bsl"))
        else {
            return serde_json::json!({"error":"callee_path_glob поддерживается только для BSL"})
                .to_string();
        };
        processor
            .resolved_callers(&storage, &function_name, &|path| matches_with(target, path))
            .map(|mut calls| {
                calls.retain(|call| keep_by_path(&matcher, &storage, call.file_id));
                calls
            })
    } else {
        storage.get_callers_filtered(&function_name, language.as_deref(), path_glob.as_deref())
    };
    match calls {
        Ok(mut r) => {
            // Вызовы с квалификатором (1С: `Модуль.Метод`, `Справочники.X.Метод`,
            // `ОбработкаОбъект.Метод` из формы): точный поиск по голому имени их не
            // видит. Дубли по id отбрасываем, порядок — сначала точные совпадения.
            if target.is_none() && language.as_deref().is_none_or(|l| l == "bsl") {
                let mut seen: std::collections::HashSet<i64> =
                    r.iter().filter_map(|c| c.id).collect();
                for c in qualified_callers_of(entry, &storage, &function_name) {
                    if !keep_by_path(&matcher, &storage, c.file_id) {
                        continue;
                    }
                    if c.id.is_none_or(|id| seen.insert(id)) {
                        r.push(c);
                    }
                }
            }
            // Декларативные привязки: процедуру зовёт платформа по записи в
            // описании объекта (обработчик события формы), ребра в графе
            // вызовов кода у неё нет. Привязки идут после вызовов в общем лимите.
            let mut declarative: Vec<serde_json::Value> = if target.is_some() {
                Vec::new()
            } else {
                match (&matcher, &entry.processor) {
                    (Some(m), Some(p)) => {
                        let accept = |path: &str| matches_with(m, path);
                        let mut found = p.declarative_callers_in(&storage, &function_name, &accept);
                        let registered = p.registered_callers(&storage, &function_name);
                        found.extend(
                            registered
                                .into_iter()
                                .filter(|d| d["path"].as_str().is_some_and(accept)),
                        );
                        found
                    }
                    _ => declarative_callers_of(entry, &storage, &function_name),
                }
            }
            .into_iter()
            // Место привязки по имени — код 1С, на другом языке его нет.
            .filter(|d| {
                language.as_deref().is_none_or(|lang| lang == "bsl") || !is_registered_in_code(d)
            })
            .collect();
            let cap = limit.unwrap_or(CALL_GRAPH_DEFAULT_LIMIT);
            if params.include_event_xml == Some(true) {
                if let Some(p) = &entry.processor {
                    p.add_event_xml(&storage, &mut declarative);
                }
            }
            // Код и декларативные привязки — один список: смещение идёт по нему.
            let total = r.len() + declarative.len();
            let skip = offset.unwrap_or(0);
            let in_code = r.len();
            let listed = r
                .iter()
                .map(|c| (c.file_id, c.caller.as_str()))
                .collect::<std::collections::HashSet<_>>()
                .len();
            page::slice(&mut r, skip, cap);
            declarative.drain(..skip.saturating_sub(in_code).min(declarative.len()));
            let shown = r.len() + declarative.len().min(cap - r.len());
            let page = PageInfo::of_total(skip, shown, total);
            let truncated = page.has_more;
            let mut deps = collect_paths_via(&storage, &r, |cr| cr.file_id);
            // Обогащаем каждую запись путём файла-источника (file_id → path):
            // различает одноимённые функции из разных модулей.
            let mut enriched: Vec<serde_json::Value> = r
                .iter()
                .map(|cr| {
                    serde_json::json!({
                        "caller": cr.caller,
                        "callee": cr.callee,
                        "line": cr.line,
                        // `file_id` не кладём: общий срез служебных полей
                        // (strip_plumbing_recursive) всё равно удаляет этот ключ
                        // перед отдачей — файл-источник несёт `path` (M-9).
                        "path": lookup_path(&storage, cr.file_id),
                    })
                })
                .collect();
            declarative.truncate(cap.saturating_sub(r.len()));
            deps.extend(
                declarative
                    .iter()
                    .filter_map(|d| d.get("path").and_then(|v| v.as_str()).map(str::to_string)),
            );
            let declarative_count = declarative.len();
            enriched.extend(declarative);

            let mut extra = serde_json::Map::new();
            page.put(&mut extra);
            if truncated {
                extra.insert("truncated".into(), serde_json::json!(true));
                extra.insert("total".into(), serde_json::json!(total));
                extra.insert("limit".into(), serde_json::json!(cap));
                extra.insert("hint".into(), serde_json::json!(
                    "Показаны первые N вызывателей (горячая функция). Уточните limit= для большего числа или сузьте language=."
                ));
            }
            if declarative_count > 0 {
                if !extra.contains_key("hint") {
                    extra.insert("hint".into(), serde_json::json!(HINT_DECLARATIVE_CALLERS));
                }
            } else if total == 0 {
                // На пустом результате — hint (модель повторяет тот же вызов).
                // Задан фильтр по пути — называем ФИЛЬТР, а не только имя.
                extra.extend(empty_call_graph_extra(
                    &storage,
                    &function_name,
                    language.as_deref() == Some("bsl")
                        || (language.is_none() && entry.language.as_deref() == Some("bsl")),
                    if target.is_some() {
                        "Нет прямых вызовов с подтверждённым адресом. Проверьте имя без модуля, callee_path_glob и path_glob."
                    } else if matcher.is_some() {
                        HINT_CALL_GRAPH_EMPTY_WITH_GLOB
                    } else {
                        HINT_CALL_GRAPH_EMPTY
                    },
                ));
                if let Some(target) = &target {
                    mark_callee_path(&storage, &function_name, target, &mut extra);
                }
            }
            if total > 0 && language.as_deref().is_none_or(|lang| lang == "bsl") {
                if let Some(hint) = entry
                    .processor
                    .as_ref()
                    .and_then(|p| p.indirect_call_hint(&storage, &function_name))
                {
                    let message = match extra.get("hint").and_then(|v| v.as_str()) {
                        Some(previous) => format!("{previous} {hint}"),
                        None => hint,
                    };
                    extra.insert("hint".into(), message.into());
                }
            }
            if language.as_deref().is_none_or(|lang| lang == "bsl") {
                let accept = |path: &str| target.as_ref().is_none_or(|t| matches_with(t, path));
                let caller = |path: &str| matcher.as_ref().is_none_or(|m| matches_with(m, path));
                let hints = entry.processor.as_ref().map(|p| {
                    let by_name = (target.is_none() && listed > 0)
                        .then(|| p.unaddressed_call_hint(&storage, &function_name, listed, &caller))
                        .flatten();
                    let unproven = p.unproven_call_hint(&storage, &function_name, &accept);
                    [by_name, unproven]
                });
                for hint in hints.into_iter().flatten().flatten() {
                    // Первыми: остальные подсказки советуют, эти называют пропуск.
                    let message = match extra.get("hint").and_then(|v| v.as_str()) {
                        Some(previous) => format!("{hint} {previous}"),
                        None => hint,
                    };
                    extra.insert("hint".into(), message.into());
                }
            }
            // Имя делят несколько функций — списки их вызовов слиты (issue #22).
            if let Some(note) = target
                .is_none()
                .then(|| {
                    ambiguous_name_note(
                        &storage,
                        &function_name,
                        entry.processor.as_ref().is_some_and(|p| p.name() == "bsl")
                            && language.as_deref().is_none_or(|lang| lang == "bsl"),
                    )
                })
                .flatten()
            {
                extra.insert("ambiguous_name".into(), note);
            }
            annotate_missing(&mut extra, entry, &deps);
            let extra = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));
            wrap_with_meta_extra(&storage, &enriched, deps, extra)
        }
        Err(e) => serde_json::json!({"error":format!("get_callers: {e}")}).to_string(),
    }
}

pub async fn get_callees(
    entry: &RepoEntry,
    function_name: String,
    language: Option<String>,
    window: impl Into<Window>,
    path_glob: Option<String>,
) -> String {
    bail_if_not_ready!(entry);
    get_callees_ready(entry, function_name, language, window.into(), path_glob).await
}

/// Тело [`get_callees`] после проверки готовности репозитория.
async fn get_callees_ready(
    entry: &RepoEntry,
    function_name: String,
    language: Option<String>,
    window: Window,
    path_glob: Option<String>,
) -> String {
    let storage = acquire_storage!(entry);
    let function_name = indexed_symbol(&storage, function_name);
    match storage.get_callees_filtered(&function_name, language.as_deref(), path_glob.as_deref()) {
        Ok(mut r) => {
            let cap = window.limit.unwrap_or(CALL_GRAPH_DEFAULT_LIMIT);
            let total = r.len();
            let page = page::slice(&mut r, window.offset, cap);
            let truncated = page.has_more;
            let mut deps = collect_paths_via(&storage, &r, |cr| cr.file_id);
            // Место ОПРЕДЕЛЕНИЯ вызываемой процедуры. Без него модель добирала
            // его отдельным поиском на каждое имя: в замере 28.08.2026 один
            // вопрос «что вызывает процедура, с файлами» стоил 25+ лишних
            // вызовов find_symbol. Разрешаем только однозначные имена — на
            // тёзках место определения неизвестно, и врать нельзя.
            // У BSL вызов хранится склеенно (`Модуль.Метод`), поэтому ищем по
            // последнему сегменту имени.
            let mut defs: std::collections::HashMap<String, Option<(String, usize)>> =
                std::collections::HashMap::new();
            for cr in r.iter() {
                if defs.contains_key(&cr.callee)
                    || cr
                        .callee
                        .starts_with(crate::parser::bsl::RESULT_CALL_PREFIX)
                {
                    continue;
                }
                // Квалификатор перед точкой — имя модуля (`СтроковыеФункции.Подставить`).
                // На тёзках из разных модулей он и решает, какое определение наше:
                // без него однозначных имён в 1С почти не бывает и поле не
                // появлялось бы никогда.
                let (module, short) = match cr.callee.rsplit_once('.') {
                    Some((m, s)) => (Some(m), s.to_string()),
                    None => (None, cr.callee.clone()),
                };
                let bsl = language.as_deref().is_none_or(|lang| lang == "bsl")
                    && lookup_path(&storage, cr.file_id)
                        .to_ascii_lowercase()
                        .ends_with(".bsl");
                // An exact spelling in a different module must not mask a
                // mixed-case definition in the requested module.
                let found = if bsl {
                    bsl_definition(&storage, &short, module).unwrap_or_default()
                } else {
                    let mut matching = storage
                        .get_function_by_name(&short)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|f| (lookup_path(&storage, f.file_id), f.line_start))
                        .filter(|(p, _)| {
                            module.is_none_or(|m| m.is_empty() || p.contains(&format!("/{m}/")))
                        });
                    matching.next().filter(|_| matching.next().is_none())
                };
                defs.insert(cr.callee.clone(), found);
            }
            // Привязки графа спрашиваем ОДИН раз на процедуру-источник: у неё
            // обычно десятки вызовов с точкой, а отдельный запрос на каждый
            // вызов стоил тысячи запросов на обходе графа.
            let mut bound_cache: std::collections::HashMap<
                (i64, String),
                crate::storage::BoundCallees,
            > = std::collections::HashMap::new();
            // Обогащаем каждую запись путём файла-источника (file_id → path).
            let mut enriched: Vec<serde_json::Value> = Vec::with_capacity(r.len());
            for cr in r.iter() {
                let mut rec = serde_json::json!({
                    "caller": cr.caller,
                    "callee": cr.callee,
                    "line": cr.line,
                    // `file_id` не кладём: общий срез служебных полей
                    // (strip_plumbing_recursive) всё равно удаляет этот ключ
                    // перед отдачей — файл-источник несёт `path` (M-9).
                    "path": lookup_path(&storage, cr.file_id),
                });
                // Граф точнее эвристики по имени, поэтому спрашиваем первым:
                // вызов с приёмником (`ОбработкаОбъект.Метод`) он уже привязал
                // к модулю объекта формы.
                let addresses = bound_cache
                    .entry((cr.file_id, cr.caller.clone()))
                    .or_insert_with(|| {
                        bound_callees_of(
                            entry,
                            &storage,
                            &lookup_path(&storage, cr.file_id),
                            &cr.caller,
                        )
                    });
                let mut bound = addresses.at(&cr.callee, cr.line as i64).into_iter();
                if let Some((def_name, def_path)) = bound.next() {
                    if let Some(obj) = rec.as_object_mut() {
                        // Строка — из определения этой же процедуры в том
                        // файле, куда указал граф. Не нашлась — путь всё
                        // равно ставим, а строку не выдумываем.
                        let def_line = storage
                            .definition_line(&def_name, &def_path)
                            .unwrap_or_default();
                        obj.insert("callee_path".into(), serde_json::json!(def_path));
                        if let Some(def_line) = def_line {
                            obj.insert("callee_line".into(), serde_json::json!(def_line));
                        }
                        // `ПродолжитьВызов` не называет метод, который вызывает.
                        if crate::parser::bsl::is_proceed_call(&cr.callee) {
                            obj.insert("override_target".into(), serde_json::json!(def_name));
                        }
                        // Модуль в переменной зависит от ветки: вызов ведёт ещё и сюда.
                        let others: Vec<serde_json::Value> = bound
                            .map(|(name, path)| {
                                let line = storage.definition_line(&name, &path).ok().flatten();
                                deps.push(path.clone());
                                serde_json::json!({"callee_path": path, "callee_line": line})
                            })
                            .collect();
                        if !others.is_empty() {
                            obj.insert("callee_alternatives".into(), others.into());
                        }
                    }
                    // Строка определения читается из другого файла: без него в
                    // зависимостях ответ из кэша пережил бы правку этого файла.
                    deps.push(def_path);
                } else if let Some(Some((def_path, def_line))) = defs
                    .get(&cr.callee)
                    .filter(|_| !addresses.is_foreign(&cr.callee))
                {
                    if let Some(obj) = rec.as_object_mut() {
                        obj.insert("callee_path".into(), serde_json::json!(def_path));
                        obj.insert("callee_line".into(), serde_json::json!(def_line));
                    }
                    deps.push(def_path.clone());
                }
                enriched.push(rec);
            }
            let mut extra = serde_json::Map::new();
            page.put(&mut extra);
            if truncated {
                extra.insert("truncated".into(), serde_json::json!(true));
                extra.insert("total".into(), serde_json::json!(total));
                extra.insert("limit".into(), serde_json::json!(cap));
                extra.insert(
                    "hint".into(),
                    serde_json::json!(
                        "Показаны первые N вызываемых. Уточните limit= для большего числа или сузьте language=."
                    ),
                );
            } else if r.is_empty() {
                // Фильтр по пути мог убрать все рёбра — подсказка называет его.
                let filtered = path_glob.as_deref().is_some_and(|g| !g.trim().is_empty());
                extra.extend(empty_call_graph_extra(
                    &storage,
                    &function_name,
                    language.as_deref() == Some("bsl")
                        || (language.is_none() && entry.language.as_deref() == Some("bsl")),
                    if filtered {
                        HINT_CALL_GRAPH_EMPTY_WITH_GLOB
                    } else {
                        HINT_CALL_GRAPH_EMPTY
                    },
                ));
            }
            // Имя делят несколько функций — списки их вызовов слиты (issue #22).
            if let Some(note) = ambiguous_name_note(&storage, &function_name, false) {
                extra.insert("ambiguous_name".into(), note);
            }
            let extra = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));
            wrap_with_meta_extra(&storage, &enriched, deps, extra)
        }
        Err(e) => error_json(format_args!("get_callees: {e}")),
    }
}

pub async fn find_path(
    entry: &RepoEntry,
    from: String,
    to: String,
    max_depth: Option<i64>,
    language: Option<String>,
) -> String {
    bail_if_not_ready!(entry);
    find_path_ready(entry, from, to, max_depth, language).await
}

/// Обход [`Storage::find_call_path_with`] для 1С. Правила те же, что у
/// `call_tree_walk`: адрес вызова берётся из графа, вызов без адреса ведёт в
/// процедуру своего модуля, а если её там нет — путь на нём кончается.
fn find_bsl_path(
    entry: &RepoEntry,
    storage: &crate::storage::Storage,
    from: &crate::storage::CallNode,
    to: &crate::storage::CallNode,
    max_depth: i64,
    language: Option<&str>,
) -> anyhow::Result<crate::storage::CallPathOutcome> {
    use crate::storage::CallStep;
    use std::cell::RefCell;
    use std::collections::HashMap;
    // Привязки берём ЦЕЛИКОМ на процедуру и файл — один запрос на узел обхода
    // вместо запроса на каждый вызов. Узлы раскрываются по одному, поэтому помнить
    // достаточно последний.
    // Файлы других языков в той же папке граф 1С не знает: там переходы по имени.
    let bound: RefCell<(i64, String, bool, crate::storage::BoundCallees)> = Default::default();
    let by_name = storage.steps_by_name(language);
    let file_ids: RefCell<HashMap<String, Option<i64>>> = Default::default();
    let own: RefCell<HashMap<(i64, String), bool>> = Default::default();
    let callers = || {
        let mut out = storage.callers_as_written(&to.0, language)?;
        let Some(processor) = entry.processor.as_ref() else {
            return Ok(out);
        };
        for (path, caller) in processor.addressed_callers(storage, &to.0)? {
            let id = *file_ids
                .borrow_mut()
                .entry(path)
                .or_insert_with_key(|p| storage.get_file_id_by_path(p).ok().flatten());
            if let Some(id) = id {
                out.add(caller, id);
            }
        }
        Ok(out)
    };
    let step = |site: &crate::storage::CallSite<'_>, namesakes: bool| {
        let mut bound = bound.borrow_mut();
        if bound.0 != site.file_id || bound.1 != site.caller {
            let path = lookup_path(storage, site.file_id);
            let calls = bound_callees_of(entry, storage, &path, site.caller);
            let bsl = is_bsl_file(storage, site.file_id);
            *bound = (site.file_id, site.caller.to_string(), bsl, calls);
        }
        if !bound.2 {
            return by_name(site, namesakes);
        }
        let mut found: Vec<(String, i64)> = Vec::new();
        for (name, path) in bound.3.at(site.callee, site.line) {
            let id = *file_ids
                .borrow_mut()
                .entry(path)
                .or_insert_with_key(|p| storage.get_file_id_by_path(p).ok().flatten());
            found.extend(id.map(|id| (name, id)));
        }
        if !found.is_empty() {
            return Ok(CallStep::Definitions(found));
        }
        if site.callee.contains('.') {
            return Ok(CallStep::Leaf);
        }
        let key = (site.file_id, site.callee.to_string());
        let known = own.borrow().get(&key).copied();
        let here = match known {
            Some(here) => here,
            None => {
                let here = !storage
                    .functions_in_file(site.file_id, site.callee)?
                    .is_empty();
                own.borrow_mut().insert(key, here);
                here
            }
        };
        Ok(if here {
            CallStep::Definition(site.callee.to_string(), site.file_id, true)
        } else {
            CallStep::Leaf
        })
    };
    storage.find_call_path_with(from, to, max_depth, language, &step, &callers)
}

/// Тело [`find_path`] после проверки готовности репозитория.
async fn find_path_ready(
    entry: &RepoEntry,
    from: String,
    to: String,
    max_depth: Option<i64>,
    language: Option<String>,
) -> String {
    bail_if_extras_building!(entry);
    let depth = max_depth.unwrap_or(5);
    let storage = acquire_storage!(entry);
    let (from, to) = (indexed_symbol(&storage, from), indexed_symbol(&storage, to));
    // Концы пути до обхода: символ объявлен функцией либо есть в графе вызовов
    // (внешнее имя без объявления). Неизвестный конец — опечатка, и совет
    // увеличить max_depth здесь вреден: обход не запускаем.
    // Для 1С куда ведёт вызов, знает граф: по нему одноимённые процедуры разных
    // модулей различаются, как в get_call_tree и find_path_bsl. Проверяем именно
    // язык: процессор есть и у других языков.
    let bsl_bound = entry.language.as_deref() == Some("bsl")
        && matches!(language.as_deref(), None | Some("bsl"));
    let node = |text: &str| call_node(&storage, text, bsl_bound);
    let (start, goal) = (node(&from), node(&to));
    let ends = storage
        .call_node_known(&start, language.as_deref())
        .and_then(|f| {
            storage
                .call_node_known(&goal, language.as_deref())
                .map(|t| (f, t))
        });
    let (from_found, to_found) = match ends {
        Ok(v) => v,
        Err(e) => return error_json(format_args!("find_path: {e}")),
    };
    if !from_found || !to_found {
        let unknown: Vec<String> = [(from_found, &from), (to_found, &to)]
            .into_iter()
            .filter(|(found, _)| !found)
            .map(|(_, name)| format!("'{name}'"))
            .collect();
        let result = serde_json::json!({
            "from": from,
            "to": to,
            "found": false,
            "path": [],
            "max_depth": depth.clamp(1, 10),
            "from_found": from_found,
            "to_found": to_found,
        });
        let hint = format!(
            "{} нет ни среди объявленных функций, ни в графе вызовов{}: путь не найдётся \
             ни при какой max_depth. Проверьте точное имя (find_symbol, search_function).",
            unknown.join(" и "),
            if language.is_some() {
                " (с учётом language=)"
            } else {
                ""
            }
        );
        return wrap_with_meta_hint(&storage, &result, Vec::new(), Some(&hint));
    }
    let outcome = if bsl_bound {
        find_bsl_path(entry, &storage, &start, &goal, depth, language.as_deref())
    } else {
        storage.find_call_path(&start, &goal, depth, language.as_deref())
    };
    match outcome {
        Ok(outcome) => {
            let found = outcome.path.is_some();
            let path = outcome.path.unwrap_or_default();
            // Зависимые файлы — источники рёбер найденного пути (M-7). Без них
            // ответ не попадал в обратный индекс и точечной инвалидацией не
            // вытеснялся: после правки кода обход графа отдавал старую картину.
            let deps: Vec<String> = path.iter().filter_map(|e| e.path.clone()).collect();
            let joints = unconfirmed_joints(&storage, &path, goal.1);
            let mut result = serde_json::json!({
                "from": from,
                "to": to,
                "found": found,
                "path": path,
                "max_depth": depth.clamp(1, 10),
                "from_found": true,
                "to_found": true,
            });
            if !joints.is_empty() {
                result["ambiguous_names"] = serde_json::json!(joints);
            }
            // Обход мог оборваться — тогда «не найден» означает лишь «не
            // досмотрели». Признаки ставим только на пустом результате: на
            // найденном пути они ничего не значат.
            if !found {
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "walk_depth_exhausted".to_string(),
                        serde_json::json!(outcome.depth_exhausted),
                    );
                    if outcome.nodes_capped {
                        obj.insert("walk_nodes_capped".to_string(), serde_json::json!(true));
                    }
                }
            }
            // На пустом результате — hint (модель часто повторяет тот же вызов).
            let hint = (!found).then_some({
                if outcome.nodes_capped {
                    "Обход остановлен на потолке узлов графа — «пути нет» отсюда НЕ следует. \
                     Сузьте поиск: задайте language= или возьмите более специфичный конец пути."
                } else if outcome.depth_exhausted {
                    "Пути в пределах max_depth нет, но обход упёрся в эту границу — \
                     «пути не существует» отсюда НЕ следует. Увеличьте max_depth."
                } else {
                    "Путь не найден: обход исчерпал достижимый подграф целиком (не обрывался). \
                     Проверьте точные имена функций (get_function) или снимите language=."
                }
            });
            wrap_with_meta_hint(&storage, &result, deps, hint)
        }
        Err(e) => error_json(format_args!("find_path: {e}")),
    }
}

pub(crate) struct CallTreeOptions {
    pub root: String,
    pub direction: Option<String>,
    pub max_depth: Option<i64>,
    pub max_nodes: Option<i64>,
    pub language: Option<String>,
    pub max_response_bytes: Option<usize>,
    pub offset: usize,
}

pub(crate) async fn get_call_tree(
    entry: &RepoEntry,
    options: CallTreeOptions,
    repo: &str,
) -> String {
    bail_if_not_ready!(entry);
    get_call_tree_ready(entry, options, repo).await
}

/// Тело [`get_call_tree`] после проверки готовности репозитория.
async fn get_call_tree_ready(entry: &RepoEntry, options: CallTreeOptions, repo: &str) -> String {
    bail_if_extras_building!(entry);
    let CallTreeOptions {
        root,
        direction,
        max_depth,
        max_nodes,
        language,
        max_response_bytes,
        offset,
    } = options;
    // direction: callees|down (что вызывает root, вглубь) | callers|up (кто вызывает root).
    let down = !matches!(direction.as_deref(), Some("callers") | Some("up"));
    let depth = max_depth.unwrap_or(3);
    let cap = max_nodes.unwrap_or(200);
    // Рёбра идут уровнями в полном порядке, поэтому больший обход начинается с
    // меньшего, и страница — его продолжение.
    let walk = cap
        .clamp(1, 5000)
        .saturating_add(i64::try_from(offset).unwrap_or(i64::MAX));
    let storage = acquire_storage!(entry);
    let root = indexed_symbol(&storage, root);
    // Для 1С дерево строит обход по уровням: вверх добавляет вызовы с
    // квалификатором, вниз — разворачивает их по привязке графа. Проверяем
    // именно язык: процессор есть и у других языков, а их дерево строит CTE.
    let bsl_bound = entry.language.as_deref() == Some("bsl")
        && matches!(language.as_deref(), None | Some("bsl"));
    let root = declared_symbol(&storage, &root, bsl_bound);
    let tree = if bsl_bound {
        // Привязки берём целиком на процедуру и файл — см. find_path.
        type Key = (i64, String);
        type Addresses = std::rc::Rc<crate::storage::BoundCallees>;
        let bound: std::cell::RefCell<std::collections::HashMap<Key, Addresses>> =
            Default::default();
        // Вызовы одной процедуры идут подряд.
        let last: std::cell::RefCell<Option<(Key, Addresses)>> = Default::default();
        storage.call_tree_walk(
            &root,
            down,
            depth,
            walk,
            &|name, file| {
                // Вверх «вызыватели» — это не только вызовы из кода: у
                // платформенных точек входа (событие формы, подписка, перехват
                // расширением, обработчик по соглашению об имени) вызова в коде
                // нет, и в таблице `calls` их не найти. Без этого дерево вверх
                // обрывалось на процедуре-обработчике.
                let path = file.map(|id| lookup_path(&storage, id));
                let mut recs = match (&path, entry.processor.as_ref()) {
                    (Some(path), Some(p)) => p.callers_of_definition(&storage, name, path),
                    _ => qualified_callers_of(entry, &storage, name),
                };
                recs.extend(declarative_call_records(
                    entry,
                    &storage,
                    name,
                    path.as_deref(),
                ));
                recs
            },
            &|file_id, caller, callee, line| {
                if let Some((key, map)) = last.borrow().as_ref() {
                    if key.0 == file_id && key.1 == caller {
                        return map.at(callee, line);
                    }
                }
                let key = (file_id, caller.to_string());
                let mut cache = bound.borrow_mut();
                let map = cache.entry(key.clone()).or_insert_with(|| {
                    let path = lookup_path(&storage, file_id);
                    bound_callees_of(entry, &storage, &path, caller).into()
                });
                let found = map.at(callee, line);
                *last.borrow_mut() = Some((key, map.clone()));
                found
            },
        )
    } else {
        storage.get_call_tree(&root, down, depth, walk, language.as_deref())
    };
    match tree {
        Ok((mut edges, truncated)) => {
            page::slice(&mut edges, offset, usize::MAX);
            // Бюджет ответа — своя константа у get_call_tree (см. call_tree_budget),
            // подсказка бюджет поднять не предлагает. Дальние рёбра, не уместившиеся
            // в бюджет, отбрасываются; дерево отдаётся только в целом ответе.
            let budget = call_tree_budget(max_response_bytes);
            let edges_total = edges.len();
            // Сколько уровней реально пришло: у горячей процедуры max_nodes
            // кончается на первом уровне, и совет «меньше уровней» там пуст.
            let levels = edges.iter().map(|e| e.depth).max().unwrap_or(1);
            let (edges, mut tree) = fit_call_tree_to_budget(&root, down, bsl_bound, edges, budget);
            let size_cut = edges.len() < edges_total;
            // Продолжение начинается с середины дерева: собрать его не из чего.
            if offset > 0 {
                tree = None;
            }
            let page = PageInfo::open(
                offset,
                edges.len(),
                !edges.is_empty() && (size_cut || truncated),
            );
            // Признак берём до того, как дерево переместится в result: опущенное
            // дерево отмечаем в ответе, даже если рёбер осталось столько же.
            let tree_omitted = tree.is_none();
            let empty = edges.is_empty();
            // Зависимые файлы — источники рёбер дерева (M-7), см. find_path.
            let deps: Vec<String> = edges.iter().filter_map(|e| e.path.clone()).collect();
            let mut result = serde_json::json!({
                "root": root,
                "direction": if down { "callees" } else { "callers" },
                "max_depth": depth.clamp(1, 10),
                "edge_count": edges.len(),
                "edges": edges,
            });
            // В сокращённом ответе дерева нет: оно повторяет рёбра и занимает
            // около четверти ответа — место отдано рёбрам.
            if let Some(t) = tree {
                result["tree"] = t;
            }
            let extra = if size_cut {
                let d = levels.clamp(1, 10);
                let mut o = serde_json::json!({
                    "truncated": true,
                    "edges_total": edges_total,
                    "edges_shown": edges.len(),
                    "hint": call_tree_cut_hint(repo, &root, down, d, edges.len(), edges_total),
                });
                if truncated {
                    o["limit"] = serde_json::json!(cap.clamp(1, 5000));
                    // Иначе «показано N из max_nodes» читается как полный счёт рёбер.
                    o["hint"] = serde_json::json!(format!(
                        "Обход остановлен на max_nodes={}: рёбер в графе больше. {}",
                        cap.clamp(1, 5000),
                        call_tree_cut_hint(repo, &root, down, d, edges.len(), edges_total)
                    ));
                }
                Some(o)
            } else if tree_omitted && offset == 0 {
                if truncated {
                    Some(serde_json::json!({
                        "truncated": true,
                        "limit": cap.clamp(1, 5000),
                        "tree_omitted": true,
                        "hint": format!(
                            "Дерево обрезано по max_nodes. Уменьшите max_depth или увеличьте max_nodes. {}",
                            CALL_TREE_OMITTED_HINT
                        ),
                    }))
                } else {
                    Some(serde_json::json!({
                        "tree_omitted": true,
                        "hint": CALL_TREE_OMITTED_HINT,
                    }))
                }
            } else if truncated && empty && offset > 0 {
                Some(serde_json::json!({
                    "truncated": true,
                    "hint": "Дальше дерево не листается: обход ограничен 50000 рёбер. Уменьшите max_depth или возьмите корнем одну из ветвей.",
                }))
            } else if truncated {
                Some(serde_json::json!({
                    "truncated": true,
                    "limit": cap.clamp(1, 5000),
                    "hint": "Дерево обрезано по max_nodes. Уменьшите max_depth или увеличьте max_nodes.",
                }))
            } else if empty {
                Some(serde_json::Value::Object(empty_call_graph_extra(
                    &storage,
                    &root,
                    language.as_deref() == Some("bsl")
                        || (language.is_none() && entry.language.as_deref() == Some("bsl")),
                    "Дерево пустое: у корня нет рёбер в этом направлении. Проверьте точное имя (get_function) или смените direction. Динамические вызовы могут отсутствовать в графе.",
                )))
            } else {
                None
            };
            // Корень задан именем: первый уровень собран по всем его определениям.
            let extra = match bsl_bound
                .then(|| ambiguous_name_note(&storage, &root, true))
                .flatten()
            {
                Some(mut note) => {
                    note["note"] = serde_json::json!(CALL_TREE_AMBIGUOUS_ROOT_NOTE);
                    let mut extra = extra.unwrap_or_else(|| serde_json::json!({}));
                    extra["ambiguous_name"] = note;
                    Some(extra)
                }
                None => extra,
            };
            wrap_with_meta_extra(&storage, &result, deps, page.put_extra(extra))
        }
        Err(e) => error_json(format_args!("get_call_tree: {e}")),
    }
}

/// Запас бюджета `get_call_tree` под шапку ответа, служебные поля и подсказку.
const CALL_TREE_OVERHEAD_BYTES: usize = 2_000;

/// Пояснение к `ambiguous_name` в ответе `get_call_tree`.
const CALL_TREE_AMBIGUOUS_ROOT_NOTE: &str =
    "Имя корня носят несколько процедур: первый уровень собран по всем определениям, дальше каждая \
     ветвь идёт по своему модулю (path, callee_path). Вызовы одного определения: get_callers с \
     callee_path_glob или get_callees с path_glob.";

/// Подсказка `get_call_tree`, когда поле `tree` опущено по размеру ответа.
const CALL_TREE_OMITTED_HINT: &str =
    "Поле tree опущено по размеру ответа: все рёбра — в edges, уровень каждого — в depth.";

/// Бюджет ответа `get_call_tree`, когда клиент его не передал. Не больше
/// серверного бюджета: выключенный конфигом страж (0) остаётся выключенным.
const CALL_TREE_DEFAULT_BUDGET_BYTES: usize = 48_000;

/// Бюджет одного вызова `get_call_tree` в байтах (0 — не сокращать).
/// Параметр клиента (кроме 0) разрешается как у остальных инструментов;
/// без параметра — серверный бюджет, но не больше `CALL_TREE_DEFAULT_BUDGET_BYTES`.
fn call_tree_budget(requested: Option<usize>) -> usize {
    let b = crate::mcp::cap::resolve_request_budget(requested);
    match requested {
        None | Some(0) => b.applied.min(CALL_TREE_DEFAULT_BUDGET_BYTES),
        Some(_) => b.applied,
    }
}

/// Подсказка сокращённого по размеру ответа `get_call_tree`: как сузить запрос.
/// Намеренно не предлагает поднять бюджет — это уводит ответ в файл клиента.
fn call_tree_cut_hint(
    repo: &str,
    root: &str,
    down: bool,
    depth: i64,
    shown: usize,
    total: usize,
) -> String {
    let dir = if down { "callees" } else { "callers" };
    let mut steps: Vec<String> = Vec::new();
    if depth > 1 {
        steps.push(format!(
            "меньше уровней — {}",
            crate::mcp::cap::next_call_hint(
                "get_call_tree",
                &[
                    ("repo", serde_json::json!(repo)),
                    ("root", serde_json::json!(root)),
                    ("direction", serde_json::json!(dir)),
                    ("max_depth", serde_json::json!(depth - 1)),
                ],
            )
        ));
    }
    steps.push(
        "дальние уровни от нужного узла — get_call_tree с root = этот узел из edges".to_string(),
    );
    steps.push("цепочка до конкретной функции — find_path".to_string());
    steps.push(if down {
        "все вызываемые одного узла — get_callees с limit".to_string()
    } else {
        "все вызывающие одного узла — get_callers с limit".to_string()
    });
    let root_file = if down {
        ""
    } else {
        " Файл определения корня у рёбер первого уровня (callee_path) опущен."
    };
    format!(
        "Ответ сокращён по размеру: показано {shown} из {total} рёбер, ближние уровни — первыми; поля tree нет.{root_file} Сузить запрос: {}.",
        steps.join("; ")
    )
}

/// Уложить рёбра и дерево `get_call_tree` в бюджет `budget` байт.
///
/// Уместилось — рёбра, их порядок и дерево не меняются. Не уместилось — рёбра
/// упорядочиваются по глубине (устойчиво) и берётся наибольшее начало списка,
/// которое укладывается в бюджет: ближние уровни идут первыми, ребро глубины d+1
/// не остаётся без рёбер глубины d. Не уместилось вместе с деревом — дерево
/// опускается, и размер дальше считается по одним рёбрам; если все рёбра без
/// дерева укладываются, возвращаются все рёбра без дерева. Минимум одно ребро: пустой ответ означал бы «рёбер нет», а не
/// «не поместилось». `budget == 0` — страж выключен конфигом сервера, ничего не
/// сокращается.
fn fit_call_tree_to_budget(
    root: &str,
    down: bool,
    by_file: bool,
    mut edges: Vec<crate::storage::models::CallTreeEdge>,
    budget: usize,
) -> (
    Vec<crate::storage::models::CallTreeEdge>,
    Option<serde_json::Value>,
) {
    let size =
        |edges: &[crate::storage::models::CallTreeEdge], tree: &serde_json::Value| -> usize {
            serde_json::to_vec(&serde_json::json!({ "edges": edges, "tree": tree }))
                .map(|v| v.len())
                .unwrap_or(usize::MAX)
        };
    let tree = build_call_tree_json(root, down, by_file, &edges);
    if budget == 0 || edges.len() <= 1 {
        return (edges, Some(tree));
    }
    let limit = budget.saturating_sub(CALL_TREE_OVERHEAD_BYTES);
    if size(&edges, &tree) <= limit {
        return (edges, Some(tree));
    }
    edges.sort_by_key(|e| e.depth);
    // Файл определения корня стоит у каждого его вызова. В сокращённом ответе место
    // нужнее рёбрам: корень известен из вопроса.
    let bytes = |edges: &[_]| serde_json::to_vec(edges).map_or(usize::MAX, |v| v.len());
    if !down && bytes(&edges) > limit {
        for edge in edges.iter_mut().filter(|e| e.depth == 1) {
            edge.callee_path = None;
        }
    }
    let (mut lo, mut hi) = (1usize, edges.len());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let fits = bytes(&edges[..mid]) <= limit;
        if fits {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    edges.truncate(lo);
    (edges, None)
}

/// Собрать вложенное дерево `{name, children:[...]}` из плоских рёбер
/// `get_call_tree`. Обход строго по уровням глубины (ребёнок узла на глубине d —
/// это ребро глубины d+1 с этим узлом в роли родителя), поэтому дерево не глубже
/// `max_depth` и циклы невозможны (глубина строго растёт). `down=true` — дети
/// узла его callee; `down=false` — его caller. `by_file` — узлы различаются ещё и
/// файлом определения (обход `call_tree_walk`), корень — только именем.
fn build_call_tree_json(
    root: &str,
    down: bool,
    by_file: bool,
    edges: &[crate::storage::models::CallTreeEdge],
) -> serde_json::Value {
    use std::collections::{BTreeSet, HashMap, HashSet};
    // Узел: имя и файл определения.
    type Node<'a> = (&'a str, &'a str);
    type CallTreeLevels<'a> = HashMap<i64, HashMap<Node<'a>, BTreeSet<(Node<'a>, i64)>>>;
    fn node<'a>(by_file: bool, root: &str, name: &'a str, path: Option<&'a str>) -> Node<'a> {
        let path = path.filter(|_| by_file && name != root);
        (name, path.unwrap_or_default())
    }
    // by_depth: глубина → родитель → отсортированное множество (ребёнок, line).
    let mut by_depth: CallTreeLevels<'_> = HashMap::new();
    for e in edges {
        let caller = node(by_file, root, &e.caller, e.path.as_deref());
        let callee_path = e.callee_path.as_deref().or(e.path.as_deref());
        let callee = node(by_file, root, &e.callee, callee_path);
        let (parent, child) = if down {
            (caller, callee)
        } else {
            (callee, caller)
        };
        by_depth
            .entry(e.depth)
            .or_default()
            .entry(parent)
            .or_default()
            .insert((child, e.line));
    }
    let max_d = edges.iter().map(|e| e.depth).max().unwrap_or(0);

    // expanded: узлы, уже развёрнутые в дереве. Повтор узла (несколько родителей
    // на разных путях) НЕ разворачивается заново → {name, repeated:true}. Иначе
    // при большой глубине дерево раздувается экспоненциально дублированием
    // поддеревьев (get_call_tree callers depth=5 на горячей функции = 178K токенов).
    fn build<'a>(
        node: Node<'a>,
        depth: i64,
        max_d: i64,
        by_depth: &CallTreeLevels<'a>,
        expanded: &mut HashSet<Node<'a>>,
    ) -> serde_json::Value {
        let first_time = expanded.insert(node);
        let mut children = Vec::new();
        if first_time && depth < max_d {
            if let Some(kids) = by_depth.get(&(depth + 1)).and_then(|m| m.get(&node)) {
                for (child, line) in kids {
                    let mut sub = build(*child, depth + 1, max_d, by_depth, expanded);
                    // Строки нет у декларативных привязок (форма, подписка).
                    if let (true, Some(obj)) = (*line != 0, sub.as_object_mut()) {
                        obj.insert("line".to_string(), serde_json::json!(line));
                    }
                    children.push(sub);
                }
            }
        }
        if first_time {
            serde_json::json!({ "name": node.0, "children": children })
        } else {
            serde_json::json!({ "name": node.0, "repeated": true })
        }
    }

    let mut expanded = HashSet::new();
    build((root, ""), 0, max_d, &by_depth, &mut expanded)
}

pub async fn find_symbol(
    entry: &RepoEntry,
    name: String,
    language: Option<String>,
    path_glob: Option<String>,
    window: impl Into<Window>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    find_symbol_page(entry, storage, name, language, path_glob, window.into())
}

/// Sync-ядро find_symbol на уже взятом соединении: тестам не нужен демон.
#[cfg(test)]
fn find_symbol_with(
    entry: &RepoEntry,
    storage: crate::storage::PooledStorage,
    name: String,
    language: Option<String>,
    path_glob: Option<String>,
) -> String {
    find_symbol_page(
        entry,
        storage,
        name,
        language,
        path_glob,
        Window::new(None, None),
    )
}

/// Тело [`find_symbol`]. Смещение действует в каждой категории отдельно: страница —
/// это очередные `limit` (без него [`LOCATION_CAP`]) функций, классов, переменных и
/// импортов.
fn find_symbol_page(
    entry: &RepoEntry,
    storage: crate::storage::PooledStorage,
    name: String,
    language: Option<String>,
    path_glob: Option<String>,
    window: Window,
) -> String {
    let Window { limit, offset } = window;
    let name = indexed_symbol(&storage, name);
    let search_limit = crate::storage::search_support::search_limit();
    let bsl = language.as_deref() == Some("bsl")
        || (language.is_none() && entry.language.as_deref() == Some("bsl"));
    let found = match search_limit {
        Some(limit) => {
            storage.find_symbol_limited(&name, language.as_deref(), path_glob.as_deref(), limit)
        }
        None => storage.find_symbol(&name, language.as_deref()),
    };
    match found {
        Ok(mut r) => {
            // Определения BSL могут отличаться регистром даже при наличии
            // точного совпадения. Оставить также точные qualified_name.
            if bsl {
                // Имена объектов конфигурации, описанных в XML, — тоже имена 1С;
                // `language="bsl"` оставляет только модули.
                let in_bsl = |id| {
                    let sql = "SELECT 1 FROM files WHERE id = ?1 \
                               AND (language = 'bsl' OR ?2 AND language = 'xml_1c')";
                    storage
                        .conn()
                        .prepare_cached(sql)
                        .and_then(|mut stmt| stmt.exists(rusqlite::params![id, language.is_none()]))
                        .unwrap_or(false)
                };
                let exact: std::collections::HashSet<_> =
                    r.functions.iter().map(|f| f.id).collect();
                if let Ok(matches) = storage.get_function_by_name_ci(&name) {
                    r.functions.extend(
                        matches
                            .into_iter()
                            .filter(|f| !exact.contains(&f.id) && in_bsl(f.file_id)),
                    );
                }
                let exact: std::collections::HashSet<_> = r.classes.iter().map(|c| c.id).collect();
                if let Ok(matches) = storage.get_class_by_name_ci(&name) {
                    r.classes.extend(
                        matches
                            .into_iter()
                            .filter(|c| !exact.contains(&c.id) && in_bsl(c.file_id)),
                    );
                }
            }
            let matcher = match path_glob.as_deref().map(build_path_matcher).transpose() {
                Ok(matcher) => matcher,
                Err(e) => {
                    return serde_json::json!({"error": format!("path_glob: {e}")}).to_string()
                }
            };
            if let Some(matcher) = &matcher {
                r.functions
                    .retain(|fr| matches_with(matcher, &lookup_path(&storage, fr.file_id)));
                r.classes
                    .retain(|cr| matches_with(matcher, &lookup_path(&storage, cr.file_id)));
                r.variables
                    .retain(|vr| matches_with(matcher, &lookup_path(&storage, vr.file_id)));
                r.imports
                    .retain(|ir| matches_with(matcher, &lookup_path(&storage, ir.file_id)));
            }
            let remaining = search_limit.map_or(usize::MAX, |limit| {
                limit.saturating_sub(r.functions.len() + r.classes.len() + r.variables.len())
            });
            let mut variable_search_cancelled = false;
            if bsl && remaining > 0 {
                let path_matches = |path: &str| {
                    matcher
                        .as_ref()
                        .is_none_or(|matcher| matches_with(matcher, path))
                };
                match storage.find_variable_case_variants(
                    &name,
                    language.is_none(),
                    path_matches,
                    remaining,
                ) {
                    Ok((records, cancelled)) => {
                        r.variables.extend(records);
                        variable_search_cancelled = cancelled;
                    }
                    Err(e) => {
                        return serde_json::json!({"error": format!("find_symbol: {e}")})
                            .to_string();
                    }
                }
            }
            if let Some(limit) = search_limit {
                r.functions.truncate(limit);
                r.classes.truncate(limit.saturating_sub(r.functions.len()));
                r.variables
                    .truncate(limit.saturating_sub(r.functions.len() + r.classes.len()));
                r.imports.truncate(
                    limit.saturating_sub(r.functions.len() + r.classes.len() + r.variables.len()),
                );
            }
            let location_cap = search_limit
                .or(limit.map(|limit| limit.clamp(1, 500)))
                .unwrap_or(LOCATION_CAP);
            let counts = [
                r.functions.len(),
                r.classes.len(),
                r.variables.len(),
                r.imports.len(),
            ];
            page::slice(&mut r.functions, offset, usize::MAX);
            page::slice(&mut r.classes, offset, usize::MAX);
            page::slice(&mut r.variables, offset, usize::MAX);
            page::slice(&mut r.imports, offset, usize::MAX);
            let largest = counts.into_iter().max().unwrap_or(0);
            let shown = largest.saturating_sub(offset).min(location_cap);
            let page = PageInfo::of_total(offset, shown, largest);
            let file_ids = |cap| {
                r.functions
                    .iter()
                    .take(cap)
                    .map(|record| record.file_id)
                    .chain(r.classes.iter().take(cap).map(|record| record.file_id))
                    .chain(r.variables.iter().take(cap).map(|record| record.file_id))
                    .chain(r.imports.iter().take(cap).map(|record| record.file_id))
            };
            let mut paths = std::collections::HashMap::new();
            for id in file_ids(usize::MAX) {
                paths.entry(id).or_insert_with(|| lookup_path(&storage, id));
            }
            let path_for = |id| paths.get(&id).map_or("", String::as_str);
            let result_paths = |cap| {
                file_ids(cap)
                    .map(path_for)
                    .filter(|path| !path.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let annotation_paths = result_paths(location_cap);
            let deps = result_paths(usize::MAX);
            crate::storage::search_support::record_usage(
                &crate::storage::search_support::SearchUsage {
                    files: deps.iter().collect::<std::collections::HashSet<_>>().len(),
                    matches: r.functions.len()
                        + r.classes.len()
                        + r.variables.len()
                        + r.imports.len(),
                    dependent_files: deps.clone(),
                    stopped: variable_search_cancelled
                        .then_some(crate::storage::search_support::SearchStop::Cancelled),
                    ..Default::default()
                },
            );
            let empty = r.functions.is_empty()
                && r.classes.is_empty()
                && r.variables.is_empty()
                && r.imports.is_empty();
            let hint = if empty {
                Some(match empty_index_hint(&storage) {
                    Some(hint) => hint.to_string(),
                    None => under_mask(
                        &storage,
                        find_symbol_empty_hint(entry.language.as_deref()),
                        path_glob.as_deref(),
                    ),
                })
            } else {
                None
            };
            // Навигационная выдача БЕЗ тел (как search_function/search_class): локации символа.
            // Тело конкретного — get_function/get_class. Иначе на горячем имени find_symbol
            // раздувался телами всех совпадений (десятки-сотни K токенов).
            // Cap на ЧИСЛО локаций по каждой категории: на сверхгорячем имени
            // даже локации без тел раздувают ответ. Показываем первые LOCATION_CAP.
            let [f_total, c_total, v_total, i_total] = counts;
            let functions: Vec<serde_json::Value> = r
                .functions
                .iter()
                .take(location_cap)
                .map(|fr| function_search_hit(fr, path_for(fr.file_id)))
                .collect();
            let classes: Vec<serde_json::Value> = r
                .classes
                .iter()
                .take(location_cap)
                .map(|cr| class_search_hit(cr, path_for(cr.file_id)))
                .collect();
            // Путь файла — в каждой записи, как у функций и классов: одноимённые
            // переменные и импорты разных файлов без него неразличимы.
            let variables: Vec<serde_json::Value> = r
                .variables
                .iter()
                .take(location_cap)
                .map(|record| {
                    let mut value = serde_json::to_value(record).unwrap_or(serde_json::Value::Null);
                    value["path"] = serde_json::json!(path_for(record.file_id));
                    value
                })
                .collect();
            let imports: Vec<serde_json::Value> = r
                .imports
                .iter()
                .take(location_cap)
                .map(|record| {
                    let mut value = serde_json::to_value(record).unwrap_or(serde_json::Value::Null);
                    value["path"] = serde_json::json!(path_for(record.file_id));
                    value
                })
                .collect();
            let truncated = page.has_more
                || search_limit.is_some_and(|n| f_total + c_total + v_total + i_total >= n);
            let mut payload = serde_json::Map::new();
            payload.insert("functions".into(), serde_json::Value::Array(functions));
            payload.insert("classes".into(), serde_json::Value::Array(classes));
            payload.insert(
                "variables".into(),
                serde_json::to_value(&variables).unwrap_or(serde_json::Value::Null),
            );
            payload.insert(
                "imports".into(),
                serde_json::to_value(&imports).unwrap_or(serde_json::Value::Null),
            );
            let mut payload = serde_json::Value::Object(payload);
            // #35: проверяются только пути возвращённых локаций, без хвоста cap.
            annotate_derived_files(
                &mut payload,
                &storage,
                crate::storage::search_support::IndexedCategory::Code,
                annotation_paths.clone(),
            );
            if let Some(obj) = payload.as_object_mut() {
                annotate_missing(obj, entry, &annotation_paths);
            }
            let extra = if variable_search_cancelled {
                Some(serde_json::json!({
                    "truncated": true,
                    "lower_bound_only": true,
                    "stop_reason": "cancelled",
                    "hint": "Поиск вариантов регистра переменных прервался по таймауту. Сузьте path_glob к нужному файлу.",
                }))
            } else if let Some(h) = hint {
                Some(serde_json::json!({ "hint": h }))
            } else if truncated {
                Some(serde_json::json!({
                    "truncated": true,
                    "shown_cap": location_cap,
                    "lower_bound_only": search_limit.is_some(),
                    "totals": { "functions": f_total, "classes": c_total, "variables": v_total, "imports": i_total },
                    "hint": "Локаций больше cap — показаны первые по каждой категории. Сузьте path_glob к нужному файлу.",
                }))
            } else if f_total + c_total + v_total + i_total <= DECLARATIVE_HINT_MAX_HITS {
                declarative_binding_hint(entry, &storage, &name)
                    .map(|h| serde_json::json!({ "hint": h }))
            } else {
                None
            };
            wrap_with_meta_extra(&storage, &payload, deps, page.put_extra(extra))
        }
        Err(e) => error_json(format_args!("find_symbol: {e}")),
    }
}

/// Импорты файла (`path` или `file_id`) либо все места, где импортируют `module`.
/// `path` вместе с `module` — импорты этого модуля в одном файле.
pub async fn get_imports(
    entry: &RepoEntry,
    file_id: Option<i64>,
    path: Option<String>,
    module: Option<String>,
    language: Option<String>,
    window: impl Into<Window>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    let answer = get_imports_with(
        &storage,
        file_id,
        path.as_deref(),
        module.as_deref(),
        language.as_deref(),
        window.into(),
    );
    match path {
        Some(path) => explain_missing_file(entry, &path, answer),
        None => answer,
    }
}

fn get_imports_with(
    storage: &crate::storage::Storage,
    file_id: Option<i64>,
    path: Option<&str>,
    module: Option<&str>,
    language: Option<&str>,
    window: Window,
) -> String {
    let Window { limit, offset } = window;
    let cap = limit.unwrap_or(IMPORTS_DEFAULT_LIMIT);
    let path_file = match path {
        Some(path) => match storage.file_id_by_user_path(path) {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                let mut value = serde_json::json!({"error": format!("Файл '{path}' не найден")});
                if let Some(hint) = empty_index_hint(storage) {
                    value["hint"] = serde_json::json!(hint);
                }
                return value.to_string();
            }
            Err(e) => return error_json(format_args!("get_imports: {e}")),
        },
        None => None,
    };
    let (found, empty_hint) = match (path_file.or(file_id), module) {
        // `file_id` вместе с `module` всегда отдавал все импорты файла.
        (Some(id), module) if path_file.is_none() || module.is_none() => {
            (storage.get_imports_by_file(id), HINT_IMPORTS_FILE_EMPTY)
        }
        (file, Some(module)) => (
            storage
                .get_imports_by_module(module, language)
                .map(|mut rows| {
                    rows.retain(|row| file.is_none_or(|id| row.file_id == id));
                    rows
                }),
            HINT_IMPORTS_MODULE_EMPTY,
        ),
        _ => return error_json("Укажите path (или file_id) либо module"),
    };
    let mut rows = match found {
        Ok(rows) => rows,
        Err(e) => return error_json(format_args!("get_imports: {e}")),
    };
    let empty = rows.is_empty();
    let page = page::slice(&mut rows, offset, cap);
    let truncated = page
        .has_more
        .then(|| serde_json::json!({ "truncated": true, "total": page.total, "limit": cap }));
    let extra = page
        .put_extra(truncated)
        .or_else(|| empty.then(|| serde_json::json!({ "hint": empty_hint })));
    let deps = collect_paths_via(storage, &rows, |row| row.file_id);
    // Без пути строка не говорит, какой файл импортирует модуль (#232).
    let mut paths = std::collections::HashMap::new();
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let path = paths
                .entry(row.file_id)
                .or_insert_with(|| lookup_path(storage, row.file_id));
            let mut value = serde_json::to_value(row).unwrap_or_default();
            value["file_path"] = serde_json::json!(path);
            value
        })
        .collect();
    wrap_with_meta_extra(storage, &rows, deps, extra)
}

/// Признак неполного разбора файла в ответе инструмента (#138).
fn parse_incomplete_json(issue: &crate::parser::types::ParseIncomplete) -> serde_json::Value {
    serde_json::json!({
        "reason": issue.reason,
        "line": issue.line,
        "missing": issue.missing,
    })
}

/// Подсказка `get_function`, когда имя есть только среди потерянных разбором.
const HINT_GET_LOST: &str = "процедура объявлена в тексте файла, но разбор файла неполный \
     (см. parse_incomplete) и её нет в индексе; текст — read_file по пути и строкам рядом с line";

/// Файлы, в тексте которых `name` объявлена, но разбор её потерял.
fn lost_function_files(
    storage: &crate::storage::Storage,
    name: &str,
    path_glob: Option<&str>,
) -> Vec<serde_json::Value> {
    let key = crate::parser::bsl::method_key(name);
    let matcher = path_glob.and_then(|g| build_path_matcher(g).ok());
    storage
        .file_parse_issues(None)
        .into_iter()
        .filter(|(path, issue)| {
            matcher.as_ref().is_none_or(|m| matches_with(m, path))
                && issue
                    .missing
                    .iter()
                    .any(|m| crate::parser::bsl::method_key(m) == key)
        })
        .map(|(path, issue)| {
            let mut value = parse_incomplete_json(&issue);
            value["path"] = serde_json::json!(path);
            value
        })
        .collect()
}

pub async fn get_file_summary(
    entry: &RepoEntry,
    path: String,
    list: bool,
    offset: usize,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    explain_missing_file(
        entry,
        &path,
        get_file_summary_page(&storage, &path, list || offset > 0, offset),
    )
}

#[cfg(test)]
fn get_file_summary_with(storage: &crate::storage::Storage, path: &str) -> String {
    get_file_summary_page(storage, path, false, 0)
}

/// Тело [`get_file_summary`]. `list` — карта плоским списком, страницами: функции,
/// классы, импорты и переменные записями с полем `kind`.
fn get_file_summary_page(
    storage: &crate::storage::Storage,
    path: &str,
    list: bool,
    offset: usize,
) -> String {
    match storage.get_file_summary(path) {
        Ok(Some(s)) => {
            let indexed_path = s.file.path.clone();
            // Это КАРТА/оглавление файла, а не исходник: тела функций/классов
            // НЕ включаем. На больших BSL-модулях (десятки тысяч строк) полный
            // summary с телами раздувал ответ до мегабайт и упирался в лимит
            // одного MCP-результата — слабое место #4 прогона УТ-11
            // («get_file_summary ОШИБКА на больших модулях»). docstring
            // обрезаем. Тело конкретной функции — get_function / read_file.
            //
            // Зависимость одна и явная — путь из args; при изменении файла сюда
            // придёт invalidate от daemon.
            // docstring обрезаем общим helper'ом truncate_doc (см. выше).
            // На гигантских модулях 1С (ОбщегоНазначения, ПроведениеДокументов —
            // сотни процедур) даже карта без тел раздувается до 22-34K символов
            // (слабое место прогона УТ-11). Выше порога — компактная форма: только
            // имя + строки + признак переопределения, без сигнатур и docstring.
            // Все имена видны (навигация сохранена); детали/тело — get_function.
            const MAP_DETAIL_CAP: usize = 120;
            let compact_fn = s.functions.len() > MAP_DETAIL_CAP;
            let compact_cls = s.classes.len() > MAP_DETAIL_CAP;
            let functions: Vec<serde_json::Value> = s
                .functions
                .iter()
                .map(|f| {
                    if compact_fn {
                        serde_json::json!({
                            "name": f.name,
                            "line_start": f.line_start,
                            "line_end": f.line_end,
                            "override_type": f.override_type,
                        })
                    } else {
                        serde_json::json!({
                            "name": f.name,
                            "qualified_name": f.qualified_name,
                            "line_start": f.line_start,
                            "line_end": f.line_end,
                            "args": f.args,
                            "return_type": f.return_type,
                            "is_async": f.is_async,
                            "docstring": truncate_doc(&f.docstring),
                            "override_type": f.override_type,
                            "override_target": f.override_target,
                        })
                    }
                })
                .collect();
            let classes: Vec<serde_json::Value> = s
                .classes
                .iter()
                .map(|c| {
                    if compact_cls {
                        serde_json::json!({
                            "name": c.name,
                            "line_start": c.line_start,
                            "line_end": c.line_end,
                        })
                    } else {
                        serde_json::json!({
                            "name": c.name,
                            "bases": c.bases,
                            "line_start": c.line_start,
                            "line_end": c.line_end,
                            "docstring": truncate_doc(&c.docstring),
                        })
                    }
                })
                .collect();
            let mut payload = serde_json::json!({
                "file": s.file,
                "functions": functions,
                "functions_total": s.functions.len(),
                "classes": classes,
                "classes_total": s.classes.len(),
                "imports": s.imports,
                "variables": s.variables,
                "note": if compact_fn || compact_cls {
                    "большой модуль: компактная карта (только имена+строки); сигнатура/docstring/тело — get_function(name) / read_file(line_start,line_end)"
                } else {
                    "карта файла без тел функций/классов; тело — get_function(name) или read_file(line_start,line_end)"
                },
            });
            // Часть объявлений файла не попала в индекс (#138): карта неполна.
            if let Some((_, issue)) = storage
                .file_parse_issues(Some(&[indexed_path.as_str()]))
                .into_iter()
                .next()
            {
                payload["parse_incomplete"] = parse_incomplete_json(&issue);
            }
            // Core-инструмент сам лимитируется по размеру (cap к core-wrap не
            // применяется). На гигантских модулях 1С (УправлениеДоступомСлужебный —
            // сотни процедур) даже компактная карта без тел превышает лимит одного
            // tool_result у клиента и уходит в disk-offload (поймано прогоном УТ-11,
            // Q08 RLS: 100 164 симв). Режем самый тяжёлый массив (functions/classes)
            // до бюджета [mcp].max_response_bytes: остаётся sample + `<ключ>_total`
            // (исходное число) + `<ключ>_truncated`. Полный перечень не нужен —
            // конкретную функцию бери get_function(name) / grep_body.
            let budget = crate::mcp::cap::response_cap();
            if list {
                let mut items = Vec::new();
                for (key, kind) in [
                    ("functions", "function"),
                    ("classes", "class"),
                    ("imports", "import"),
                    ("variables", "variable"),
                ] {
                    for mut item in payload[key]
                        .as_array_mut()
                        .map(std::mem::take)
                        .unwrap_or_default()
                    {
                        item["kind"] = serde_json::json!(kind);
                        items.push(item);
                    }
                    if let Some(map) = payload.as_object_mut() {
                        map.remove(key);
                    }
                }
                let payload = page::list_page(payload, items, offset, budget);
                return wrap_with_meta(storage, &payload, vec![indexed_path]);
            }
            let (mut payload, capped) = crate::mcp::cap::cap_response(payload, budget);
            if capped {
                payload["page"] = page::first(None, serde_json::json!({"list": true}));
            }
            wrap_with_meta(storage, &payload, vec![indexed_path])
        }
        Ok(None) => {
            let mut value = serde_json::json!({"error": format!("Файл '{path}' не найден")});
            if let Some(hint) = empty_index_hint(storage) {
                value["hint"] = serde_json::json!(hint);
            }
            value.to_string()
        }
        Err(e) => error_json(format_args!("get_file_summary: {e}")),
    }
}

// ── Расхождение версии данных ────────────────────────────────────────────────
//
// База собрана прежней версией сборщика: часть данных надстройки в неё не
// попала вовсе, и ни один запрос этого не покажет — расхождение видно только по
// номеру версии данных. Поэтому инструменты сообщают о нём рядом с ошибкой
// «объект не найден», не подменяя саму ошибку: отличить «объекта нет в
// конфигурации» от «данные не собраны» в этой точке нечем.

/// Команда разового полного пересбора для локального репо.
fn stale_index_command(root: &std::path::Path) -> String {
    // Команда идёт человеку в терминал, поэтому расширенный префикс Windows
    // (`\\?\`) из пути убираем — скопировать команду с ним нельзя.
    let полный = root.display().to_string();
    let путь = полный.strip_prefix(r"\\?\").unwrap_or(&полный);
    format!("bsl-indexer index \"{путь}\" --force")
}

/// Пояснение к расхождению версий: что произошло и что это исправляет.
fn stale_index_message(
    status: crate::storage::DataVersionStatus,
    root: Option<&std::path::Path>,
) -> String {
    // Сообщение НЕ утверждает причину ошибки: оно приходит на любую ошибку
    // инструмента, а её причиной с тем же успехом может быть опечатка в имени.
    // Поэтому говорим об обстоятельстве («ответ может быть неполным») и об
    // условии, при котором помогает пересборка.
    let fix = match root {
        Some(_) => "Если искомое точно есть в конфигурации, помогает разовый полный проход \
                    сборщика с `--force` (готовая команда — в поле `command`); \
                    операция длительная."
            .to_string(),
        None => "Если искомое точно есть в конфигурации, помогает разовый полный проход \
                 сборщика (`bsl-indexer index <корень репо> --force` на машине с базой); \
                 операция длительная."
            .to_string(),
    };
    format!(
        "База собрана сборщиком версии {}, текущая версия данных {}. Индекс работает, но \
         данные, которые появились в новых версиях сборщика, в нём могут отсутствовать — \
         ответ может быть неполным. {}",
        status.built, status.current, fix
    )
}

/// Блок расхождения версий данных для ответа инструмента: всегда `built`,
/// `current` и `stale`; при расхождении — ещё `message` и, для локального репо,
/// `command`.
pub fn data_version_block(
    status: crate::storage::DataVersionStatus,
    root: Option<&std::path::Path>,
) -> serde_json::Value {
    let mut block = serde_json::json!({
        "built": status.built,
        "current": status.current,
        "stale": status.stale,
    });
    if status.stale {
        let obj = block
            .as_object_mut()
            .expect("блок расхождения собирается как объект");
        obj.insert(
            "message".to_string(),
            serde_json::json!(stale_index_message(status, root)),
        );
        if let Some(r) = root {
            obj.insert(
                "command".to_string(),
                serde_json::json!(stale_index_command(r)),
            );
        }
    }
    block
}

/// Подсказка о расхождении версий: `None`, когда база собрана текущей версией.
pub fn stale_index_note(
    status: crate::storage::DataVersionStatus,
    root: Option<&std::path::Path>,
) -> Option<serde_json::Value> {
    status.stale.then(|| data_version_block(status, root))
}

/// Есть ли в ответе `result.error` — единственная форма, к которой клеится
/// подсказка о расхождении версий.
fn result_has_error(value: &serde_json::Value) -> bool {
    value
        .get("result")
        .and_then(|v| v.as_object())
        .is_some_and(|o| o.contains_key("error"))
}

/// Положить подсказку в объект `result` ответа — и только если там `error`.
///
/// Форма `{result, _meta}` задана обёртками `wrap_error` /
/// `wrap_with_meta_structural` (bsl-extension): инструмент кладёт свою ошибку
/// внутрь `result`. Успешные ответы и ответы иной формы не трогаем.
pub fn attach_stale_note(
    mut value: serde_json::Value,
    note: serde_json::Value,
) -> serde_json::Value {
    if !result_has_error(&value) {
        return value;
    }
    if let Some(obj) = value.get_mut("result").and_then(|v| v.as_object_mut()) {
        obj.insert("stale_index".to_string(), note);
    }
    value
}

/// Короткая подсказка о расхождении версий данных. Живёт рядом с `result`, а не
/// внутри него: собственные `hint` инструментов она не заменяет.
const DATA_VERSION_HINT: &str = "Индекс собран прежней версией сборщика: часть извлечённых \
фактов (символы, графы, структура объектов 1С) может отсутствовать, и пустой ответ не значит \
«в конфигурации этого нет». Версии и пояснение — в поле `data_version`; для локального репо там \
же готовая команда пересбора.";

/// Дописать пометку о расхождении версий данных в ответ инструмента.
///
/// Пометка ставится и на успешный, и на ошибочный ответ: инструменты, читающие
/// ИЗВЛЕЧЁННЫЕ факты (символы, графы, структуру объектов 1С), неполны в обоих
/// случаях, и «ничего не найдено» на устаревшей базе неотличимо от честного
/// нуля. На свежем индексе полей нет вовсе.
///
/// Существующая форма ошибки (`result.stale_index`) сохраняется ради
/// совместимости; рядом появляются `data_version_stale`, `data_version` и
/// `data_version_hint`.
pub(crate) async fn annotate_stale_index(
    value: serde_json::Value,
    pool: &std::sync::Arc<crate::storage::StoragePool>,
    root: Option<&std::path::Path>,
) -> serde_json::Value {
    let Ok(status) = pool.read_state(|s| s.data_version_status()).await else {
        return value;
    };
    let value = clear_data_version_annotation(value);
    if !status.stale {
        return value;
    }
    annotate_data_version(value, status, root)
}

/// Проставить пометку расхождения версий на готовом ответе инструмента.
/// Отдельная синхронная функция — её же зовут федеративный узел и группы
/// multi-repo, где своего пула под рукой нет.
pub fn annotate_data_version(
    mut value: serde_json::Value,
    status: crate::storage::DataVersionStatus,
    root: Option<&std::path::Path>,
) -> serde_json::Value {
    if value.get("content").is_some_and(|v| v.is_array()) {
        return map_response_payload(value, |payload| {
            annotate_data_version(payload, status, root)
        });
    }
    if !status.stale {
        return clear_data_version_annotation(value);
    }
    value = attach_stale_note(value, data_version_block(status, root));
    let block = data_version_block(status, root);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("data_version_stale".to_string(), serde_json::json!(true));
        obj.insert("data_version".to_string(), block);
        obj.insert(
            "data_version_hint".to_string(),
            serde_json::json!(DATA_VERSION_HINT),
        );
    }
    value
}

/// Снять прежнюю пометку расхождения версий данных (#33).
///
/// Кэшированный ответ мог быть построен на устаревшей базе: после пересбора
/// предупреждение обязано исчезнуть, поэтому перед повторной проверкой версии
/// поля снимаются. Совместимая форма `result.stale_index` снимается там же.
pub fn clear_data_version_annotation(mut value: serde_json::Value) -> serde_json::Value {
    if value.get("content").is_some_and(|v| v.is_array()) {
        return map_response_payload(value, clear_data_version_annotation);
    }
    if let Some(obj) = value.as_object_mut() {
        obj.remove("data_version_stale");
        obj.remove("data_version");
        obj.remove("data_version_hint");
        if let Some(res) = obj.get_mut("result").and_then(|v| v.as_object_mut()) {
            res.remove("stale_index");
        }
    }
    value
}

/// Обновить единственный payload и синхронно отразить его в обеих формах MCP.
pub(crate) fn map_response_payload(
    mut response: serde_json::Value,
    transform: impl FnOnce(serde_json::Value) -> serde_json::Value,
) -> serde_json::Value {
    if !response.get("content").is_some_and(|v| v.is_array()) {
        return transform(response);
    }
    let payload = response
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            response
                .get("content")?
                .as_array()?
                .iter()
                .find_map(|c| serde_json::from_str(c.get("text")?.as_str()?).ok())
        });
    let Some(payload) = payload else {
        return response;
    };
    let payload = transform(payload);
    if let Some(content) = response.get_mut("content").and_then(|v| v.as_array_mut()) {
        if let Some(text) = content.iter_mut().find(|c| c.get("text").is_some()) {
            text["text"] = serde_json::json!(payload.to_string());
        }
    }
    response["structuredContent"] = payload;
    response
}

pub const HINT_EMPTY_INDEX: &str = "В индексе этого репозитория 0 файлов.";

fn index_empty(storage: &crate::storage::Storage) -> Option<bool> {
    storage.has_indexed_files().ok().map(|has_files| !has_files)
}

/// Пуст ли индекс репо — служебным чтением пула, без очереди за занятыми
/// соединениями (для `health`).
async fn repo_index_empty(pool: &std::sync::Arc<crate::storage::StoragePool>) -> Option<bool> {
    pool.read_state(index_empty).await.ok().flatten()
}

/// Версия данных и пуст ли индекс репо — тем же служебным чтением.
async fn repo_index_state(
    pool: &std::sync::Arc<crate::storage::StoragePool>,
) -> anyhow::Result<(crate::storage::DataVersionStatus, Option<bool>)> {
    pool.read_state(|s| (s.data_version_status(), index_empty(s)))
        .await
}

/// Подсказка только для подтверждённого пустого индекса. Вызывается на промахе.
pub fn empty_index_hint(storage: &crate::storage::Storage) -> Option<&'static str> {
    (index_empty(storage) == Some(true)).then_some(HINT_EMPTY_INDEX)
}

fn list_files_empty_hint(storage: &crate::storage::Storage) -> &'static str {
    if index_empty(storage) == Some(true) {
        HINT_EMPTY_INDEX
    } else {
        HINT_LIST_FILES_EMPTY
    }
}

/// Статистика по одному репо: читает локальный SQLite. Для remote — паника
/// (диспатчер не должен сюда попадать). get_stats остаётся диагностическим:
/// возвращает данные даже если папка не Ready.
async fn local_stats(alias: &str, entry: &RepoEntry) -> serde_json::Value {
    let root = entry.local_root();
    let path_info = client::path_status_async(root).await.ok();
    let storage = match entry.storage_pool().get().await {
        Ok(s) => s,
        Err(e) => {
            return serde_json::json!({
                "repo": alias,
                "error": format!("storage pool: {}", e),
                "path": root.display().to_string(),
            });
        }
    };
    match storage.get_stats() {
        Ok(mut stats) => {
            stats.indexing_status = None;
            serde_json::json!({
                "repo": alias,
                "empty": stats.total_files == 0,
                "db": stats,
                "data_version": data_version_block(storage.data_version_status(), Some(root)),
                "path": root.display().to_string(),
                "daemon": path_info,
            })
        }
        Err(e) => serde_json::json!({
            "repo": alias,
            "error": format!("get_stats: {}", e),
            "path": root.display().to_string(),
        }),
    }
}

/// Запрос статистики у удалённого serve через `/federate/get_stats` с таймаутом.
async fn remote_stats(
    server: &CodeIndexServer,
    alias: &str,
    entry: &RepoEntry,
) -> serde_json::Value {
    use tokio::time::{timeout, Duration};

    let fut = crate::federation::dispatcher::dispatch_remote_value(
        &server.clients,
        &entry.ip,
        entry.port,
        "get_stats",
        serde_json::json!({ "repo": alias }),
    );
    let body = match timeout(Duration::from_secs(5), fut).await {
        Ok(b) => b,
        Err(_) => {
            return serde_json::json!({
                "repo": alias,
                "ip": entry.ip,
                "status": "unreachable",
                "error": "timeout 5s",
            });
        }
    };
    // Удалённый сервер отвечает строкой JSON (тот же формат, что local_stats).
    // Если парсинг падает — остаётся хотя бы raw для диагностики.
    serde_json::from_str::<serde_json::Value>(&body).unwrap_or_else(|_| {
        serde_json::json!({
            "repo": alias,
            "ip": entry.ip,
            "status": "parse_error",
            "raw": body,
        })
    })
}

/// Диспатч одного запроса по `repo` (с учётом is_local). Используется и через
/// MCP-tool, и через `/federate/get_stats` для конкретного алиаса.
pub async fn one_stats(
    server: &CodeIndexServer,
    alias: &str,
    entry: &RepoEntry,
) -> serde_json::Value {
    let mut value = if entry.is_local {
        local_stats(alias, entry).await
    } else {
        remote_stats(server, alias, entry).await
    };
    // Действующий список исключений — в КАЖДОЙ сводке, включая запрос по
    // одному `repo`: без него состав умолчаний и своих добавок выясняется
    // перебором каталогов (issue #23). Для remote-репо список приходит от
    // самого узла: свой встроенный набор подставлять туда нельзя — он затрёт
    // то, что оператор дописал в конфиге узла.
    if entry.is_local {
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "exclude_dirs".to_string(),
                serde_json::json!(effective_exclude_dirs(entry)),
            );
            // Список собран с диска СЕЙЧАС, а воркер демона применяет
            // конфигурацию, прочитанную при его старте: после правки
            // config.json расхождение возможно до `daemon reload`.
            // Пометка обязательна — иначе ответ выдаёт желаемое за
            // действующее (issue #23, комментарий про config.json).
            obj.insert(
                "exclude_dirs_note".to_string(),
                serde_json::json!(
                    "Список собран из встроенного набора и .code-index/config.json на диске сейчас; \
                     работающий воркер демона применил конфигурацию, прочитанную при его старте, \
                     поэтому после правки config.json вызовите 'code-index daemon reload'."
                ),
            );
        }
    }
    value
}

/// Действующий список исключений репозитория: встроенный набор плюс то, что
/// оператор дописал в его `.code-index/config.json`. Список дополняющий —
/// пользовательские имена не заменяют встроенные (`IndexConfig::is_excluded_dir`).
fn effective_exclude_dirs(entry: &RepoEntry) -> Vec<String> {
    let mut dirs: Vec<String> = crate::indexer::file_types::EXCLUDE_DIRS
        .iter()
        .map(|dir| (*dir).to_string())
        .collect();
    if entry.is_local {
        if let Ok(cfg) = crate::indexer::config::IndexConfig::load(entry.local_root()) {
            for dir in cfg.exclude_dirs {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

pub(crate) async fn stats_for_entry(
    server: &CodeIndexServer,
    alias: &str,
    entry: &RepoEntry,
) -> String {
    to_json(&one_stats(server, alias, entry).await)
}

/// Полная сводка: для одного `repo` или fan-out по всем подключённым.
pub async fn get_stats(server: &CodeIndexServer, repo: Option<String>) -> String {
    if let Some(alias) = repo {
        let entry = server.repos.load().get(&alias).cloned();
        return match entry {
            Some(entry) => stats_for_entry(server, &alias, &entry).await,
            None => format_unavailable(ToolUnavailable::UnknownRepo {
                message: crate::mcp::unknown_repo_message(&alias, &server.repo_aliases()),
            }),
        };
    }

    // Fan-out по всем репо. Параллельно через JoinSet, удалённые с таймаутом 5с.
    let mut set = tokio::task::JoinSet::new();
    let repos: Vec<_> = server
        .repos
        .load()
        .iter()
        .map(|(alias, entry)| (alias.clone(), entry.clone()))
        .collect();
    for (alias, entry) in repos {
        let server_clone = server.clone();
        set.spawn(async move { one_stats(&server_clone, &alias, &entry).await });
    }

    let mut all = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(v) => all.push(v),
            Err(e) => all.push(serde_json::json!({
                "status": "join_error",
                "error": e.to_string(),
            })),
        }
    }
    // JoinSet не сохраняет порядок — сортируем по `repo` для стабильности вывода.
    all.sort_by(|a, b| {
        let ka = a.get("repo").and_then(|v| v.as_str()).unwrap_or("");
        let kb = b.get("repo").and_then(|v| v.as_str()).unwrap_or("");
        ka.cmp(kb)
    });
    // Действующий список встроенных исключений — на верхнем уровне; у каждого
    // репозитория в `repos` он же дополнен его `.code-index/config.json`
    // (поле `exclude_dirs` внутри записи). Без этого состав умолчаний не
    // виден из `init`-конфига, и его выясняли перебором каталогов (issue #23).
    to_json(&serde_json::json!({
        "repos": all,
        "exclude_dirs": crate::indexer::file_types::EXCLUDE_DIRS,
    }))
}

pub async fn search_text(
    entry: &RepoEntry,
    query: String,
    window: impl Into<Window>,
    language: Option<String>,
    path_glob: Option<String>,
) -> String {
    bail_if_text_not_ready!(entry);
    search_text_ready(entry, query, window.into(), language, path_glob).await
}

async fn search_text_ready(
    entry: &RepoEntry,
    query: String,
    window: Window,
    language: Option<String>,
    path_glob: Option<String>,
) -> String {
    let storage = acquire_storage!(entry);
    bail_if_fts_building!(storage);
    let Window { limit, offset } = window;
    let want = limit.unwrap_or(20);
    let matcher = match path_glob.as_deref().map(build_path_matcher).transpose() {
        Ok(m) => m,
        Err(e) => return error_json(format_args!("path_glob: {e}")),
    };
    let found = match &matcher {
        Some(m) => {
            storage.search_text_in_path(&query, want, offset, language.as_deref(), &|path| {
                matches_with(m, path)
            })
        }
        None => storage.search_text_page(&query, want, offset, language.as_deref()),
    };
    match found {
        Ok((results, truncated)) => {
            let page = PageInfo::open(offset, results.len(), truncated);
            let deps: Vec<String> = results.iter().map(|(p, _)| p.clone()).collect();
            let items: Vec<serde_json::Value> = results
                .into_iter()
                .map(|(path, snippet)| serde_json::json!({ "path": path, "snippet": snippet }))
                .collect();
            let empty_hint = if items.is_empty() {
                under_mask(&storage, HINT_SEARCH_TEXT_EMPTY, path_glob.as_deref())
            } else {
                String::new()
            };
            let mut extra = search_extra(
                &storage,
                &empty_hint,
                false,
                items.len(),
                usize::MAX,
                items.len(),
            );
            extra = page.put_extra(with_truncated(extra, truncated, want));
            // #35: пометки производных файлов по исходным путям находок.
            extra = collect_derived_annotations(
                &storage,
                crate::storage::search_support::IndexedCategory::Text,
                deps.clone(),
            )
            .merge_into_extra(extra);
            wrap_with_meta_extra(&storage, &items, deps, extra)
        }
        Err(e) => error_json(format_args!("search_text: {e}")),
    }
}

pub async fn grep_body(
    entry: &RepoEntry,
    pattern: Option<String>,
    regex: Option<String>,
    language: Option<String>,
    window: impl Into<Window>,
    path_glob: Option<String>,
    context_lines: Option<usize>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry, path_glob.as_deref());
    // Если есть либо path_glob, либо context_lines — идём через grep_body_with_options
    // (он отдаёт флаг обрезки). Иначе старый grep_body для обратной совместимости с
    // CHANGELOG / тестами; там байтового потолка нет, поэтому truncated выводим из
    // того, что выборка упёрлась в limit.
    let ctx = context_lines.unwrap_or(0);
    let Window { limit, offset } = window.into();
    let want = limit.unwrap_or(30);
    // Проверяем отбор до чтения тел. Для пустого отбора LIMIT 0 оставляет
    // обычную валидацию pattern/regex и избавляет от прохода по телам.
    let no_files_selected =
        grep_body_selects_no_files(&storage, path_glob.as_deref(), language.as_deref());
    let scan_limit = if no_files_selected { 0 } else { want };
    let result = if path_glob.is_some() || ctx > 0 || offset > 0 {
        storage.grep_body_with_options(crate::storage::GrepBodyOptions {
            pattern: pattern.as_deref(),
            regex_pattern: regex.as_deref(),
            language: language.as_deref(),
            path_glob: path_glob.as_deref(),
            limit: scan_limit,
            offset,
            context_lines: ctx,
            max_total_bytes: GREP_TOTAL_BYTES_CAP,
        })
    } else {
        storage
            .grep_body(
                pattern.as_deref(),
                regex.as_deref(),
                language.as_deref(),
                // M-14: берём на одну находку больше потолка. Если лишняя пришла —
                // совпадений действительно больше и обрезка честная. Раньше признак
                // выводился из `len >= want` и срабатывал ложно, когда находок
                // оказалось ровно столько, сколько запросили.
                scan_limit.saturating_add(usize::from(!no_files_selected)),
            )
            .map(|mut r| {
                let truncated = r.len() > want;
                r.truncate(want);
                (r, truncated)
            })
    };
    match result {
        Ok((matches, truncated)) => {
            let deps: Vec<String> = matches.iter().map(|m| m.file_path.clone()).collect();
            let shown = matches.len();
            // Компактная выдача: значение files[path] — массив локаторных строк
            // "<name> (<kind>) L<start>-<end>: <строки>(+N)" (см. compact_body_matches).
            let files = compact_body_matches(&matches);
            let mut payload = serde_json::json!({
                "files": files,
                "shown": shown,
                "limit": want,
                "truncated": truncated,
            });
            if let Some(payload) = payload.as_object_mut() {
                PageInfo::open(offset, shown, truncated)
                    .oversize(want > 0)
                    .put(payload);
            }
            annotate_derived_files(
                &mut payload,
                &storage,
                crate::storage::search_support::IndexedCategory::Code,
                matches.iter().map(|m| m.file_path.clone()),
            );
            let declarative = (1..=DECLARATIVE_HINT_MAX_HITS)
                .contains(&shown)
                .then(|| {
                    let candidate = pattern.as_deref().or(regex.as_deref()).unwrap_or_default();
                    declarative_binding_hint(entry, &storage, candidate)
                })
                .flatten();
            let hint = if shown == 0 {
                let composite = pattern.as_deref().is_some_and(|p| p.contains('.'));
                Some(grep_body_no_matches_hint(
                    &storage,
                    entry.language.as_deref(),
                    no_files_selected,
                    composite,
                ))
            } else {
                declarative
            };
            wrap_with_meta_hint(&storage, &payload, deps, hint.as_deref())
        }
        Err(e) => error_json(format_args!("grep_body: {e}")),
    }
}

fn grep_body_selects_no_files(
    storage: &crate::storage::Storage,
    path_glob: Option<&str>,
    language: Option<&str>,
) -> bool {
    (path_glob.is_some() || language.is_some())
        && matches!(storage.has_files_matching(path_glob, language), Ok(false))
}

fn grep_body_no_matches_hint(
    storage: &crate::storage::Storage,
    repo_language: Option<&str>,
    no_files_selected: bool,
    composite: bool,
) -> String {
    if index_empty(storage) == Some(true) {
        return HINT_EMPTY_INDEX.to_owned();
    }
    if no_files_selected {
        return filter_hint("в индексе");
    }
    let mut hint = grep_body_empty_hint(repo_language).to_owned();
    if composite {
        hint.push_str(HINT_COMPOSITE_NAME);
    }
    hint
}

// ── Phase 1 tool-handlers ───────────────────────────────────────────────────

pub async fn stat_file(entry: &RepoEntry, path: String) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    let answer = stat_file_with(&storage, &path);
    match not_indexed_by_name(entry, &path) {
        Some(reason) => {
            let mut value: serde_json::Value = match serde_json::from_str(&answer) {
                Ok(value) => value,
                Err(_) => return answer,
            };
            if value["exists"] == false {
                value["hint"] = serde_json::json!(reason);
            }
            value.to_string()
        }
        None => answer,
    }
}

/// Почему файл с таким именем в индекс не попадает; `None` — по имени попадает.
/// Диск не проверяется: ответ зависит только от имени и настроек репозитория.
fn not_indexed_by_name(entry: &RepoEntry, path: &str) -> Option<String> {
    use crate::indexer::file_types::{categorize_file_in_repo, FileCategory};
    let name = std::path::Path::new(path);
    let extension = name.extension()?.to_str()?;
    let extra = entry
        .is_local
        .then(|| crate::indexer::config::IndexConfig::load(entry.local_root()).ok())
        .flatten()
        .map(|config| config.extra_text_extensions)
        .unwrap_or_default();
    if categorize_file_in_repo(name, entry.language.as_deref(), &extra) != FileCategory::Binary {
        return None;
    }
    // Опись выгрузки 1С пропускается по имени, а не по расширению.
    if categorize_file_in_repo(
        std::path::Path::new(&format!("x.{extension}")),
        entry.language.as_deref(),
        &extra,
    ) != FileCategory::Binary
    {
        return Some(format!(
            "Файл '{path}' в индекс не входит: он служебный. Переиндексация этого не изменит."
        ));
    }
    Some(format!(
        "Расширение '.{extension}' не индексируется, поэтому файла '{path}' нет в индексе. \
         Переиндексация этого не изменит. Чтобы искать в таких файлах как в тексте, добавьте \
         расширение в extra_text_extensions файла .code-index/config.json и вызовите \
         'code-index daemon reload'."
    ))
}

/// Заменить «не найден» на настоящую причину, если дело в имени файла.
fn explain_missing_file(entry: &RepoEntry, path: &str, answer: String) -> String {
    if !answer.starts_with("{\"error\"") {
        return answer;
    }
    match not_indexed_by_name(entry, path) {
        Some(reason) => serde_json::json!({
            "error": reason,
            "reason": "not_indexed_by_name",
        })
        .to_string(),
        None => answer,
    }
}

fn stat_file_with(storage: &crate::storage::Storage, path: &str) -> String {
    // stat_file намеренно НЕ заворачиваем в `_meta` — он non-cacheable по
    // policy (всегда быстрая прямая выборка, к тому же быстро меняется на
    // тонких операциях типа `oversize` после реиндексации). Прокси даже не
    // увидит этот ответ в кэше.
    match storage.stat_file_meta(path) {
        Ok(mut r) => {
            r.indexed_at = r.indexed_at.as_deref().map(indexed_at_utc);
            if !r.exists && index_empty(storage) == Some(true) {
                r.hint = Some(HINT_EMPTY_INDEX.to_owned());
            }
            to_json(&r)
        }
        Err(e) => serde_json::json!({"error": format!("stat_file: {e}")}).to_string(),
    }
}

pub async fn list_files(
    entry: &RepoEntry,
    pattern: Option<String>,
    path_prefix: Option<String>,
    language: Option<String>,
    window: impl Into<Window>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    list_files_with(&storage, pattern, path_prefix, language, window.into())
}

fn list_files_with(
    storage: &crate::storage::Storage,
    pattern: Option<String>,
    path_prefix: Option<String>,
    language: Option<String>,
    window: Window,
) -> String {
    let Window { limit, offset } = window;
    let want = limit.unwrap_or(LIST_FILES_DEFAULT_LIMIT);
    if let Some(scope_limit) = crate::storage::search_support::search_limit() {
        use crate::storage::search_support::{
            record_usage, remaining_budget, SearchBudget, SearchStop,
        };
        let want = want.min(scope_limit);
        return match storage.list_files_filtered_budgeted(
            pattern.as_deref(),
            path_prefix.as_deref(),
            language.as_deref(),
            want,
            remaining_budget(SearchBudget::multi_repo()),
        ) {
            Ok(mut result) => {
                record_usage(&result.usage);
                // Список обязан уместиться в предел ответа: соседняя машина
                // отклоняет ответ больше предела целиком (#196).
                let budget = crate::storage::search_support::search_response_bytes(usize::MAX);
                let mut bytes = 0usize;
                let fits = compact_listed_files(&result.files)
                    .iter()
                    .take_while(|line| {
                        bytes += line.to_string().len() + 1;
                        bytes <= budget
                    })
                    .count();
                let cut = fits < result.files.len();
                if cut {
                    result.files.truncate(fits);
                    result.complete = false;
                }
                let mut deps = result.usage.dependent_files.clone();
                deps.retain(|path| result.files.iter().any(|file| &file.path == path));
                let reason = match result.usage.stopped {
                    _ if cut => Some("response_bytes"),
                    Some(SearchStop::Matches) => Some("limit"),
                    Some(SearchStop::Cancelled) => Some("timeout"),
                    Some(_) => Some("scan_budget"),
                    None => None,
                };
                let mut extra = serde_json::json!({
                    "complete": result.complete,
                    "truncated": !result.complete,
                    "shown": result.files.len(),
                    "limit": want,
                    "reason": reason,
                    "search_usage": result.usage.to_json(),
                });
                if let Some(extra) = extra.as_object_mut() {
                    PageInfo::open(0, result.files.len(), !result.complete).put(extra);
                }
                if result.complete && result.files.is_empty() {
                    extra["hint"] = serde_json::json!(list_files_empty_hint(storage));
                }
                let listed = compact_listed_files(&result.files);
                let extra = collect_derived_annotations_any(storage, deps.clone())
                    .merge_into_extra(Some(extra));
                wrap_with_meta_extra(storage, &listed, deps, extra)
            }
            Err(e) => serde_json::json!({"error": format!("list_files: {e}")}).to_string(),
        };
    }
    match storage.list_files_filtered(
        pattern.as_deref(),
        path_prefix.as_deref(),
        language.as_deref(),
        want,
        offset,
    ) {
        Ok(r) => {
            let deps: Vec<String> = r.iter().map(|lf| lf.path.clone()).collect();
            crate::storage::search_support::record_usage(
                &crate::storage::search_support::SearchUsage {
                    files: r.len(),
                    matches: r.len(),
                    dependent_files: deps.clone(),
                    ..Default::default()
                },
            );
            // Компактная выдача: каждый файл — строка "path | lang | N lines | size"
            // (mtime не дублируем — он в _meta.file_mtimes).
            let listed = compact_listed_files(&r);
            // M-12: выборка упёрлась в свой потолок — значит список, возможно,
            // неполон. Узнаём, сколько файлов подходит под фильтры на самом деле,
            // и говорим об этом. Лишний проход по таблице делается ТОЛЬКО здесь:
            // если нашлось меньше потолка, ответ заведомо полон.
            let mut page = PageInfo::open(offset, r.len(), false);
            let extra = if r.len() >= want {
                let total = storage
                    .count_files_filtered(
                        pattern.as_deref(),
                        path_prefix.as_deref(),
                        language.as_deref(),
                    )
                    .unwrap_or(offset + r.len());
                page = PageInfo::of_total(offset, r.len(), total);
                page.has_more.then(|| {
                    serde_json::json!({
                        "truncated": true,
                        "total": total,
                        "shown": r.len(),
                        "limit": want,
                        // Подсказка в момент неверного пути: перебор списков ради
                        // подсчёта — самый дорогой из наблюдавшихся сценариев
                        // (замер 28.08.2026: 90 вызовов list_files подряд там,
                        // где ответ даёт один запрос с группировкой).
                        "hint": "Показаны первые файлы по алфавиту — это НЕ весь список. \
                                 Поднимите limit= либо сузьте pattern=/path_prefix=/language=. \
                                 Если считаете количество (сколько объектов какого вида, сколько \
                                 модулей или форм) — НЕ листайте страницы: в репозитории 1С это \
                                 один запрос bsl_sql с GROUP BY по metadata_objects / \
                                 metadata_modules / metadata_forms.",
                    })
                })
            } else if r.is_empty() {
                Some(serde_json::json!({ "hint": list_files_empty_hint(storage) }))
            } else {
                None
            };
            let extra = page.put_extra(extra);
            // #35: пометки производных файлов по исходным путям (и code-, и
            // text-файлы: list_files не делит их по категориям).
            let extra =
                collect_derived_annotations_any(storage, deps.clone()).merge_into_extra(extra);
            wrap_with_meta_extra(storage, &listed, deps, extra)
        }
        Err(e) => error_json(format_args!("list_files: {e}")),
    }
}

pub async fn read_file(
    entry: &RepoEntry,
    path: String,
    line_start: Option<usize>,
    line_end: Option<usize>,
) -> String {
    if let (start, Some(end)) = (line_start.unwrap_or(1), line_end) {
        if end < start {
            return serde_json::json!({
                "error": format!("read_file: line_end ({end}) не может быть меньше line_start ({start})")
            })
            .to_string();
        }
    }
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry);
    let path = match storage.resolve_user_path(&path) {
        Ok(Some(path)) => path,
        Ok(None) => path,
        Err(e) => return serde_json::json!({"error": format!("read_file: {e}")}).to_string(),
    };
    let soft_cap_bytes = if line_start.is_none() && line_end.is_none() {
        READ_FILE_WITHOUT_RANGE_CAP_BYTES
    } else {
        READ_FILE_SOFT_CAP_BYTES
    };
    match storage.read_file_text(
        &path,
        crate::storage::ReadFileOptions::new(
            line_start,
            line_end,
            READ_FILE_SOFT_CAP_LINES,
            soft_cap_bytes,
            READ_FILE_HARD_CAP_BYTES,
            // MCP-слой не знает per-repo лимит daemon'а; hint будет коротким.
            None,
        ),
    ) {
        Ok(Some(mut r)) => {
            r.indexed_at = indexed_at_utc(&r.indexed_at);
            if r.truncated {
                r.hint = Some(match r.hint.take() {
                    // Хранилище поясняет только строку длиннее предела ответа.
                    Some(cut) if line_start.is_none() && line_end.is_none() => {
                        format!("{cut} Больше отдаёт чтение с line_start=1 и line_end=1.")
                    }
                    Some(cut) => format!("{cut} Остаток строки read_file не отдаёт."),
                    None => "Содержимое усечено. Укажите line_start и line_end, чтобы прочитать \
                             нужные строки."
                        .into(),
                });
            }
            if r.hint.is_none() && crate::indexer::hasher::is_lossy(&r.content) {
                r.hint = Some(
                    "Файл не в UTF-8: вместо части символов в индексе стоит U+FFFD. Поиск по \
                     русскому тексту такого файла ничего не найдёт."
                        .into(),
                );
            }
            if r.hint.is_none() && line_start.is_some_and(|start| start > r.lines_total.max(1)) {
                r.hint = Some(format!(
                    "Строк с такими номерами нет: всего в файле — {}.",
                    r.lines_total
                ));
            }
            // Продолжение — со следующей строки. Строка длиннее предела ответа
            // пропускается, иначе чтение стояло бы на месте.
            let next = line_start.unwrap_or(1).max(1) + r.lines_returned.max(1);
            let extra = (r.truncated && next <= r.lines_total).then(|| {
                serde_json::json!({"page": {
                    "lines_shown": r.lines_returned,
                    "lines_total": r.lines_total,
                    "has_more": true,
                    "next_line": next,
                    "pin": {"line_start": next},
                }})
            });
            wrap_with_meta_extra(&storage, &r, vec![path], extra)
        }
        Ok(None) => explain_missing_file(
            entry,
            &path,
            serde_json::json!({"error": format!("Файл '{path}' не найден в индексе")}).to_string(),
        ),
        Err(e) => serde_json::json!({"error": format!("read_file: {e}")}).to_string(),
    }
}

/// Старые и новые записи SQLite используют UTC без суффикса зоны.
fn indexed_at_utc(value: &str) -> String {
    if let Some((date, time)) = value.split_once(' ') {
        let timestamp = format!("{date}T{time}Z");
        if timestamp.parse::<jiff::Timestamp>().is_ok() {
            return timestamp;
        }
    }
    value.to_owned()
}

fn grep_path_hint(
    hint: &mut Option<String>,
    glob: Option<&str>,
    category: &str,
    usage: &crate::storage::search_support::SearchUsage,
) {
    if glob.is_none() || usage.files != 0 || !usage.complete() {
        return;
    }
    // Искать было негде: совет по самому запросу здесь лишний (#183).
    *hint = Some(filter_hint(&format!("категории {category}")));
}

/// О размере файлов — только когда они в области поиска действительно пропущены:
/// общая фраза уводила в сторону (#23, #183).
fn with_oversize_note(hint: &str, oversize: usize) -> String {
    if oversize == 0 {
        return hint.to_owned();
    }
    format!(
        "{hint} Пропущено по размеру (содержимого в индексе нет): {oversize}. \
         Такие файлы читаются через get_function/grep_body."
    )
}

fn filter_hint(scope: &str) -> String {
    format!(
        "Фильтры path_glob/language не отобрали файлов {scope}. \
         Пути считаются от корня индекса. Проверьте их через list_files и используйте * или ** как wildcard; % обозначает буквальный знак."
    )
}

/// Поиск остановила находка больше предела ответа. В наборе репозиториев предел — лишь
/// доля общего, и одиночный вызов ту же находку отдаст.
fn oversize_match(usage: &crate::storage::search_support::SearchUsage) -> bool {
    use crate::storage::search_support::{search_limit, SearchStop};
    usage.stopped == Some(SearchStop::ResponseBytes) && search_limit().is_none()
}

pub async fn grep_text(
    entry: &RepoEntry,
    regex: String,
    path_glob: Option<String>,
    language: Option<String>,
    window: impl Into<Window>,
    context_lines: Option<usize>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry, path_glob.as_deref());
    let Window { limit, offset } = window.into();
    let want = limit.unwrap_or_else(|| {
        // Без path_glob и language full-scan может быть тяжёлым — занижаем default.
        if path_glob.is_none() && language.is_none() {
            GREP_TEXT_FULL_SCAN_DEFAULT_LIMIT
        } else {
            100
        }
    });
    match storage.grep_text_filtered_budgeted(
        &regex,
        path_glob.as_deref(),
        language.as_deref(),
        want,
        context_lines.unwrap_or(0),
        crate::storage::search_support::search_response_bytes(GREP_TOTAL_BYTES_CAP),
        crate::storage::search_support::SearchBudget::UNLIMITED,
        offset,
    ) {
        Ok((matches, truncated, unreadable, usage)) => {
            let mut deps = usage.dependent_files.clone();
            let shown = matches.len();
            // Компактная выдача: значение files[path] — плоский массив строк
            // "N: content" (см. compact_text_matches). Путь — один раз как ключ.
            let files = compact_text_matches(&matches);
            let mut payload = serde_json::json!({
                "files": files,
                "shown": shown,
                "limit": want,
                "truncated": truncated,
                "complete": usage.complete() && !truncated,
                "search_usage": usage.to_json(),
            });
            let page = PageInfo::open(offset, shown, truncated).oversize(oversize_match(&usage));
            if let Some(payload) = payload.as_object_mut() {
                page.put(payload);
            }
            annotate_unreadable(&mut payload, unreadable);
            annotate_derived_files(
                &mut payload,
                &storage,
                crate::storage::search_support::IndexedCategory::Text,
                matches.iter().map(|m| m.path.clone()),
            );
            let mut hint = if shown == 0 {
                Some(empty_line_hint(HINT_GREP_TEXT_EMPTY.to_string(), &regex))
            } else {
                None
            };
            let mut other = None;
            let empty = shown == 0 && usage.files == 0 && index_empty(&storage) == Some(true);
            if empty {
                hint = Some(HINT_EMPTY_INDEX.to_owned());
            } else if shown == 0 {
                // #31: ноль в text-категории не значит ноль в индексе — один
                // ограниченный проход по code-файлам тем же шаблоном.
                if let Some(probe) = probe_other_category(
                    &storage,
                    crate::storage::search_support::IndexedCategory::Text,
                    &regex,
                    path_glob.as_deref(),
                    language.as_deref(),
                    &mut deps,
                ) {
                    hint = Some(match hint.take() {
                        Some(h) => format!("{} {}", h, other_category_hint(&probe)),
                        None => other_category_hint(&probe),
                    });
                    other = Some(probe);
                }
            }
            if !empty {
                grep_path_hint(&mut hint, path_glob.as_deref(), "text", &usage);
            }
            let mut extra = serde_json::Map::new();
            if let Some(h) = hint {
                extra.insert("hint".to_string(), serde_json::json!(h));
            }
            if let Some(p) = other {
                extra.insert("other_category".to_string(), p);
            }
            let extra = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));
            wrap_with_meta_extra(&storage, &payload, deps, extra)
        }
        Err(e) => serde_json::json!({"error": format!("grep_text: {e:#}")}).to_string(),
    }
}

// ── Компактная сборка выдачи grep_*/list_files (строки вместо объектов) ──
//
// Структурный JSON-оверхед (повторяющиеся ключи line/content на каждом из
// тысяч совпадений) — основная статья расхода токенов. Здесь находки
// сворачиваются в плоские строки "N: content", сгруппированные по файлу. `_meta`
// (dependent_files/file_mtimes) собирается отдельно в wrap_with_meta_* и не затрагивается.

/// grep_code/grep_text: значение files[path] — плоский, отсортированный по номеру
/// строки, дедуплицированный массив строк "N: content". Совпадения и их контекст
/// сливаются; строка-совпадение перекрывает context-строку с тем же номером.
fn compact_text_matches(
    matches: &[crate::storage::models::GrepTextMatch],
) -> serde_json::Map<String, serde_json::Value> {
    use std::collections::BTreeMap;
    let mut acc: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
    for m in matches {
        let lines = acc.entry(m.path.clone()).or_default();
        lines.insert(m.line, m.content.clone());
        for c in &m.context {
            lines.entry(c.line).or_insert_with(|| c.content.clone());
        }
    }
    acc.into_iter()
        .map(|(path, lines)| {
            let arr: Vec<serde_json::Value> = lines
                .into_iter()
                .map(|(n, c)| serde_json::Value::String(format!("{}: {}", n, c)))
                .collect();
            (path, serde_json::Value::Array(arr))
        })
        .collect()
}

/// grep_body: значение files[path] — массив строк, по одной на функцию/класс:
/// "<name> (<kind>) L<start>-<end>: <строки-совпадения>(+N)". При context_lines>0
/// строки контекста "N: content" дописываются следом (локаторная строка
/// самоидентифицируется по "(function)"/"(class)").
fn compact_body_matches(
    matches: &[crate::storage::models::GrepBodyMatch],
) -> serde_json::Map<String, serde_json::Value> {
    use std::collections::BTreeMap;
    let mut acc: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for m in matches {
        let mut mls: String = m
            .match_lines
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        if let Some(total) = m.match_count {
            mls.push_str(&format!(
                " (+{})",
                total.saturating_sub(m.match_lines.len())
            ));
        }
        let locator = format!(
            "{} ({}) L{}-{}: {}",
            m.name, m.kind, m.line_start, m.line_end, mls
        );
        let arr = acc.entry(m.file_path.clone()).or_default();
        arr.push(serde_json::Value::String(locator));
        for c in &m.context {
            arr.push(serde_json::Value::String(format!(
                "{}: {}",
                c.line, c.content
            )));
        }
    }
    acc.into_iter()
        .map(|(path, arr)| (path, serde_json::Value::Array(arr)))
        .collect()
}

/// list_files: каждый файл — строка "<path> | <lang> | <N> lines | <size>".
/// mtime НЕ включаем — он уже в _meta.file_mtimes (дублировать = лишние токены).
fn compact_listed_files(files: &[crate::storage::models::ListedFile]) -> Vec<serde_json::Value> {
    files
        .iter()
        .map(|lf| {
            let size = lf
                .size
                .map(|s| s.to_string())
                .unwrap_or_else(|| "?".to_string());
            serde_json::Value::String(format!(
                "{} | {} | {} lines | {}",
                lf.path, lf.language, lf.lines_total, size
            ))
        })
        .collect()
}

/// grep_code (Phase 2, v0.8.0): regex-поиск по содержимому **code-файлов** через
/// `file_contents` (zstd). Закрывает слепые зоны `grep_body` (ищет только в телах
/// функций/классов): module-level код, имена символов как идентификаторы,
/// комментарии вне тел, макросы, use-импорты. Файлы с `oversize=true` пропускаются —
/// для них нет content в индексе, нужно увеличить `max_code_file_size_bytes` либо
/// читать с диска.
pub async fn grep_code(
    entry: &RepoEntry,
    regex: String,
    path_glob: Option<String>,
    language: Option<String>,
    window: impl Into<Window>,
    context_lines: Option<usize>,
    empty_hint: Option<String>,
) -> String {
    bail_if_text_not_ready!(entry);
    let storage = acquire_storage!(entry, path_glob.as_deref());
    let Window { limit, offset } = window.into();
    let want = limit.unwrap_or(GREP_CODE_DEFAULT_LIMIT);
    match storage.grep_code_filtered_budgeted(
        &regex,
        path_glob.as_deref(),
        language.as_deref(),
        want,
        context_lines.unwrap_or(0),
        crate::storage::search_support::search_response_bytes(GREP_TOTAL_BYTES_CAP),
        crate::storage::search_support::SearchBudget::UNLIMITED,
        offset,
    ) {
        Ok((matches, truncated, unreadable, usage)) => {
            let mut deps = usage.dependent_files.clone();
            let shown = matches.len();
            // Компактная выдача: значение files[path] — плоский массив строк
            // "N: content" (см. compact_text_matches). Путь — один раз как ключ.
            let files = compact_text_matches(&matches);
            let mut payload = serde_json::json!({
                "files": files,
                "shown": shown,
                "limit": want,
                "truncated": truncated,
                "complete": usage.complete() && !truncated,
                "search_usage": usage.to_json(),
            });
            let page = PageInfo::open(offset, shown, truncated).oversize(oversize_match(&usage));
            if let Some(payload) = payload.as_object_mut() {
                page.put(payload);
            }
            annotate_unreadable(&mut payload, unreadable);
            annotate_derived_files(
                &mut payload,
                &storage,
                crate::storage::search_support::IndexedCategory::Code,
                matches.iter().map(|m| m.path.clone()),
            );
            let declarative = (1..=DECLARATIVE_HINT_MAX_HITS)
                .contains(&shown)
                .then(|| declarative_binding_hint(entry, &storage, &regex))
                .flatten();
            let hint = if shown == 0 {
                let base = empty_hint
                    .as_deref()
                    .unwrap_or_else(|| grep_code_empty_hint(entry.language.as_deref()));
                Some(empty_line_hint(
                    with_oversize_note(base, usage.oversize),
                    &regex,
                ))
            } else {
                let skipped = (usage.oversize > 0)
                    .then(|| with_oversize_note("Список может быть неполным.", usage.oversize));
                match (declarative, skipped) {
                    (Some(a), Some(b)) => Some(format!("{a} {b}")),
                    (a, b) => a.or(b),
                }
            };
            let mut hint = hint;
            let mut other = None;
            let empty = shown == 0 && usage.files == 0 && index_empty(&storage) == Some(true);
            if empty {
                hint = Some(HINT_EMPTY_INDEX.to_owned());
            } else if shown == 0 {
                // #31: ноль в code-категории не значит ноль в индексе — один
                // ограниченный проход по text-файлам тем же шаблоном.
                if let Some(probe) = probe_other_category(
                    &storage,
                    crate::storage::search_support::IndexedCategory::Code,
                    &regex,
                    path_glob.as_deref(),
                    language.as_deref(),
                    &mut deps,
                ) {
                    hint = Some(match hint.take() {
                        Some(h) => format!("{} {}", h, other_category_hint(&probe)),
                        None => other_category_hint(&probe),
                    });
                    other = Some(probe);
                }
            }
            if !empty {
                grep_path_hint(&mut hint, path_glob.as_deref(), "code", &usage);
            }
            if usage.trigram_prefilter {
                // A file outside the candidate set can gain a match on edit.
                // Empty file dependencies use the existing repo-wide invalidation.
                deps.clear();
            }
            let mut extra = serde_json::Map::new();
            if let Some(h) = hint {
                extra.insert("hint".to_string(), serde_json::json!(h));
            }
            if let Some(p) = other {
                extra.insert("other_category".to_string(), p);
            }
            let extra = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));
            wrap_with_meta_extra(&storage, &payload, deps, extra)
        }
        Err(e) => serde_json::json!({"error": format!("grep_code: {e:#}")}).to_string(),
    }
}

/// Дополнительный проход по ПРОТИВОПОЛОЖНОЙ категории (#31).
///
/// `grep_code` не видит text-файлы (`text_contents`), `grep_text` — code
/// (`file_contents`), поэтому ноль в своей категории не означает нуля в
/// индексе. Проход идёт через ТУ ЖЕ реализацию хранилища (не через повторный
/// вызов MCP-инструмента) и ограничен [`SearchBudget::other_category`]:
/// 256 файлов, 8 MiB сжатых и 8 MiB распакованных данных, 20 строк.
///
/// `None` — полный ноль в обеих категориях: поля `other_category` в ответе не
/// появляется вовсе.
fn probe_other_category(
    storage: &crate::storage::Storage,
    main: crate::storage::search_support::IndexedCategory,
    regex: &str,
    path_glob: Option<&str>,
    language: Option<&str>,
    deps: &mut Vec<String>,
) -> Option<serde_json::Value> {
    use crate::storage::search_support::{IndexedCategory, SearchBudget};
    let (other, tool) = match main {
        IndexedCategory::Code => (IndexedCategory::Text, "grep_text"),
        IndexedCategory::Text => (IndexedCategory::Code, "grep_code"),
    };
    let budget = SearchBudget::other_category();
    let run = match other {
        IndexedCategory::Code => storage.grep_code_filtered_budgeted(
            regex,
            path_glob,
            language,
            budget.max_matches,
            0,
            budget.max_uncompressed_bytes,
            budget,
            0,
        ),
        IndexedCategory::Text => storage.grep_text_filtered_budgeted(
            regex,
            path_glob,
            language,
            budget.max_matches,
            0,
            budget.max_uncompressed_bytes,
            budget,
            0,
        ),
    };
    // Невалидный regex уже отвергнут основным поиском — здесь молча выходим.
    let (matches, truncated, unreadable, usage) = match run {
        Ok(run) => run,
        Err(error) => {
            deps.extend(crate::storage::search_support::current_usage().dependent_files);
            return Some(serde_json::json!({
                "category": other.as_str(), "tool": tool, "matched": 0,
                "complete": false, "stop_reason": "storage_error", "reason": error.to_string(),
            }));
        }
    };
    deps.extend(usage.dependent_files.iter().cloned());
    let matched = matches.len();
    // Полнота: обход дошёл до конца, обрезки по limit/байтам не было,
    // непрочитанных файлов нет.
    let complete = usage.complete() && !truncated && unreadable == 0;
    if matched == 0 && complete {
        return None;
    }
    Some(serde_json::json!({
        "category": other.as_str(),
        "tool": tool,
        "matched": matched,
        // При complete=false `matched` — только НИЖНЯЯ ГРАНИЦА.
        "lower_bound_only": !complete,
        "complete": complete,
        "stop_reason": usage.reason(),
        "truncated": truncated,
        "files_unreadable": unreadable,
        "files_oversize": usage.oversize,
    }))
}

/// Понятная подсказка к дополнительному проходу (#31). Существующие подсказки
/// инструмента она ДОПИСЫВАЕТ, а не заменяет.
fn other_category_hint(probe: &serde_json::Value) -> String {
    let tool = probe
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("grep_code");
    let matched = probe.get("matched").and_then(|v| v.as_u64()).unwrap_or(0);
    let complete = probe
        .get("complete")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reason = probe
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("budget");
    if matched == 0 {
        format!(
            "В противоположной категории тоже пусто, но проход по ней остановлен досрочно ({}) — эта \
             область проверена НЕ ДО КОНЦА, и ноль здесь не означает отсутствия совпадений. Сузьте \
             path_glob/language и повторите вызов с {}.",
            reason, tool
        )
    } else if complete {
        format!(
            "В текущей категории совпадений нет, но в ДРУГОЙ категории их {} — тот же шаблон ищется \
             инструментом {} (те же regex/path_glob/language). Подробности — в поле other_category.",
            matched, tool
        )
    } else {
        format!(
            "В текущей категории совпадений нет; в ДРУГОЙ категории найдено не меньше {} (проход \
             остановлен: {}), то есть это НИЖНЯЯ ГРАНИЦА. Повторите вызов с {}.",
            matched, reason, tool
        )
    }
}

/// Дописать в ответ поиска признак непрочитанных файлов. Молчаливый пропуск
/// битого/не-UTF-8 содержимого делал неполную выдачу неотличимой от честного
/// «ничего не найдено» — при нуле пропусков поле не появляется вовсе.
fn annotate_unreadable(payload: &mut serde_json::Value, unreadable: usize) {
    if unreadable == 0 {
        return;
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "files_unreadable".to_string(),
            serde_json::json!(unreadable),
        );
        obj.insert(
            "files_unreadable_hint".to_string(),
            serde_json::json!(format!(
                "{} файл(ов) не прочитано (повреждённое или не-UTF-8 содержимое) — \
                 результат НЕПОЛНЫЙ. Пустой ответ здесь не означает «совпадений нет».",
                unreadable
            )),
        );
    }
}

/// Пометки производных файлов по ИСХОДНЫМ путям находок (#35).
///
/// Признак ставится по явной фразе в начальном блоке комментариев и только по
/// индексированному содержимому (`file_contents`/`text_contents`): имя файла,
/// одиночное слово `derived`, строковый литерал и глубокий комментарий
/// признаком не являются. Непроверенная шапка даёт `derived_status: "unknown"`
/// с причиной — ложного `derived: false` не бывает.
///
/// Бюджет проверки шапок (100 путей, 256 KiB текста) — на ОДИН ответ; в
/// multi-repo он общий, поэтому `probe` можно передать снаружи.
fn annotate_derived_files(
    payload: &mut serde_json::Value,
    storage: &crate::storage::Storage,
    category: crate::storage::search_support::IndexedCategory,
    paths: impl IntoIterator<Item = String>,
) {
    let ann = collect_derived_annotations(storage, category, paths);
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    ann.apply_to(obj);
}

/// Собранные пометки производных файлов — до размещения в ответе.
struct DerivedAnnotations {
    annotations: serde_json::Map<String, serde_json::Value>,
    hint: Option<String>,
    incomplete: Option<serde_json::Value>,
}

impl DerivedAnnotations {
    fn from_probe(probe: &crate::storage::search_support::HeaderProbe) -> Self {
        let annotations = probe.annotations();
        let derived: Vec<String> = annotations
            .iter()
            .filter(|(_, v)| v.get("derived").and_then(|d| d.as_bool()) == Some(true))
            .map(|(p, _)| p.clone())
            .collect();
        // Подсказка — только для ПОДТВЕРЖДЁННЫХ производных файлов: правки в
        // них теряются при перегенерации.
        let hint = (!derived.is_empty()).then(|| {
            format!(
                "Файлы помечены как ПРОИЗВОДНЫЕ (явная фраза в шапке — «не редактировать»/\
                 DO NOT EDIT/auto-generated): {}. Правки в них будут потеряны при перегенерации.",
                derived.join(", ")
            )
        });
        // Неполнота проверки шапок обозначается ОТДЕЛЬНО от подтверждённой
        // производности: иначе «шапку не прочитали» читалось бы как «файл свой».
        let incomplete = probe.incomplete().then(|| probe.incomplete_summary());
        Self {
            annotations,
            hint,
            incomplete,
        }
    }

    /// Разместить пометки в объекте ответа (payload).
    fn apply_to(&self, obj: &mut serde_json::Map<String, serde_json::Value>) {
        if !self.annotations.is_empty() {
            obj.insert(
                "file_annotations".to_string(),
                serde_json::Value::Object(self.annotations.clone()),
            );
        }
        if let Some(hint) = &self.hint {
            obj.insert("file_annotations_hint".to_string(), serde_json::json!(hint));
        }
        if let Some(summary) = &self.incomplete {
            obj.insert("file_annotations_incomplete".to_string(), summary.clone());
        }
    }

    /// Дописать пометки в `extra` ответа, форма которого — массив, а не объект
    /// (search_function/search_class/search_text/list_files).
    fn merge_into_extra(self, extra: Option<serde_json::Value>) -> Option<serde_json::Value> {
        let mut map = match extra {
            Some(serde_json::Value::Object(m)) => m,
            Some(other) => {
                let mut m = serde_json::Map::new();
                m.insert("extra".to_string(), other);
                m
            }
            None => serde_json::Map::new(),
        };
        self.apply_to(&mut map);
        (!map.is_empty()).then_some(serde_json::Value::Object(map))
    }
}

/// Only mark confirmed absences among paths returned by the local index.
fn annotate_missing(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    entry: &RepoEntry,
    paths: &[String],
) {
    let Some(root) = entry.root_path.as_deref() else {
        return;
    };
    if !root.is_dir() {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths.iter().filter(|path| seen.insert(path.as_str())) {
        let rel = std::path::Path::new(path);
        if !rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        if matches!(root.join(rel).try_exists(), Ok(false)) {
            let notes = obj
                .entry("file_annotations")
                .or_insert_with(|| serde_json::json!({}));
            notes[path.as_str()]["missing_on_disk"] = serde_json::json!(true);
        }
    }
}

fn collect_derived_annotations(
    storage: &crate::storage::Storage,
    category: crate::storage::search_support::IndexedCategory,
    paths: impl IntoIterator<Item = String>,
) -> DerivedAnnotations {
    use crate::storage::search_support::HeaderProbe;
    let mut probe = HeaderProbe::new();
    for path in paths {
        let _ = probe.probe(storage.conn(), category, &path);
    }
    DerivedAnnotations::from_probe(&probe)
}

/// То же для смешанного списка (list_files: и code-, и text-файлы).
fn collect_derived_annotations_any(
    storage: &crate::storage::Storage,
    paths: impl IntoIterator<Item = String>,
) -> DerivedAnnotations {
    use crate::storage::search_support::HeaderProbe;
    let mut probe = HeaderProbe::new();
    for path in paths {
        let _ = probe.probe_any(storage.conn(), &path);
    }
    DerivedAnnotations::from_probe(&probe)
}

/// Предупреждение о секциях daemon.toml, пропущенных при `serve --path` (issue #108).
fn with_config_warning(
    mut response: serde_json::Value,
    warning: Option<&str>,
) -> serde_json::Value {
    if let (Some(warning), Some(mcp)) = (
        warning,
        response.get_mut("mcp").and_then(|m| m.as_object_mut()),
    ) {
        mcp.insert("config_warning".into(), warning.into());
    }
    response
}

/// Живость MCP + демон по каждому репо.
pub async fn health(server: &CodeIndexServer, brief: bool) -> String {
    let add_config_warning = |response: serde_json::Value| {
        to_json(&with_config_warning(response, server.serve_config_warning))
    };
    let daemon = client::health().await.ok();
    let update = daemon.as_ref().and_then(|health| health.update.as_ref());
    // Свежий ответ демона заодно обновляет снимок напоминаний о выпуске.
    match &daemon {
        Some(_) => server.update_notices.observe(update),
        None => server.update_notices.clear(),
    }
    if brief {
        let repos = server.repos.load_full();
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        let mut empty_repos = 0;
        for entry in repos.values() {
            let status = match (&daemon, entry.root_path.as_deref()) {
                (_, None) => "remote".into(),
                (None, Some(_)) => "unknown".into(),
                (Some(daemon), Some(root)) => {
                    use crate::daemon_core::server::matching_tracked_path;
                    let path =
                        matching_tracked_path(&root.to_string_lossy(), &daemon.paths, |row| {
                            &row.path
                        });
                    let status = path.map_or(PathStatus::NotStarted, |row| row.status);
                    if status == PathStatus::Ready {
                        let empty = repo_index_empty(entry.storage_pool()).await;
                        empty_repos += usize::from(empty == Some(true));
                    }
                    serde_json::to_value(status)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".into())
                }
            };
            *counts.entry(status).or_default() += 1;
        }
        let mut obj = serde_json::json!({
            "mcp": {"status": "ok", "version": env!("CARGO_PKG_VERSION")},
            "daemon": {"status": if daemon.is_some() { "online" } else { "offline" }},
            "repos_summary": {"total": repos.len(), "by_status": counts, "empty": empty_repos},
        });
        if let Some(update) = update {
            obj["update"] = serde_json::json!(update);
        }
        return add_config_warning(obj);
    }
    let daemon_info = client::runtime_info();
    let config_reload = server
        .config_reload
        .load_full()
        .map(|result| serde_json::to_value(result.as_ref()).unwrap_or(serde_json::Value::Null));
    let repo_entries: Vec<_> = server
        .repos
        .load()
        .iter()
        .map(|(alias, entry)| (alias.clone(), entry.clone()))
        .collect();
    let repo_aliases: Vec<_> = repo_entries
        .iter()
        .map(|(alias, _)| alias.clone())
        .collect();

    // Сводка по репо: для local — статус пути у демона; для remote —
    // короткая запись без HTTP-ping (ping вне rc6).
    let mut repos = Vec::new();
    for (alias, entry) in repo_entries {
        if !entry.is_local {
            repos.push(serde_json::json!({
                "repo": alias,
                "ip": entry.ip,
                "kind": "remote",
            }));
            continue;
        }
        let root = entry.local_root();
        let path_status = match client::path_status_async(root).await {
            Ok(s) => serde_json::to_value(s).unwrap_or(serde_json::Value::Null),
            Err(e) => serde_json::json!({ "error": e.to_string() }),
        };
        // Состояние может не прочитаться (БД недоступна) — тогда поля
        // опускаются: сводка живости важна целиком, и номер версии её не ломает.
        let mut repo_obj = serde_json::json!({
            "repo": alias,
            "root_path": root.display().to_string(),
            "path_status": path_status,
        });
        let state = repo_index_state(entry.storage_pool()).await;
        if let Ok((status, empty)) = state {
            repo_obj["data_version"] = data_version_block(status, Some(root));
            if let Some(target_version) =
                update.and_then(|status| status.target_index_data_version())
            {
                repo_obj["update_reindex_required"] =
                    serde_json::json!(status.built < target_version);
            }
            if let Some(empty) = empty {
                repo_obj["empty"] = serde_json::json!(empty);
            }
        }
        repos.push(repo_obj);
    }

    let daemon_health = match daemon_info {
        Some(_) => serde_json::json!({ "status": "online" }),
        None => serde_json::json!({
            "status": "offline",
            "message": client::daemon_unavailable_hint(),
        }),
    };

    let mut obj = serde_json::json!({
        "mcp": {
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "repos": repo_aliases,
        },
        "daemon": daemon_health,
        "repos": repos,
        "config_reload": config_reload,
        "aliases_note": super::REPO_ALIASES_NOTE,
    });
    if let Some(update) = update {
        obj["update"] = serde_json::json!(update);
    }
    add_config_warning(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{PoolConfig, Storage, StoragePool};
    use std::time::{Duration, Instant};

    fn list_files_fixture(
        count: usize,
        expire: bool,
    ) -> (Storage, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let storage = Storage::open_in_memory().unwrap();
        for i in 0..count {
            storage
                .upsert_file(&crate::storage::models::FileRecord {
                    id: None,
                    path: format!("/src/{i:05}.rs"),
                    content_hash: format!("{i}"),
                    language: "rust".into(),
                    lines_total: 1,
                    indexed_at: "2026-11-15".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap();
        }
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        storage
            .conn()
            .create_scalar_function(
                "unicode_nfc",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |ctx| {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 && expire {
                        crate::storage::search_support::expire_search_deadline_for_test();
                    }
                    ctx.get::<String>(0)
                },
            )
            .unwrap();
        (storage, count)
    }

    fn listed_value(storage: &Storage, pattern: &str, limit: usize) -> serde_json::Value {
        serde_json::from_str(&list_files_with(
            storage,
            Some(pattern.into()),
            None,
            None,
            Some(limit).into(),
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn bounded_list_files_never_counts_all_matches() {
        use crate::storage::search_support::{search_scope, single_search_scope, SearchBudget};
        use std::sync::atomic::Ordering;
        let (storage, count) = list_files_fixture(4100, false);
        let (bounded, usage) = search_scope(
            SearchBudget::multi_repo(),
            Duration::from_secs(30),
            1,
            async { listed_value(&storage, "*.rs", 1) },
        )
        .await;
        assert_eq!(usage.files, 1);
        assert_eq!(usage.matches, 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(bounded["complete"], false);
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["reason"], "limit");
        assert!(bounded.get("total").is_none());
        count.store(0, Ordering::SeqCst);
        let single = single_search_scope(None, async { listed_value(&storage, "*.rs", 1) }).await;
        assert_eq!(single["total"], 4100);
        assert!(count.load(Ordering::SeqCst) > 4100);
    }

    #[tokio::test]
    async fn bounded_list_files_shares_candidate_budget_between_repositories() {
        use crate::storage::search_support::{search_scope, SearchBudget};
        use std::sync::atomic::Ordering;
        let (first, first_count) = list_files_fixture(3, false);
        let (second, second_count) = list_files_fixture(10, false);
        let budget = SearchBudget::new(5, usize::MAX, usize::MAX, usize::MAX);
        let ((one, two, three), usage) = search_scope(budget, Duration::from_secs(30), 10, async {
            (
                listed_value(&first, "*.missing", 10),
                listed_value(&second, "*00009.rs", 10),
                listed_value(&second, "*.rs", 10),
            )
        })
        .await;
        assert_eq!(one["complete"], true);
        assert_eq!(one["hint"], HINT_LIST_FILES_EMPTY);
        assert_eq!(two["complete"], false);
        assert_eq!(two["truncated"], true);
        assert_eq!(two["reason"], "scan_budget");
        assert!(two.get("hint").is_none());
        assert_eq!(three["search_usage"]["files"], 0);
        assert_eq!(usage.files, 5);
        assert_eq!(first_count.load(Ordering::SeqCst), 3);
        assert_eq!(second_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn bounded_list_files_small_result_and_deadlines() {
        use crate::storage::search_support::{search_scope, SearchBudget};
        use std::sync::atomic::Ordering;
        let (storage, count) = list_files_fixture(2, false);
        let (small, usage) = search_scope(
            SearchBudget::multi_repo(),
            Duration::from_secs(30),
            10,
            async { listed_value(&storage, "*.rs", 10) },
        )
        .await;
        assert_eq!(small["complete"], true);
        assert_eq!(small["truncated"], false);
        assert_eq!(small["shown"], 2);
        assert_eq!(usage.files, 2);
        count.store(0, Ordering::SeqCst);
        let (expired, usage) =
            search_scope(SearchBudget::multi_repo(), Duration::ZERO, 10, async {
                listed_value(&storage, "*.rs", 10)
            })
            .await;
        assert_eq!(usage.files, 0);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(expired["reason"], "timeout");
        assert!(expired.get("hint").is_none());
        let (storage, count) = list_files_fixture(10, true);
        let (during, usage) = search_scope(
            SearchBudget::multi_repo(),
            Duration::from_secs(30),
            10,
            async { listed_value(&storage, "*.rs", 10) },
        )
        .await;
        assert_eq!(usage.files, 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(during["reason"], "timeout");
        assert!(during.get("hint").is_none());
    }

    /// Ожидание пачки включается только для `ReindexingBatch` и только пока не
    /// исчерпан предел: иначе serve задерживал бы ответ впустую.
    #[test]
    fn should_wait_for_batch_only_reindexing_batch_within_limit() {
        let limit = Duration::from_millis(2000);
        assert!(should_wait_for_batch(
            &PathStatus::ReindexingBatch,
            Duration::from_millis(0),
            limit
        ));
        assert!(should_wait_for_batch(
            &PathStatus::ReindexingBatch,
            Duration::from_millis(1999),
            limit
        ));
        // Предел исчерпан → прежний ответ «Применяется батч изменений».
        assert!(!should_wait_for_batch(
            &PathStatus::ReindexingBatch,
            limit,
            limit
        ));
        assert!(!should_wait_for_batch(
            &PathStatus::ReindexingBatch,
            Duration::from_millis(5000),
            limit
        ));
    }

    /// Первичная индексация идёт минутами — её не ждём; прочие статусы тоже
    /// обрабатываются сразу, как раньше.
    #[test]
    fn should_wait_for_batch_skips_other_statuses() {
        let limit = Duration::from_millis(2000);
        let waited = Duration::from_millis(10);
        for status in [
            PathStatus::InitialIndexing,
            PathStatus::Ready,
            PathStatus::Error,
            PathStatus::NotStarted,
        ] {
            assert!(
                !should_wait_for_batch(&status, waited, limit),
                "ожидание не для {status:?}"
            );
        }
    }

    /// `batch_wait_ms = 0` — ожидание выключено: один запрос статуса, как раньше.
    #[test]
    fn should_wait_for_batch_zero_limit_never_waits() {
        assert!(!should_wait_for_batch(
            &PathStatus::ReindexingBatch,
            Duration::from_millis(0),
            Duration::from_millis(0)
        ));
    }

    #[test]
    fn should_wait_for_batch_waits_for_extras() {
        let limit = Duration::from_millis(2000);
        assert!(should_wait_for_batch(
            &PathStatus::ReindexingExtras,
            Duration::from_millis(1999),
            limit
        ));
        assert!(!should_wait_for_batch(
            &PathStatus::ReindexingExtras,
            limit,
            limit
        ));
    }

    #[test]
    fn should_wait_for_text_skips_extras() {
        let limit = Duration::from_millis(2000);
        let waited = Duration::from_millis(10);
        assert!(should_wait_for_text(
            &PathStatus::ReindexingBatch,
            waited,
            limit
        ));
        assert!(!should_wait_for_text(
            &PathStatus::ReindexingBatch,
            limit,
            limit
        ));
        for status in [
            PathStatus::ReindexingExtras,
            PathStatus::Ready,
            PathStatus::InitialIndexing,
            PathStatus::Error,
            PathStatus::NotStarted,
        ] {
            assert!(!should_wait_for_text(&status, waited, limit), "{status:?}");
        }
    }

    #[test]
    fn stage_admits_statuses() {
        for stage in [ReadyStage::Text, ReadyStage::Full] {
            assert!(stage_admits(&PathStatus::Ready, stage));
            for status in [
                PathStatus::ReindexingBatch,
                PathStatus::InitialIndexing,
                PathStatus::Error,
                PathStatus::NotStarted,
            ] {
                assert!(!stage_admits(&status, stage), "{status:?} {stage:?}");
            }
        }
        assert!(stage_admits(
            &PathStatus::ReindexingExtras,
            ReadyStage::Text
        ));
        assert!(!stage_admits(
            &PathStatus::ReindexingExtras,
            ReadyStage::Full
        ));
    }

    #[test]
    fn ready_stage_default_is_full() {
        assert_eq!(ReadyStage::default(), ReadyStage::Full);
        assert!(!stage_admits(
            &PathStatus::ReindexingExtras,
            ReadyStage::default()
        ));
    }

    /// Прогрессивная готовность: пока флаг завершённости надстройки снят,
    /// extension-tools получают структурированное «слой в работе», а не данные.
    #[tokio::test]
    async fn extras_building_response_закрывает_незавершённый_слой() {
        let pending = Storage::open_in_memory().unwrap();
        pending.set_extras_build_complete(false).unwrap();
        let pool = StoragePool::single(pending);
        let value = extras_building_response(&pool)
            .await
            .expect("незавершённый слой должен закрывать инструмент");
        assert_eq!(value["status"], serde_json::json!("indexing"));
        assert_eq!(value["layer"], serde_json::json!("extras"));

        let ready = Storage::open_in_memory().unwrap();
        ready.set_extras_build_complete(true).unwrap();
        let pool = StoragePool::single(ready);
        assert!(
            extras_building_response(&pool).await.is_none(),
            "завершённый слой инструменты не закрывает"
        );
    }

    /// Готовая команда идёт человеку в терминал, поэтому расширенного префикса
    /// Windows в ней быть не должно; обычный путь остаётся как есть.
    #[test]
    fn stale_index_command_убирает_расширенный_префикс() {
        let с_префиксом = stale_index_command(std::path::Path::new(r"\\?\C:\Repo1C"));
        assert!(
            !с_префиксом.contains(r"\\?\"),
            "префикс не убран: {с_префиксом}"
        );
        assert!(
            с_префиксом.contains(r"C:\Repo1C"),
            "путь потерян: {с_префиксом}"
        );

        let обычный = stale_index_command(std::path::Path::new(r"C:\Repo"));
        assert!(
            обычный.contains(r"C:\Repo"),
            "обычный путь изменён: {обычный}"
        );
    }

    /// Пустой ответ при заданном фильтре по пути обязан назвать ФИЛЬТР, а не
    /// только имя: иначе подсказка отправляет искать ошибку в имени (issue #22).
    #[test]
    fn пустой_ответ_с_фильтром_по_пути_называет_фильтр() {
        assert!(HINT_CALL_GRAPH_EMPTY_WITH_GLOB.contains("path_glob"));
        assert_ne!(HINT_CALL_GRAPH_EMPTY_WITH_GLOB, HINT_CALL_GRAPH_EMPTY);
        assert!(!HINT_CALL_GRAPH_EMPTY.contains("path_glob"));
    }

    /// M-6: пост-фильтр по образцу пути обязан находить файлы в КОРНЕ репо.
    /// До правки `**/` схлопывался в `*/`, разделитель оставался обязательным,
    /// и `CHANGELOG.md` не совпадал — пустая выдача была неотличима от «нет».
    #[test]
    fn path_matcher_matches_repository_root() {
        let m = build_path_matcher("**/*.md").expect("образец должен компилироваться");
        assert!(matches_with(&m, "CHANGELOG.md"), "файл в корне");
        assert!(matches_with(&m, "docs/audit.md"), "файл в подкаталоге");
        assert!(matches_with(&m, "a/b/c/deep.md"), "глубокая вложенность");
        assert!(!matches_with(&m, "src/main.rs"), "другое расширение");
        assert!(!matches_with(&m, ""), "пустой путь");

        // Образец с сегментом в середине: обе глубины.
        let m2 = build_path_matcher("crates/**/mod.rs").expect("образец должен компилироваться");
        assert!(
            matches_with(&m2, "crates/mod.rs"),
            "без промежуточных каталогов"
        );
        assert!(matches_with(&m2, "crates/core/src/mod.rs"), "с каталогами");

        // Brace-альтернативы вместе с `**/` — и корень, и вложенность.
        let m3 = build_path_matcher("**/*.{md,toml}").expect("образец должен компилироваться");
        assert!(matches_with(&m3, "Cargo.toml"), "корневой toml");
        assert!(
            matches_with(&m3, "crates/core/Cargo.toml"),
            "вложенный toml"
        );
    }

    /// M-8: пустая выдача поиска, где сужение по пути съело всю предвыборку,
    /// помечается отдельно — иначе она неотличима от честного «совпадений нет».
    #[test]
    fn empty_search_extra_marks_exhausted_prefilter() {
        // Предвыборка упёрлась в потолок, после фильтра пусто → пометка есть.
        let v = empty_search_extra("база", true, 100, 100);
        assert_eq!(v["prefilter_exhausted"], serde_json::json!(true));
        assert_eq!(v["prefetched"], serde_json::json!(100));
        let hint = v["hint"].as_str().unwrap();
        assert!(hint.starts_with("база"), "исходная подсказка сохранена");
        assert!(hint.contains("path_glob"), "объяснено, почему пусто");

        // Потолок не достигнут — значит отсеял действительно путь, пометки нет.
        let v2 = empty_search_extra("база", true, 7, 100);
        assert!(v2.get("prefilter_exhausted").is_none());
        assert_eq!(v2["hint"], serde_json::json!("база"));

        // Без сужения по пути пометка не появляется никогда.
        let v3 = empty_search_extra("база", false, 100, 100);
        assert!(v3.get("prefilter_exhausted").is_none());
    }

    /// M-11: НЕпустая, но неполная выдача помечается так же, как пустая.
    /// Раньше признак висел на условии «результат пуст», и урезанный ответ
    /// выглядел как полный.
    #[test]
    fn search_extra_marks_incomplete_nonempty_result() {
        let storage = Storage::open_in_memory().unwrap();
        // Предвыборка упёрлась в потолок, после фильтра осталось 12 из многих —
        // признак обязан быть, несмотря на непустой результат.
        let v = search_extra(&storage, "база", true, 100, 100, 12).expect("признак неполноты");
        assert_eq!(v["prefilter_exhausted"], serde_json::json!(true));
        assert_eq!(v["prefetched"], serde_json::json!(100));
        assert_eq!(v["shown"], serde_json::json!(12));
        let hint = v["hint"].as_str().unwrap();
        assert!(
            hint.contains("НЕ весь результат"),
            "сказано, что выдача неполна"
        );

        // Потолок не достигнут — выдача честно полная, признака нет.
        assert!(search_extra(&storage, "база", true, 7, 100, 7).is_none());

        // Без сужения по пути предвыборки нет вовсе — признака нет.
        assert!(search_extra(&storage, "база", false, 100, 100, 20).is_none());

        // Пустой результат по-прежнему идёт через empty_search_extra.
        let empty = search_extra(&storage, "база", true, 100, 100, 0).expect("подсказка на пусто");
        assert_eq!(empty["prefilter_exhausted"], serde_json::json!(true));
        assert!(empty["hint"].as_str().unwrap().starts_with("база"));
    }

    /// Срез плумбинга: 5 ключей исчезают на объекте, на элементах массива и
    /// во вложенности; полезные поля (name/body/path и пр.) сохраняются.
    #[test]
    fn strip_plumbing_removes_internal_keys_recursively() {
        // массив записей (как Vec<FunctionRecord>) + вложенный объект
        let mut v = serde_json::json!([
            {
                "id": 1,
                "file_id": 42,
                "node_hash": "abc",
                "name": "ПолучитьСумму",
                "body": "тело",
                "nested": { "node_hash": "z", "content_hash": "c", "keep": 7 }
            },
            {
                "indexed_at": "2026-06-22",
                "path": "src/x.bsl",
                "lines_total": 100
            }
        ]);
        strip_plumbing_recursive(&mut v);

        let arr = v.as_array().unwrap();
        let first = arr[0].as_object().unwrap();
        // плумбинг срезан
        for k in ["id", "file_id", "node_hash"] {
            assert!(!first.contains_key(k), "ключ {k} должен быть срезан");
        }
        // полезное сохранено
        assert_eq!(first["name"], "ПолучитьСумму");
        assert_eq!(first["body"], "тело");
        // вложенный объект тоже очищен, но keep остался
        let nested = first["nested"].as_object().unwrap();
        assert!(!nested.contains_key("node_hash"));
        assert!(!nested.contains_key("content_hash"));
        assert_eq!(nested["keep"], 7);

        let second = arr[1].as_object().unwrap();
        // `indexed_at` НЕ срезается (issue #23): без него `read_file` и
        // `stat_file` нечем сверить прочитанную копию с диском. Внутренние
        // id/хэши по-прежнему срезаны.
        assert_eq!(second["indexed_at"], "2026-06-22");
        assert_eq!(second["path"], "src/x.bsl");
        assert_eq!(second["lines_total"], 100);
    }

    /// Навигационный кап тела: оверсайз → голова+хвост+маркеры; малое — без
    /// изменений; cap=0 → выключено. Один тест (не параллелить глобальный статик).
    #[test]
    fn cap_record_body_behaviour() {
        // 1) оверсайз → голова + хвост + маркеры, середина выкинута
        crate::mcp::cap::set_function_body_cap(Some(200));
        let big: String = (0..300)
            .map(|i| format!("строка_{}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let out = cap_record_body(
            serde_json::json!({ "body": big.clone() }),
            &big,
            "base/X/Module.bsl",
            10,
            310,
        );
        assert_eq!(out["body_truncated"], serde_json::json!(true));
        assert_eq!(out["body_lines_total"], serde_json::json!(300));
        let b = out["body"].as_str().unwrap();
        assert!(
            b.contains("строка_0") && b.contains("строка_299"),
            "голова+хвост"
        );
        assert!(!b.contains("строка_150"), "середина выкинута");
        assert!(
            b.contains("ТЕЛО УСЕЧЕНО")
                && b.contains("read_file")
                && b.contains("base/X/Module.bsl")
        );
        assert!(b.len() < big.len(), "стаб реально короче тела");
        // 2) малое тело — без изменений
        let small = "малое тело\nвторая".to_string();
        let out2 = cap_record_body(
            serde_json::json!({ "body": small.clone() }),
            &small,
            "p",
            1,
            2,
        );
        assert!(out2.get("body_truncated").is_none());
        assert_eq!(out2["body"], serde_json::json!(small));
        // 3) cap=0 → выключено (тело целиком)
        crate::mcp::cap::set_function_body_cap(Some(0));
        let out3 = cap_record_body(
            serde_json::json!({ "body": big.clone() }),
            &big,
            "p",
            1,
            300,
        );
        assert!(out3.get("body_truncated").is_none());
        // вернуть дефолт, чтобы не влиять на другие тесты
        crate::mcp::cap::set_function_body_cap(None);
    }

    /// На BSL-репо пустые поиски процедур (search_function, grep_body, grep_code,
    /// find_symbol) подсказывают search_terms; на прочих языках — старый hint.
    #[test]
    fn search_empty_hint_mentions_search_terms_only_for_bsl() {
        // search_function
        assert!(search_empty_hint(Some("bsl")).contains("search_terms"));
        assert!(!search_empty_hint(Some("rust")).contains("search_terms"));
        assert!(!search_empty_hint(None).contains("search_terms"));
        assert_eq!(search_empty_hint(Some("rust")), HINT_SEARCH_EMPTY);
        // grep_body / grep_code / find_symbol — то же правило (бенч test03:
        // слепые grep_body на BSL должны звать в search_terms).
        for h in [
            grep_body_empty_hint(Some("bsl")),
            grep_code_empty_hint(Some("bsl")),
            find_symbol_empty_hint(Some("bsl")),
        ] {
            assert!(
                h.contains("search_terms"),
                "BSL grep/find hint должен звать search_terms"
            );
        }
        assert_eq!(grep_body_empty_hint(Some("rust")), HINT_GREP_BODY_EMPTY);
        assert_eq!(grep_code_empty_hint(None), HINT_GREP_CODE_EMPTY);
        assert_eq!(
            find_symbol_empty_hint(Some("python")),
            HINT_FIND_SYMBOL_EMPTY
        );
        assert!(!HINT_GREP_BODY_EMPTY.contains("search_terms"));
    }

    /// Главное свойство mass_map: элементы исполняются КОНКУРРЕНТНО (каждый со
    /// своим соединением из пула), а порядок результатов = порядку items.
    /// Каждая задача ждёт запуска остальных. Тайм-аут освобождает задачи,
    /// если параллельность нарушена, чтобы тест не повис.
    #[tokio::test]
    async fn mass_map_runs_concurrently_and_preserves_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        Storage::open_file(&db_path).unwrap(); // создать файл + схему

        let cfg = PoolConfig {
            max_size: 4,
            cache_kib: 4096,
            busy_timeout_ms: 1000,
            ..PoolConfig::default()
        };
        let pool = StoragePool::open_file_readonly(&db_path, cfg).unwrap();

        let started = std::sync::Mutex::new(0);
        let all_started = std::sync::Condvar::new();
        let arrivals = std::sync::Arc::new((started, all_started));
        let deadline = Instant::now() + Duration::from_secs(10);
        let rows = mass_map(&pool, vec![0usize, 1, 2, 3], move |_, item| {
            let (started, all_started) = &*arrivals;
            let mut count = started.lock().unwrap();
            *count += 1;
            all_started.notify_all();
            let (count, _) = all_started
                .wait_timeout_while(
                    count,
                    deadline.saturating_duration_since(Instant::now()),
                    |count| *count < 4,
                )
                .unwrap();
            (item, *count == 4)
        })
        .await;

        let values: Vec<_> = rows.into_iter().map(Result::unwrap).collect();
        assert_eq!(values, vec![(0, true), (1, true), (2, true), (3, true)]);
    }

    /// Пул из одного соединения (StoragePool::single) — деградация до
    /// последовательного исполнения, но корректность и порядок сохраняются.
    #[tokio::test]
    async fn mass_map_on_single_pool_stays_correct() {
        let storage = Storage::open_in_memory().unwrap();
        let pool = StoragePool::single(storage);
        let rows = mass_map(&pool, vec!["a".to_string(), "b".to_string()], |_st, it| it).await;
        let values: Vec<String> = rows.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(values, vec!["a".to_string(), "b".to_string()]);
    }

    use crate::storage::models::{ContextLine, GrepBodyMatch, GrepTextMatch, ListedFile};

    /// compact_text_matches без контекста: "N: content", группировка по файлу,
    /// сортировка по номеру строки; несколько файлов — порядок по пути.
    #[test]
    fn compact_text_matches_no_context() {
        let matches = vec![
            GrepTextMatch {
                path: "b.rs".into(),
                line: 10,
                content: "ten".into(),
                context: vec![],
            },
            GrepTextMatch {
                path: "a.rs".into(),
                line: 5,
                content: "five".into(),
                context: vec![],
            },
            GrepTextMatch {
                path: "a.rs".into(),
                line: 2,
                content: "two".into(),
                context: vec![],
            },
        ];
        let files = compact_text_matches(&matches);
        let a = files.get("a.rs").unwrap().as_array().unwrap();
        assert_eq!(
            a,
            &vec![serde_json::json!("2: two"), serde_json::json!("5: five")]
        );
        let b = files.get("b.rs").unwrap().as_array().unwrap();
        assert_eq!(b, &vec![serde_json::json!("10: ten")]);
        let keys: Vec<&str> = files.keys().map(|s| s.as_str()).collect();
        assert_eq!(keys, vec!["a.rs", "b.rs"]);
    }

    /// compact_text_matches с контекстом: слияние match+context, дедуп по строке,
    /// строка-совпадение перекрывает context-строку того же номера.
    #[test]
    fn compact_text_matches_with_context_merges_and_dedups() {
        let matches = vec![GrepTextMatch {
            path: "f.rs".into(),
            line: 3,
            content: "MATCH".into(),
            context: vec![
                ContextLine {
                    line: 2,
                    content: "before".into(),
                },
                ContextLine {
                    line: 3,
                    content: "ctx-dup".into(),
                },
                ContextLine {
                    line: 4,
                    content: "after".into(),
                },
            ],
        }];
        let files = compact_text_matches(&matches);
        let f = files.get("f.rs").unwrap().as_array().unwrap();
        assert_eq!(
            f,
            &vec![
                serde_json::json!("2: before"),
                serde_json::json!("3: MATCH"),
                serde_json::json!("4: after"),
            ]
        );
    }

    /// compact_body_matches: локаторная строка, "(+N)" при match_count>3,
    /// контекст-строки дописаны при наличии.
    #[test]
    fn compact_body_matches_locator_and_context() {
        let matches = vec![
            GrepBodyMatch {
                file_path: "doc.bsl".into(),
                name: "Провести".into(),
                kind: "function".into(),
                line_start: 120,
                line_end: 340,
                match_lines: vec![125, 130, 200],
                match_count: Some(8),
                context: vec![],
            },
            GrepBodyMatch {
                file_path: "doc.bsl".into(),
                name: "Отменить".into(),
                kind: "function".into(),
                line_start: 400,
                line_end: 410,
                match_lines: vec![405],
                match_count: None,
                context: vec![ContextLine {
                    line: 405,
                    content: "x = 1;".into(),
                }],
            },
        ];
        let files = compact_body_matches(&matches);
        let arr = files.get("doc.bsl").unwrap().as_array().unwrap();
        assert_eq!(
            arr[0],
            serde_json::json!("Провести (function) L120-340: 125,130,200 (+5)")
        );
        assert_eq!(
            arr[1],
            serde_json::json!("Отменить (function) L400-410: 405")
        );
        assert_eq!(arr[2], serde_json::json!("405: x = 1;"));
    }

    /// compact_listed_files: строка без mtime; size=None → "?".
    #[test]
    fn compact_listed_files_format() {
        let files = vec![
            ListedFile {
                path: "src/foo.rs".into(),
                language: "rust".into(),
                lines_total: 724,
                size: Some(28504),
                mtime: Some(123),
            },
            ListedFile {
                path: "bar.md".into(),
                language: "markdown".into(),
                lines_total: 3,
                size: None,
                mtime: None,
            },
        ];
        let out = compact_listed_files(&files);
        assert_eq!(
            out[0],
            serde_json::json!("src/foo.rs | rust | 724 lines | 28504")
        );
        assert_eq!(out[1], serde_json::json!("bar.md | markdown | 3 lines | ?"));
    }

    fn tree_edge(caller: &str, callee: &str, depth: i64) -> crate::storage::models::CallTreeEdge {
        crate::storage::models::CallTreeEdge {
            caller: caller.to_string(),
            callee: callee.to_string(),
            line: 1,
            depth,
            path: Some("base/CommonModules/ОбщийМодуль/Ext/Module.bsl".to_string()),
            callee_path: None,
        }
    }

    /// Дерево «вниз»: корень → 30 детей → у каждого 30 внуков (930 рёбер).
    fn wide_tree() -> Vec<crate::storage::models::CallTreeEdge> {
        let mut v = Vec::new();
        for i in 0..30 {
            v.push(tree_edge("Корень", &format!("Ребёнок{i}"), 1));
        }
        for i in 0..30 {
            for j in 0..30 {
                v.push(tree_edge(
                    &format!("Ребёнок{i}"),
                    &format!("Внук{i}_{j}"),
                    2,
                ));
            }
        }
        v
    }

    /// Дети одноимённых процедур одного уровня не смешиваются (#151).
    #[test]
    fn call_tree_json_keeps_namesakes_apart() {
        let edge = |caller: &str, path: &str, callee: &str, callee_path: Option<&str>, depth| {
            crate::storage::models::CallTreeEdge {
                path: Some(path.into()),
                callee_path: callee_path.map(Into::into),
                ..tree_edge(caller, callee, depth)
            }
        };
        let down = [
            edge("Корень", "к", "Fill", Some("а"), 1),
            edge("Корень", "к", "Fill", Some("б"), 1),
            edge("Fill", "а", "А", None, 2),
            edge("Fill", "б", "Б", None, 2),
        ];
        let up = [
            edge("Fill", "а", "Корень", Some("к"), 1),
            edge("Fill", "б", "Корень", Some("к"), 1),
            edge("А", "а", "Fill", None, 2),
            edge("Б", "в", "Fill", Some("б"), 2),
        ];
        for (is_down, edges) in [(true, &down), (false, &up)] {
            let tree = build_call_tree_json("Корень", is_down, true, edges);
            let kids: Vec<_> = (0..2)
                .map(|i| {
                    let fill = &tree["children"][i];
                    assert_eq!(fill["children"].as_array().unwrap().len(), 1, "{tree}");
                    fill["children"][0]["name"].as_str().unwrap()
                })
                .collect();
            assert_eq!(kids, ["А", "Б"], "{tree}");
        }
    }

    #[test]
    fn call_tree_within_budget_unchanged() {
        let edges = wide_tree();
        let before = serde_json::to_string(&edges).unwrap();
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, edges, 10_000_000);
        assert_eq!(
            serde_json::to_string(&kept).unwrap(),
            before,
            "в бюджете рёбра и порядок не меняются"
        );
        assert_eq!(
            tree,
            Some(build_call_tree_json("Корень", true, false, &kept))
        );
    }

    #[test]
    fn call_tree_zero_budget_disables_cut() {
        let edges = wide_tree();
        let n = edges.len();
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, edges, 0);
        assert_eq!(kept.len(), n, "бюджет 0 — страж выключен");
        assert!(tree.is_some(), "целый ответ отдаётся вместе с деревом");
    }

    #[test]
    fn call_tree_cut_fits_and_keeps_near_levels() {
        let edges = wide_tree();
        let total = edges.len();
        let budget = 20_000;
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, edges, budget);
        assert!(
            kept.len() < total,
            "ответ сокращён: {} из {}",
            kept.len(),
            total
        );
        assert!(tree.is_none(), "сокращённый ответ отдаётся без дерева");
        let size = serde_json::to_vec(&kept).unwrap().len();
        assert!(
            size <= budget - CALL_TREE_OVERHEAD_BYTES,
            "уложилось в бюджет: {size}"
        );
        let d1 = kept.iter().filter(|e| e.depth == 1).count();
        assert!(
            kept.iter().all(|e| e.depth == 1) || d1 == 30,
            "ребро глубины 2 не остаётся без рёбер глубины 1"
        );
    }

    /// Файл определения корня не отнимает место у рёбер: в сокращённом ответе их
    /// столько же, сколько без него, а у дальних уровней файл остаётся.
    #[test]
    fn call_tree_up_cut_drops_the_file_of_the_root() {
        let edges = |root_file: Option<&str>| {
            let mut edges = wide_tree();
            for edge in &mut edges {
                let file = if edge.depth == 1 {
                    root_file
                } else {
                    Some("дальний")
                };
                edge.callee_path = file.map(Into::into);
            }
            edges
        };
        let fit = |edges, budget| fit_call_tree_to_budget("Корень", false, false, edges, budget).0;
        let file = Some("base/CommonModules/ДлинноеИмяМодуля/Ext/Module.bsl");
        let whole = fit(edges(file), 10_000_000);
        assert!(whole.iter().all(|e| e.callee_path.is_some()));
        for budget in [5_000, 20_000] {
            let kept = fit(edges(file), budget);
            assert_eq!(kept.len(), fit(edges(None), budget).len());
            assert!(kept
                .iter()
                .all(|e| e.callee_path.is_none() == (e.depth == 1)));
        }
    }

    #[test]
    fn call_tree_cut_keeps_at_least_one_edge() {
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, wide_tree(), 100);
        assert_eq!(kept.len(), 1, "пустой ответ читался бы как «рёбер нет»");
        assert!(tree.is_none(), "сокращённый ответ отдаётся без дерева");
    }

    /// Сокращённый ответ без дерева вмещает больше рёбер, чем ответ с деревом
    /// (ради этого дерево и убрано): сверяем с наибольшим префиксом, который
    /// уложился бы вместе с деревом.
    #[test]
    fn call_tree_cut_without_tree_keeps_more_edges() {
        let budget = 20_000usize;
        let mut edges = wide_tree();
        edges.sort_by_key(|e| e.depth);
        let mut n_with_tree = 0usize;
        for k in 1..=edges.len() {
            let tree = build_call_tree_json("Корень", true, false, &edges[..k]);
            let size =
                serde_json::to_vec(&serde_json::json!({ "edges": &edges[..k], "tree": tree }))
                    .unwrap()
                    .len();
            if size <= 18_000 {
                n_with_tree = k;
            }
        }
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, edges, budget);
        assert!(tree.is_none(), "сокращённый ответ отдаётся без дерева");
        assert!(
            kept.len() > n_with_tree,
            "без дерева рёбер помещается больше: {} против {}",
            kept.len(),
            n_with_tree
        );
    }

    /// Дерево опускается и тогда, когда все рёбра без него уложились целиком:
    /// рёбра не режутся, но в ответе появляется пометка об опущенном дереве.
    #[test]
    fn call_tree_drops_tree_before_edges() {
        let edges = wide_tree();
        let edges_only = serde_json::to_vec(&edges).unwrap().len();
        let with_tree = serde_json::to_vec(&serde_json::json!({
            "edges": &edges,
            "tree": build_call_tree_json("Корень", true, false, &edges),
        }))
        .unwrap()
        .len();
        let budget = CALL_TREE_OVERHEAD_BYTES + edges_only + (with_tree - edges_only) / 2;
        assert!(with_tree > edges_only);
        let (kept, tree) = fit_call_tree_to_budget("Корень", true, false, edges, budget);
        assert_eq!(kept.len(), 930, "все рёбра без дерева уложились");
        assert!(tree.is_none(), "дерево опущено по размеру ответа");
    }

    #[test]
    fn call_tree_cut_hint_suggests_narrowing() {
        let s = call_tree_cut_hint("ut", "Корень", false, 3, 10, 200);
        assert!(s.contains("показано 10 из 200"), "{s}");
        assert!(s.contains("max_depth"), "{s}");
        assert!(s.contains("find_path"), "{s}");
        assert!(s.contains("root = этот узел"), "{s}");
        assert!(s.contains("get_callers"), "{s}");
        assert!(!s.contains("max_response_bytes"), "{s}");
        assert!(!s.contains("192000"), "{s}");
        let s = call_tree_cut_hint("ut", "Корень", true, 1, 1, 5);
        assert!(s.contains("get_callees"), "{s}");
        assert!(!s.contains("get_call_tree("), "{s}");
    }

    #[test]
    fn call_tree_budget_default_not_above_constant() {
        assert!(call_tree_budget(None) <= CALL_TREE_DEFAULT_BUDGET_BYTES);
        assert_eq!(call_tree_budget(None), call_tree_budget(Some(0)));
        assert_eq!(
            call_tree_budget(Some(10_000)),
            crate::mcp::cap::resolve_request_budget(Some(10_000)).applied
        );
    }

    // ── Расхождение версии данных ────────────────────────────────────────────

    /// Подсказка появляется только при расхождении версий и несёт готовую команду
    /// с корнем репо; без корня (удалённое репо) команда опускается.
    #[test]
    fn stale_note_только_при_расхождении_версий() {
        let актуальная = crate::storage::DataVersionStatus {
            built: 1,
            current: 1,
            stale: false,
        };
        assert!(
            stale_index_note(актуальная, Some(std::path::Path::new("/srv/repo"))).is_none(),
            "база текущей версии подсказки не получает"
        );

        let устаревшая = crate::storage::DataVersionStatus {
            built: 0,
            current: 1,
            stale: true,
        };
        let root = std::path::Path::new("/srv/repo");
        let note = stale_index_note(устаревшая, Some(root)).expect("расхождение — есть подсказка");
        let command = note["command"].as_str().expect("команда пересбора");
        assert!(
            command.contains("/srv/repo"),
            "корень репо в команде: {command}"
        );
        assert!(command.contains("--force"), "команда: {command}");
        assert!(note["message"].as_str().is_some_and(|m| m.contains('0')));

        let без_корня = stale_index_note(устаревшая, None).expect("подсказка есть");
        assert!(без_корня.get("command").is_none(), "команда опущена");
        assert!(без_корня.get("message").is_some(), "сообщение остаётся");
    }

    /// Подсказка клеится в объект `result` с `error` и не трогает ответы другой
    /// формы; сама ошибка не подменяется.
    #[test]
    fn attach_stale_note_только_к_ошибке() {
        let note = serde_json::json!({ "built": 0, "current": 1, "stale": true });
        let error_response = serde_json::json!({
            "result": { "error": "Объект 'X' не найден" },
            "_meta": { "dependent_files": [] },
        });
        let out = attach_stale_note(error_response, note.clone());
        assert_eq!(out["result"]["stale_index"]["stale"], true);
        assert_eq!(
            out["result"]["error"], "Объект 'X' не найден",
            "исходная ошибка не подменяется"
        );

        let success = serde_json::json!({ "result": { "items": [] }, "_meta": {} });
        let out = attach_stale_note(success, note.clone());
        assert!(
            out["result"].get("stale_index").is_none(),
            "успешный ответ не трогаем"
        );

        let без_result = serde_json::json!({ "items": [] });
        let out = attach_stale_note(без_result, note);
        assert!(out.get("stale_index").is_none(), "иная форма — без правок");
    }

    /// #170, п. 3: папка из daemon.toml, до которой не дошла очередь, и папка,
    /// которой там нет, получают разные советы.
    #[test]
    fn not_started_names_the_actual_reason() {
        let root = std::path::Path::new("repo");
        let waiting = not_started_message(root, true);
        assert!(waiting.contains("ждёт очереди") && !waiting.contains("Добавьте"));
        assert!(not_started_message(root, false).contains("Добавьте его в daemon.toml"));
    }

    /// #170, п. 1: файл, который не индексируется по имени, не выдаётся за
    /// потерянный, а настройка `extra_text_extensions` эту причину снимает.
    #[test]
    fn missing_file_names_unsupported_extension() {
        let tmp = tempfile::TempDir::new().unwrap();
        let entry = crate::mcp::RepoEntry {
            root_path: Some(tmp.path().to_path_buf()),
            storage: None,
            ip: "127.0.0.1".to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: true,
            language: Some("bsl".into()),
            processor: None,
            git_config: Default::default(),
        };
        let missing = || "{\"error\":\"Файл не найден\"}".to_string();
        for path in ["A/App.csproj", "App.sln", "Window.axaml"] {
            let value: serde_json::Value =
                serde_json::from_str(&explain_missing_file(&entry, path, missing())).unwrap();
            assert_eq!(value["reason"], "not_indexed_by_name", "{path}");
            assert!(value["error"]
                .as_str()
                .unwrap()
                .contains("не индексируется"));
        }
        let dump = not_indexed_by_name(&entry, "base/ConfigDumpInfo.xml").unwrap();
        assert!(dump.contains("служебный"), "{dump}");
        for path in ["Program.cs", "probe.json", "LICENSE"] {
            assert_eq!(explain_missing_file(&entry, path, missing()), missing());
        }
        // Содержательный ответ не трогаем.
        let found = "{\"result\":1}".to_string();
        assert_eq!(
            explain_missing_file(&entry, "App.sln", found.clone()),
            found
        );

        std::fs::create_dir_all(tmp.path().join(".code-index")).unwrap();
        std::fs::write(
            tmp.path().join(".code-index/config.json"),
            "{\"extra_text_extensions\": [\"csproj\"]}",
        )
        .unwrap();
        assert!(not_indexed_by_name(&entry, "A/App.csproj").is_none());
        assert!(not_indexed_by_name(&entry, "App.sln").is_some());
    }

    /// `get_stats` по локальному репо показывает расхождение версий данных: база
    /// без номера читается как собранная прежней версией. Демон для этого не
    /// нужен — недоступный path-status гасится в `None`.
    #[tokio::test]
    async fn local_stats_показывает_устаревшую_версию_данных() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let storage = Storage::open_file(&db_path).unwrap();
        let entry = crate::mcp::RepoEntry {
            root_path: Some(tmp.path().to_path_buf()),
            storage: Some(StoragePool::single(storage)),
            ip: "127.0.0.1".to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: true,
            language: None,
            processor: None,
            git_config: Default::default(),
        };

        let value = local_stats("test", &entry).await;
        let data_version = &value["data_version"];
        assert_eq!(data_version["built"].as_u64(), Some(0), "номера в базе нет");
        assert_eq!(
            data_version["current"].as_u64(),
            Some(u64::from(Storage::INDEX_DATA_VERSION))
        );
        assert_eq!(data_version["stale"], serde_json::json!(true));

        // После записи номера расхождение исчезает.
        let storage = Storage::open_file(&db_path).unwrap();
        storage
            .set_data_version(Storage::INDEX_DATA_VERSION)
            .unwrap();
        drop(storage);
        let value = local_stats("test", &entry).await;
        assert_eq!(value["data_version"]["stale"], serde_json::json!(false));
        assert_eq!(value["db"]["total_files"], 0);
        assert_eq!(value["empty"], true);
    }

    /// Отметка версии данных на ответе и признак пустого индекса для `health`
    /// не ждут занятый пул: все соединения держат тяжёлые поиски.
    #[tokio::test]
    async fn service_checks_do_not_wait_for_busy_pool() {
        use std::time::Duration;
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        Storage::open_file(&db_path).unwrap();
        let cfg = crate::storage::PoolConfig {
            max_size: 1,
            cache_kib: 4096,
            busy_timeout_ms: 1000,
            ..crate::storage::PoolConfig::default()
        };
        let pool = StoragePool::open_file_readonly(&db_path, cfg).unwrap();
        let held = pool.get().await.unwrap();

        let value = serde_json::json!({"result": []});
        let annotated = tokio::time::timeout(
            Duration::from_secs(5),
            annotate_stale_index(value, &pool, None),
        )
        .await
        .expect("отметка версии данных ждала занятый пул");
        // Свежая база без номера версии - устаревшая: отметка поставлена.
        assert_eq!(annotated["data_version_stale"], serde_json::json!(true));
        let empty = tokio::time::timeout(Duration::from_secs(5), repo_index_empty(&pool))
            .await
            .expect("признак пустого индекса ждал занятый пул");
        assert_eq!(empty, Some(true));
        let (_, empty) = tokio::time::timeout(Duration::from_secs(5), repo_index_state(&pool))
            .await
            .expect("состояние индекса для health ждало занятый пул")
            .unwrap();
        assert_eq!(empty, Some(true));
        let building =
            tokio::time::timeout(Duration::from_secs(5), extras_building_response(&pool))
                .await
                .expect("отметка слоя надстройки ждала занятый пул");
        assert!(building.is_none());
        drop(held);
    }

    /// С сужением по пути точные имена под путём находятся отдельным запросом и
    /// стоят первыми, даже когда в предвыборку из всего индекса они не попали;
    /// размер предвыборки для подсказок — прежний.
    #[test]
    fn search_by_path_finds_exact_names_beyond_prefetch() {
        let storage = Storage::open_in_memory().unwrap();
        let file = |path: &str| {
            storage
                .upsert_file(&crate::storage::models::FileRecord {
                    id: None,
                    path: path.to_string(),
                    content_hash: path.to_string(),
                    language: "bsl".to_string(),
                    lines_total: 1,
                    indexed_at: "2026-12-04".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap()
        };
        let function =
            |file_id: i64, name: String, body: String| crate::storage::models::FunctionRecord {
                id: None,
                file_id,
                path: None,
                qualified_name: Some(format!("module.{name}")),
                docstring: Some(format!("Вычисляет {name}")),
                name,
                line_start: 1,
                line_end: 2,
                args: Some("()".to_string()),
                return_type: None,
                body,
                is_async: false,
                node_hash: String::new(),
                override_type: None,
                override_target: None,
            };
        let mut functions = Vec::new();
        for i in 0..150 {
            let file_id = file(&format!("src/Соседи{i}.bsl"));
            functions.push(function(
                file_id,
                format!("ОтключитьОбработчик{i}"),
                format!(
                    "Процедура ОтключитьОбработчик{i}()\n    Отключить();\n    Отключить();\nКонецПроцедуры"
                ),
            ));
        }
        // Тридцать определений — больше предвыборки (25 при limit = 5).
        let modules: Vec<i64> = (0..30)
            .map(|i| file(&format!("src/Модуль{i}.bsl")))
            .collect();
        for &file_id in &modules {
            let body = "def Отключить(x, y):\n    return x + y".to_string();
            functions.push(function(file_id, "Отключить".to_string(), body));
        }
        storage.insert_functions(&functions).unwrap();
        let names = |rows: &[crate::storage::models::FunctionRecord]| {
            rows.iter().map(|f| f.name.clone()).collect::<Vec<_>>()
        };
        // Образец `path_glob` и проверка пути по нему, как в `search_function`.
        type PathFilter<'a> = (&'a str, fn(&str) -> bool);
        let no_path: Option<PathFilter> = None;
        let by_glob = |glob: &str| {
            let matcher = build_path_matcher(glob).unwrap();
            move |path: &str| matches_with(&matcher, path)
        };

        let (plain, prefetched, _) =
            find_functions(&storage, "Отключить", 0, 5, None, no_path).unwrap();
        assert_eq!(
            (names(&plain), prefetched),
            (vec!["Отключить".to_string(); 5], 5)
        );

        // Под путь подходят последнее определение и первый сосед предвыборки.
        let by_rank = storage
            .search_functions_by_rank("Отключить", 25, None)
            .unwrap();
        let target = *modules.last().unwrap();
        assert!(by_rank.iter().all(|f| f.file_id != target));
        let [target_path, neighbour] =
            [target, by_rank[0].file_id].map(|id| lookup_path(&storage, id));
        // Два полных пути — файлы под образцом перебираются по одному; образец без
        // буквального начала — точные имена ищутся по столбцу имени.
        let two_files = format!("{{{target_path},{neighbour}}}");
        let any_dir = format!("{{**/{target_path},**/{neighbour}}}");
        for glob in [two_files.as_str(), any_dir.as_str()] {
            let in_path = Some((glob, by_glob(glob)));
            let (found, _, complete) =
                find_functions(&storage, "Отключить", 0, 5, None, in_path).unwrap();
            // Просмотрено всё, а не только предвыборка из 25 записей.
            assert!(complete, "{glob}");
            assert_eq!(
                names(&found),
                ["Отключить".to_string(), by_rank[0].name.clone()],
                "{glob}"
            );
            assert_eq!(found[0].file_id, target, "{glob}");
        }
        let in_path = || Some((two_files.as_str(), by_glob(&two_files)));
        let (one, ..) = find_functions(&storage, "отключить", 0, 1, None, in_path()).unwrap();
        assert_eq!(names(&one), ["Отключить"]);
        // Каталога нет: пусто, и это не из-за предвыборки.
        let (none, _, complete) = find_functions(
            &storage,
            "Отключить",
            0,
            5,
            None,
            Some(("нет/**", by_glob("нет/**"))),
        )
        .unwrap();
        assert_eq!((none.len(), complete), (0, true));
        // Фраза точного имени не даёт: первым идёт лучшее по релевантности.
        let (phrase, ..) =
            find_functions(&storage, "Отключить обработчик", 0, 5, None, in_path()).unwrap();
        assert!(
            phrase.first().is_some_and(|f| f.name != "Отключить"),
            "{:?}",
            names(&phrase)
        );
        // Путь определения записан со знаком кельвина, маска — с обычной `K`:
        // `matches_with` сравнивает в NFC, и отбор по началу пути файл не теряет.
        let kiosk = file("src/\u{212A}iosk29.bsl");
        let body = "def Отключить(x, y):\n    return x + y".to_string();
        storage
            .insert_functions(&[function(kiosk, "Отключить".to_string(), body)])
            .unwrap();
        // Как и прочие определения, в предвыборку оно не попадает.
        assert!(storage
            .search_functions_by_rank("Отключить", 25, None)
            .unwrap()
            .iter()
            .all(|f| f.file_id != kiosk));
        for glob in [
            format!("{{src/Kiosk29.bsl,{neighbour}}}"),
            format!("{{**/src/Kiosk29.bsl,**/{neighbour}}}"),
        ] {
            let (found, ..) = find_functions(
                &storage,
                "Отключить",
                0,
                5,
                None,
                Some((&glob, by_glob(&glob))),
            )
            .unwrap();
            assert_eq!(
                names(&found),
                ["Отключить".to_string(), by_rank[0].name.clone()],
                "{glob}"
            );
            assert_eq!(found[0].file_id, kiosk, "{glob}");
        }

        // Классы: при равном bm25 сосед, записанный раньше, впереди.
        let catalogs_file = file("src/Разделы/SectionCatalogs.xml");
        let classes: Vec<_> = [
            ("SectionCatalogs", catalogs_file),
            ("Section", file("src/Разделы/Section.xml")),
        ]
        .into_iter()
        .map(|(name, file_id)| crate::storage::models::ClassRecord {
            id: None,
            file_id,
            path: None,
            name: name.to_string(),
            line_start: 1,
            line_end: 2,
            bases: None,
            docstring: None,
            body: String::new(),
            node_hash: String::new(),
        })
        .collect();
        storage.insert_classes(&classes).unwrap();
        let class_names = |rows: Vec<crate::storage::models::ClassRecord>| {
            rows.into_iter().map(|c| c.name).collect::<Vec<_>>()
        };
        assert_eq!(
            class_names(storage.search_classes_by_rank("section", 1, None).unwrap()),
            ["SectionCatalogs"]
        );
        // Предвыборка из двух строк уже содержит `Section`: повтора нет.
        let (by_path, _, complete) = find_classes(
            &storage,
            "section",
            0,
            3,
            Some("bsl"),
            Some(("**", by_glob("**"))),
        )
        .unwrap();
        assert_eq!(
            (class_names(by_path), complete),
            (vec!["Section".to_string(), "SectionCatalogs".into()], true)
        );
        // Под путь подходит только сосед: предвыборка в порядке bm25 его сохраняет.
        let catalogs_path = lookup_path(&storage, catalogs_file);
        let catalogs = Some((catalogs_path.as_str(), by_glob(&catalogs_path)));
        let (only, ..) = find_classes(&storage, "section", 0, 1, None, catalogs).unwrap();
        assert_eq!(class_names(only), ["SectionCatalogs"]);
        // Тот же каталог, имя `Section` в нём: находится перебором файлов каталога.
        let (dir, ..) = find_classes(
            &storage,
            "section",
            0,
            1,
            None,
            Some(("src/Разделы/*", by_glob("src/Разделы/*"))),
        )
        .unwrap();
        assert_eq!(class_names(dir), ["Section"]);
        let no_path: Option<PathFilter> = None;
        let (plain, ..) = find_classes(&storage, "section", 0, 1, None, no_path).unwrap();
        assert_eq!(class_names(plain), ["Section"]);
    }

    /// Репозиторий 1С с одной переменной на файл: `(путь, язык файла, имя)`.
    fn variables_repo(files: &[(&str, &str, &str)]) -> crate::mcp::RepoEntry {
        let storage = Storage::open_in_memory().unwrap();
        for (path, language, name) in files {
            let file_id = storage
                .upsert_file(&crate::storage::models::FileRecord {
                    id: None,
                    path: (*path).to_string(),
                    content_hash: (*path).to_string(),
                    language: (*language).to_string(),
                    lines_total: 1,
                    indexed_at: "2026-12-01".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap();
            storage
                .insert_variables(&[crate::storage::models::VariableRecord {
                    id: None,
                    file_id,
                    name: (*name).to_string(),
                    value: None,
                    line: 1,
                }])
                .unwrap();
        }
        crate::mcp::RepoEntry {
            root_path: None,
            storage: Some(StoragePool::single(storage)),
            ip: "127.0.0.1".to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: true,
            language: Some("bsl".to_string()),
            processor: None,
            git_config: Default::default(),
        }
    }

    /// Имя операции C++ ищется так, как записано в индексе: и в новом, и в собранном
    /// прежней версией, где пробел остался.
    #[test]
    fn operator_name_follows_the_index() {
        for (stored, asked) in [
            ("operator<<", ["operator <<", "operator<<"]),
            ("operator <<", ["operator <<", "operator <<"]),
        ] {
            let storage = Storage::open_in_memory().unwrap();
            storage
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO files (id, path, content_hash, language) VALUES (1, 'a.cpp', 'h', 'cpp');
                     INSERT INTO functions (file_id, name, line_start, line_end, body, node_hash)
                     VALUES (1, '{stored}', 1, 1, '', 'h');"
                ))
                .unwrap();
            for name in asked {
                assert_eq!(indexed_symbol(&storage, name.to_string()), stored);
            }
            assert_eq!(indexed_symbol(&storage, "run".into()), "run");
            assert_eq!(indexed_symbol(&storage, "self#none".into()), "self#none");
        }
    }

    /// Метод обобщённого типа Go находится и по прежнему полному имени, с параметрами.
    #[test]
    fn go_method_is_found_by_its_former_name() {
        for (stored, asked) in [
            ("Set.Len", "Set[K].Len"),
            ("Set[K].Len", "Set[K].Len"),
            ("Pair.Swap", "Pair[K, V].Swap"),
        ] {
            let storage = Storage::open_in_memory().unwrap();
            storage
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO files (id, path, content_hash, language) VALUES (1, 'a.go', 'h', 'go');
                     INSERT INTO functions (file_id, name, qualified_name, line_start, line_end, body, node_hash)
                     VALUES (1, 'f', '{stored}', 1, 1, '', 'h');"
                ))
                .unwrap();
            assert_eq!(indexed_symbol(&storage, asked.into()), stored);
            assert_eq!(indexed_symbol(&storage, "Map[K].Len".into()), "Map[K].Len");
        }
    }

    /// `search_text` отмечает обрезку, только когда совпадений больше `limit`.
    #[tokio::test]
    async fn search_text_reports_truncation() {
        let storage = Storage::open_in_memory().unwrap();
        for name in ["docs/a.md", "docs/b.md", "other.md"] {
            let file_id = storage
                .upsert_file(&crate::storage::models::FileRecord {
                    id: None,
                    path: name.to_string(),
                    content_hash: name.to_string(),
                    language: "markdown".into(),
                    lines_total: 1,
                    indexed_at: "2026-12-01".into(),
                    mtime: None,
                    file_size: Some(6),
                })
                .unwrap();
            storage
                .insert_text_file(&crate::storage::models::TextFileRecord {
                    id: None,
                    file_id,
                    content: "needle".into(),
                })
                .unwrap();
        }
        let entry = crate::mcp::RepoEntry {
            storage: Some(StoragePool::single(storage)),
            ..variables_repo(&[])
        };
        for (limit, glob, shown, truncated) in [
            (2, None, 2, true),
            (3, None, 3, false),
            (1, Some("docs/**"), 1, true),
            (2, Some("docs/**"), 2, false),
        ] {
            let raw = search_text_ready(
                &entry,
                "needle".into(),
                Some(limit).into(),
                None,
                glob.map(str::to_string),
            )
            .await;
            let answer: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                answer["result"].as_array().unwrap().len(),
                shown,
                "{answer}"
            );
            assert_eq!(answer["truncated"] == true, truncated, "{answer}");
            assert_eq!(answer["limit"] == limit, truncated, "{answer}");
        }
    }

    /// #128: `find_path` отличает неизвестный конец (опечатку) от отсутствия
    /// пути и от цели за пределами глубины — на Rust и на 1С одинаково.
    #[tokio::test]
    async fn find_path_reports_unknown_ends() {
        for language in ["rust", "bsl"] {
            let storage = Storage::open_in_memory().unwrap();
            storage
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO files (id, path, content_hash, language) VALUES (1, 'm', '', '{language}');
                     INSERT INTO functions (file_id, name) VALUES (1, 'a'), (1, 'b'), (1, 'leaf');
                     INSERT INTO calls (file_id, caller, callee, line) VALUES
                        (1, 'a', 'b', 1), (1, 'b', 'external_call', 2);"
                ))
                .unwrap();
            let root = tempfile::TempDir::new().unwrap();
            let entry = crate::mcp::RepoEntry {
                root_path: Some(root.path().to_path_buf()),
                storage: Some(StoragePool::single(storage)),
                ip: "127.0.0.1".to_string(),
                port: crate::federation::client::DEFAULT_REMOTE_PORT,
                is_local: true,
                language: Some(language.to_string()),
                processor: None,
                git_config: Default::default(),
            };
            let run = |from: &str, to: &str, depth: i64| {
                let entry = &entry;
                let (from, to) = (from.to_string(), to.to_string());
                async move {
                    let raw = find_path_ready(entry, from, to, Some(depth), None).await;
                    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    // Подсказка лежит рядом с `result`, на верхнем уровне.
                    let mut result = value["result"].clone();
                    result["hint"] = value["hint"].clone();
                    result
                }
            };
            // Положительный контроль: путь до внешнего вызова без объявления.
            let ok = run("a", "external_call", 3).await;
            assert_eq!(ok["found"], true, "{language}: {ok}");
            assert_eq!(ok["to_found"], true, "{language}: {ok}");
            // Цель за пределами глубины: обе точки известны, совет про глубину.
            let short = run("a", "external_call", 1).await;
            assert_eq!(short["found"], false, "{language}: {short}");
            assert_eq!(short["to_found"], true, "{language}: {short}");
            assert_eq!(short["walk_depth_exhausted"], true, "{language}: {short}");
            // Опечатка в цели: признак, без совета увеличить глубину.
            let typo = run("a", "opechatka", 3).await;
            assert_eq!(typo["found"], false, "{language}: {typo}");
            assert_eq!(typo["from_found"], true, "{language}: {typo}");
            assert_eq!(typo["to_found"], false, "{language}: {typo}");
            assert!(
                typo.get("walk_depth_exhausted").is_none(),
                "{language}: {typo}"
            );
            assert!(
                typo["hint"].as_str().unwrap().contains("ни при какой"),
                "{language}: {typo}"
            );
            // Объявленная функция без исходящих вызовов — известна.
            let leaf = run("leaf", "a", 3).await;
            assert_eq!(leaf["found"], false, "{language}: {leaf}");
            assert_eq!(leaf["from_found"], true, "{language}: {leaf}");
            assert_eq!(leaf["to_found"], true, "{language}: {leaf}");
            // Неизвестное начало.
            let from = run("nope", "b", 3).await;
            assert_eq!(from["from_found"], false, "{language}: {from}");
        }
    }

    fn call_graph_repo(sql: &str, language: &str) -> crate::mcp::RepoEntry {
        let mut entry = variables_repo(&[]);
        let storage = Storage::open_in_memory().unwrap();
        storage.conn().execute_batch(sql).unwrap();
        entry.storage = Some(StoragePool::single(storage));
        entry.language = Some(language.to_string());
        entry
    }

    /// Ответ `find_path` без обёртки.
    async fn path_between(
        entry: &crate::mcp::RepoEntry,
        from: &str,
        to: &str,
    ) -> serde_json::Value {
        let raw = find_path_ready(entry, from.into(), to.into(), Some(8), None).await;
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["result"].clone()
    }

    /// Имена 1С не различают регистр, концы пути тоже. В других языках различают.
    #[tokio::test]
    async fn find_path_ignores_case_of_bsl_names() {
        let sql = |language: &str| {
            format!(
                "INSERT INTO files (id, path, content_hash, language) VALUES
                    (1, 'a.bsl', '', '{language}'), (2, 'b.bsl', '', '{language}');
                 INSERT INTO functions (file_id, name) VALUES
                    (1, 'Верх'), (1, 'Низ'), (2, 'ВЕРХ'), (2, 'Иное');
                 INSERT INTO calls (file_id, caller, callee, line) VALUES
                    (1, 'Верх', 'Низ', 1), (2, 'ВЕРХ', 'Иное', 2);"
            )
        };
        let entry = call_graph_repo(&sql("bsl"), "bsl");
        for (from, to, found) in [
            ("Верх", "Низ", true),
            ("верх", "низ", true),
            ("a.bsl::верх", "a.bsl::НИЗ", true),
            // Написания `Верх` и `ВЕРХ` из разных модулей — одно имя.
            ("верх", "иное", true),
            ("Верх", "Иное", true),
            ("b.bsl::верх", "низ", false),
            ("верх", "ВЕРХ", true),
        ] {
            let answer = path_between(&entry, from, to).await;
            assert_eq!(answer["found"], found, "{from} -> {to}: {answer}");
            assert_eq!(answer["from_found"], true, "{from} -> {to}: {answer}");
            assert_eq!(answer["to_found"], true, "{from} -> {to}: {answer}");
        }
        let typo = path_between(&entry, "верхх", "низ").await;
        assert_eq!(typo["from_found"], false, "{typo}");

        let entry = call_graph_repo(&sql("python"), "python");
        let answer = path_between(&entry, "верх", "Низ").await;
        assert_eq!(answer["from_found"], false, "{answer}");
    }

    /// #177: функции разных файлов с одним именем не склеиваются в цепочку. Где
    /// получатель вызова не известен, путь через тёзку находится, но помечается.
    #[tokio::test]
    async fn find_path_keeps_namesakes_apart() {
        let sql = "INSERT INTO files (id, path, content_hash, language) VALUES
                (1, 'orders', '', 'python'), (2, 'reports', '', 'python');
             INSERT INTO functions (file_id, name) VALUES
                (1, 'start'), (1, 'save'), (1, 'log'), (1, 'store'), (1, 'elsewhere'),
                (2, 'save'), (2, 'send'), (2, 'only'), (2, 'twin'), (2, 'twin'), (2, 'local');
             INSERT INTO calls (file_id, caller, callee, line) VALUES
                (1, 'start', 'save', 1), (1, 'store', 'save', 2), (1, 'log', 'only', 3),
                (1, 'elsewhere', 'save', 9),
                (2, 'save', 'send', 1), (2, 'only', 'send', 2), (2, 'send', 'save', 3),
                (2, 'save', 'tail', 4), (2, 'local', 'twin', 5), (2, 'twin', 'end', 6);";
        let entry = call_graph_repo(sql, "python");
        let storage = entry.storage_pool().get().await.unwrap();
        for (file, text) in [
            (1, "save()\ndb.save()\nonly()\n"),
            (2, "send()\nsend()\nsave()\ntail()\ntwin()\nend()\n"),
        ] {
            storage.upsert_file_content(file, text, 1000).unwrap();
        }
        drop(storage);
        for (from, to, found, marks) in [
            // Своя `save` ничего не вызывает, `send` вызывает чужая.
            ("start", "send", false, &[][..]),
            ("start", "tail", false, &[]),
            // `db.save()`: чья это `save`, не известно.
            ("store", "send", true, &["save"]),
            // Имени нет в строке вызова — утверждать нечего.
            ("elsewhere", "send", true, &["save"]),
            // Имя единственное; вызов без получателя в своём файле.
            ("log", "send", true, &[]),
            ("send", "tail", true, &[]),
            // Две функции с одним именем в одном файле.
            ("local", "end", true, &["twin"]),
            // Одна из одноимённых задана файлом.
            ("orders::save", "send", false, &[]),
            ("reports::save", "send", true, &[]),
            ("start", "orders::save", true, &[]),
            ("start", "reports::save", false, &[]),
            ("store", "reports::save", true, &["save"]),
        ] {
            let answer = path_between(&entry, from, to).await;
            assert_eq!(answer["found"], found, "{from} -> {to}: {answer}");
            let named: Vec<&str> = answer["ambiguous_names"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| m["name"].as_str().unwrap())
                .collect();
            assert_eq!(named, marks, "{from} -> {to}: {answer}");
        }
        let unknown = path_between(&entry, "orders::send", "save").await;
        assert_eq!(unknown["from_found"], false, "{unknown}");
    }

    /// Найденный однозначный путь важнее более короткого через тёзку.
    #[tokio::test]
    async fn find_path_prefers_certain_calls() {
        let sql = "INSERT INTO files (id, path, content_hash, language) VALUES
                (1, 'a', '', 'python'), (2, 'b', '', 'python'), (3, 'c', '', 'python');
             INSERT INTO functions (file_id, name) VALUES
                (1, 'start'), (1, 'step'), (1, 'more'), (2, 'run'), (3, 'run'), (3, 'goal');
             INSERT INTO calls (file_id, caller, callee, line) VALUES
                (1, 'start', 'run', 1), (3, 'run', 'goal', 1),
                (1, 'start', 'step', 2), (1, 'step', 'more', 3), (1, 'more', 'goal', 4);";
        let answer = path_between(&call_graph_repo(sql, "python"), "start", "goal").await;
        assert_eq!(answer["path"].as_array().unwrap().len(), 3, "{answer}");
        assert_eq!(answer["path"][2]["callee_path"], "c", "{answer}");
        assert!(answer.get("ambiguous_names").is_none(), "{answer}");
    }

    /// #179: пока граф вызовов достраивается, инструменты графа отвечают
    /// «индексируется», а не «вызовов нет».
    #[tokio::test]
    async fn call_graph_tools_wait_for_extras() {
        let entry = call_graph_repo("", "bsl");
        let storage = entry.storage_pool().get().await.unwrap();
        storage.set_extras_build_complete(false).unwrap();
        drop(storage);
        let function: crate::mcp::CallerParams =
            serde_json::from_value(serde_json::json!({"repo": "r", "function_name": "a"})).unwrap();
        let options = CallTreeOptions {
            offset: 0,
            root: "a".into(),
            direction: None,
            max_depth: None,
            max_nodes: None,
            language: None,
            max_response_bytes: None,
        };
        for answer in [
            get_callers_ready(&entry, function).await,
            find_path_ready(&entry, "a".into(), "b".into(), None, None).await,
            get_call_tree_ready(&entry, options, "r").await,
        ] {
            let value: serde_json::Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(value["status"], "indexing", "{answer}");
            assert_eq!(value["layer"], "extras", "{answer}");
        }
    }

    /// #183: в пустом ответе только то, что относится к запросу.
    #[test]
    fn empty_answers_are_short_and_to_the_point() {
        for hint in [
            search_empty_hint(Some("bsl")),
            grep_code_empty_hint(Some("bsl")),
            grep_body_empty_hint(Some("bsl")),
            find_symbol_empty_hint(Some("bsl")),
        ] {
            assert!(hint.len() < 500, "{hint}");
            assert!(!hint.contains("path_glob"), "{hint}");
            assert!(!hint.contains("словоформ"), "{hint}");
        }
        let base = grep_code_empty_hint(Some("bsl"));
        assert_eq!(with_oversize_note(base, 0), base);
        assert!(with_oversize_note(base, 3).contains(": 3."));

        // Фильтр не отобрал ни одного файла: говорится только о нём.
        let usage = crate::storage::search_support::SearchUsage::default();
        let mut hint = Some(base.to_string());
        grep_path_hint(&mut hint, Some("**/missing/**"), "code", &usage);
        let hint = hint.unwrap();
        assert!(hint.starts_with("Фильтры path_glob"), "{hint}");
        assert!(!hint.contains("search_terms"), "{hint}");
        let mut plain = Some(base.to_string());
        grep_path_hint(&mut plain, None, "code", &usage);
        assert_eq!(plain.as_deref(), Some(base));
    }

    /// Процессор без единого подтверждённого вызова: ответ с `callee_path_glob`
    /// всегда пуст, и различать его причины остаётся по признакам.
    struct NoCallers;

    impl crate::extension::LanguageProcessor for NoCallers {
        fn name(&self) -> &str {
            "bsl"
        }

        fn resolved_callers(
            &self,
            _storage: &Storage,
            _name: &str,
            _accept_path: &dyn Fn(&str) -> bool,
        ) -> anyhow::Result<Vec<crate::storage::models::CallRecord>> {
            Ok(Vec::new())
        }
    }

    /// Пустой ответ `get_callers` отличает glob, не отобравший ни одного
    /// определения, от метода без вызовов.
    #[tokio::test]
    async fn get_callers_reports_unmatched_callee_path_glob() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn()
            .execute_batch(
                "INSERT INTO files (id, path, content_hash, language) VALUES
                    (1, 'CommonModules/Б/Ext/Module.bsl', '', 'bsl'),
                    (2, 'CommonModules/А/Ext/Module.bsl', '', 'bsl'),
                    (3, 'tools/run.py', '', 'python');
                 INSERT INTO functions (file_id, name) VALUES
                    (1, 'Выполнить'), (2, 'ВЫПОЛНИТЬ'), (3, 'Выполнить');",
            )
            .unwrap();
        for id in 10..22 {
            storage
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO files (id, path, content_hash, language) VALUES
                        ({id}, 'CommonModules/М{id}/Ext/Module.bsl', '', 'bsl');
                     INSERT INTO functions (file_id, name) VALUES ({id}, 'Частая');"
                ))
                .unwrap();
        }
        let entry = crate::mcp::RepoEntry {
            processor: Some(std::sync::Arc::new(NoCallers)),
            storage: Some(StoragePool::single(storage)),
            ..variables_repo(&[])
        };
        let run = |name: &str, glob: Option<&str>| {
            let params: crate::mcp::CallerParams = serde_json::from_value(serde_json::json!({
                "repo": "default", "function_name": name, "callee_path_glob": glob,
            }))
            .unwrap();
            let entry = &entry;
            async move {
                let raw = get_callers_ready(entry, params).await;
                serde_json::from_str::<serde_json::Value>(&raw).unwrap()
            }
        };
        // Опечатка в пути: признак и пути определений 1С в любом регистре имени.
        let typo = run("выполнить", Some("CommonModules/В/**")).await;
        assert_eq!(typo["found"], true, "{typo}");
        assert_eq!(typo["callee_path_found"], false, "{typo}");
        assert_eq!(typo["definitions_total"], 2, "{typo}");
        assert_eq!(
            typo["definitions"],
            serde_json::json!([
                {"path": "CommonModules/А/Ext/Module.bsl"},
                {"path": "CommonModules/Б/Ext/Module.bsl"},
            ]),
            "{typo}"
        );
        assert!(
            typo["hint"].as_str().unwrap().contains("definitions"),
            "{typo}"
        );
        // Перечень ограничен, полное число — в definitions_total.
        let many = run("Частая", Some("CommonModules/В/**")).await;
        assert_eq!(many["definitions_total"], 12, "{many}");
        assert_eq!(
            many["definitions"].as_array().unwrap().len(),
            AMBIGUOUS_DEFS_SHOWN,
            "{many}"
        );
        // Определение отобрано, вызовов нет: прежняя подсказка, без перечня.
        let unused = run("выполнить", Some("CommonModules/А/**")).await;
        assert_eq!(unused["callee_path_found"], true, "{unused}");
        assert!(unused.get("definitions").is_none(), "{unused}");
        assert!(
            unused["hint"]
                .as_str()
                .unwrap()
                .contains("подтверждённым адресом"),
            "{unused}"
        );
        // Неизвестное имя: про glob сказать нечего, ответ прежний.
        let unknown = run("НетТакой", Some("CommonModules/А/**")).await;
        assert_eq!(unknown["found"], false, "{unknown}");
        assert!(unknown.get("callee_path_found").is_none(), "{unknown}");
        // Без фильтра полей нет.
        let plain = run("НетТакой", None).await;
        assert!(plain.get("callee_path_found").is_none(), "{plain}");
    }

    /// Вызовы через имя модуля и вызовы с адресом в графе, без отбора по файлу.
    struct EveryCaller;

    impl crate::extension::LanguageProcessor for EveryCaller {
        fn name(&self) -> &str {
            "bsl"
        }

        fn qualified_callers(
            &self,
            storage: &Storage,
            name: &str,
        ) -> Vec<crate::storage::models::CallRecord> {
            storage.get_callers(&format!("М.{name}"), None).unwrap()
        }

        fn resolved_callers(
            &self,
            storage: &Storage,
            name: &str,
            _accept_path: &dyn Fn(&str) -> bool,
        ) -> anyhow::Result<Vec<crate::storage::models::CallRecord>> {
            Ok(self.qualified_callers(storage, name))
        }
    }

    /// `path_glob` отбирает вызывающих в любом виде вызова: по имени, через модуль и с
    /// адресом определения.
    #[tokio::test]
    async fn get_callers_filters_every_kind_of_call_by_path() {
        let mut entry = call_graph_repo(
            "INSERT INTO files (id, path, content_hash, language) VALUES
                (1, 'base/М.bsl', '', 'bsl'), (2, 'base/А.bsl', '', 'bsl'),
                (3, 'ext/Б.bsl', '', 'bsl');
             INSERT INTO functions (file_id, name) VALUES (1, 'Цель');
             INSERT INTO calls (file_id, caller, callee, line) VALUES
                (2, 'П', 'Цель', 1), (3, 'П', 'Цель', 1),
                (2, 'П', 'М.Цель', 2), (3, 'П', 'М.Цель', 2);",
            "bsl",
        );
        entry.processor = Some(std::sync::Arc::new(EveryCaller));
        for (path, callee_path, lines) in [
            (None, None, [1, 1, 2, 2].as_slice()),
            (Some("ext/**"), None, &[1, 2]),
            (None, Some("base/М.bsl"), &[2, 2]),
            (Some("ext/**"), Some("base/М.bsl"), &[2]),
        ] {
            let params = serde_json::from_value(serde_json::json!({
                "repo": "default", "function_name": "Цель",
                "path_glob": path, "callee_path_glob": callee_path,
            }));
            let raw = get_callers_ready(&entry, params.unwrap()).await;
            let answer: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let rows = answer["result"].as_array().unwrap();
            let shown: Vec<_> = rows.iter().map(|r| r["line"].as_i64().unwrap()).collect();
            assert_eq!(shown, lines, "{answer}");
            let foreign = rows.iter().any(|r| r["path"] != "ext/Б.bsl");
            assert_eq!(foreign, path.is_none(), "{answer}");
        }
    }

    /// Граф привязал `ПродолжитьВызов` и обычный вызов через переменную.
    struct ProceedBound;

    impl crate::extension::LanguageProcessor for ProceedBound {
        fn name(&self) -> &str {
            "bsl"
        }

        fn bound_callees(
            &self,
            _storage: &Storage,
            _caller_path: &str,
            caller: &str,
        ) -> crate::storage::BoundCallees {
            let mut out = crate::storage::BoundCallees::default();
            if ["Расш_Цель", "Вторая"].contains(&caller) {
                for callee in ["продолжитьвызов", "Перем.Цель"] {
                    out.insert(callee.to_string(), None, "base/М.bsl", "Цель");
                }
            }
            out
        }
    }

    /// #152: строка `ПродолжитьВызов` с адресом называет исходный метод, а его
    /// файл входит в зависимости ответа. Без адреса строка прежняя.
    #[tokio::test]
    async fn get_callees_names_the_proceed_call_target() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn()
            .execute_batch(
                "INSERT INTO files (id, path, content_hash, language) VALUES
                    (1, 'base/М.bsl', '', 'bsl'), (2, 'ext/М.bsl', '', 'bsl');
                 INSERT INTO functions (file_id, name, line_start) VALUES
                    (1, 'Цель', 7), (2, 'Расш_Цель', 2), (2, 'Обычная', 9),
                    (2, 'Вторая', 12);
                 INSERT INTO calls (file_id, caller, callee, line) VALUES
                    (2, 'Расш_Цель', 'продолжитьвызов', 3),
                    (2, 'Расш_Цель', 'Перем.Цель', 4),
                    (2, 'Обычная', 'продолжитьвызов', 10),
                    (2, 'Вторая', 'продолжитьвызов', 13);",
            )
            .unwrap();
        let entry = crate::mcp::RepoEntry {
            processor: Some(std::sync::Arc::new(ProceedBound)),
            storage: Some(StoragePool::single(storage)),
            ..variables_repo(&[])
        };
        let run = |name: &str| {
            let (entry, name) = (&entry, name.to_string());
            async move {
                let raw = get_callees_ready(entry, name, None, None.into(), None).await;
                serde_json::from_str::<serde_json::Value>(&raw).unwrap()
            }
        };
        let answer = run("Расш_Цель").await;
        let rows = answer["result"].as_array().unwrap();
        let row = |callee: &str| rows.iter().find(|r| r["callee"] == callee).unwrap();
        let proceed = row("продолжитьвызов");
        assert_eq!(proceed["override_target"], "Цель", "{answer}");
        assert_eq!(proceed["callee_path"], "base/М.bsl", "{answer}");
        assert_eq!(proceed["callee_line"], 7, "{answer}");
        let plain = row("Перем.Цель");
        assert_eq!(plain["callee_path"], "base/М.bsl", "{answer}");
        assert!(plain.get("override_target").is_none(), "{answer}");
        assert!(
            answer["_meta"]["dependent_files"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("base/М.bsl")),
            "{answer}"
        );

        let outside = run("Обычная").await;
        let row = &outside["result"][0];
        assert_eq!(row["callee"], "продолжитьвызов", "{outside}");
        for field in ["callee_path", "callee_line", "override_target"] {
            assert!(row.get(field).is_none(), "{field}: {outside}");
        }

        // `find_path` проходит через тот же адрес.
        for (from, found) in [("Вторая", true), ("Обычная", false)] {
            let raw = find_path_ready(&entry, from.into(), "Цель".into(), None, None).await;
            let path: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(path["result"]["found"], found, "{from}: {path}");
        }
    }

    /// Вызовы для [`get_call_tree_keeps_namesakes_apart`]: файл, вызывающая,
    /// вызов как записан, файл определения (пусто — граф вызов не привязал).
    const NAMESAKE_CALLS: [(&str, &str, &str, &str); 21] = [
        ("Start", "Main", "Goods.Fill", "Goods"),
        ("Goods", "Fill", "Prices.Load", "Prices"),
        ("Goods", "Fill", "Fill", "Goods"),
        ("Prices", "Load", "PricesEnd", "Prices"),
        ("Prices", "Load", "Foreign.Fill", "Foreign"),
        ("Prices", "PricesEnd", "Notify", ""),
        ("Foreign", "Fill", "Step", "Foreign"),
        ("Foreign", "Step", "Start.Main", "Start"),
        ("Global", "Notify", "Done", "Global"),
        ("Auto", "Dynamic", "Load", ""),
        ("Namesake", "Fill", "Wrong", "Namesake"),
        ("Namesake", "Load", "Wrong", "Namesake"),
        ("OtherStart", "Run", "Namesake.Fill", "Namesake"),
        ("OtherStart", "RunLoad", "Namesake.Load", "Namesake"),
        ("Pair", "Both", "Goods.Check", "Goods"),
        ("Pair", "Both", "Prices.Check", "Prices"),
        ("Pair", "OnlyGoods", "Goods.Check", "Goods"),
        ("Goods", "Check", "StepGoods", "Goods"),
        ("Goods", "Check", "Shared.End", "Shared"),
        ("Prices", "Check", "StepPrices", "Prices"),
        ("Prices", "Check", "Shared.End", "Shared"),
    ];

    struct NamesakeGraph;

    impl crate::extension::LanguageProcessor for NamesakeGraph {
        fn name(&self) -> &str {
            "bsl"
        }

        fn qualified_callers(&self, storage: &Storage, name: &str) -> Vec<CallRecord> {
            NAMESAKE_CALLS
                .iter()
                .filter(|call| call.2.ends_with(&format!(".{name}")))
                .flat_map(|call| storage.get_callers(call.2, None).unwrap())
                .collect()
        }

        fn callers_of_definition(
            &self,
            storage: &Storage,
            name: &str,
            path: &str,
        ) -> Vec<CallRecord> {
            NAMESAKE_CALLS
                .iter()
                .filter(|call| call.3 == path && call.2.rsplit('.').next() == Some(name))
                .flat_map(|call| storage.get_callers(call.2, None).unwrap())
                .collect()
        }

        fn bound_callees(
            &self,
            _storage: &Storage,
            caller_path: &str,
            caller: &str,
        ) -> crate::storage::BoundCallees {
            let mut out = crate::storage::BoundCallees::default();
            for call in NAMESAKE_CALLS
                .iter()
                .filter(|call| call.0 == caller_path && call.1 == caller && !call.3.is_empty())
            {
                let name = call.2.rsplit('.').next().unwrap();
                out.insert(call.2.to_string(), None, call.3, name);
            }
            out
        }
    }

    struct Handlers;

    impl crate::extension::LanguageProcessor for Handlers {
        fn name(&self) -> &str {
            "bsl"
        }

        fn declarative_callers(&self, _storage: &Storage, name: &str) -> Vec<serde_json::Value> {
            let event = serde_json::json!({
                "caller": "Форма: OnOpen", "kind": "form_event", "callee": name, "path": "a.xml"
            });
            Vec::from_iter((name == "ПриОткрытии").then_some(event))
        }

        fn registered_callers(&self, _storage: &Storage, name: &str) -> Vec<serde_json::Value> {
            vec![serde_json::json!({
                "caller": "Открыть", "kind": "callback_registration", "callee": name, "line": 7, "path": "a.bsl"
            })]
        }
    }

    /// Обработчик, имя которого код передал платформе, — запись `get_callers` на языке
    /// 1С: не ребро дерева и не «запись в описании объекта».
    #[tokio::test]
    async fn callback_registration_is_bsl_and_not_an_edge() {
        let entry = crate::mcp::RepoEntry {
            processor: Some(std::sync::Arc::new(Handlers)),
            ..variables_repo(&[])
        };
        let kinds = |language: Option<&str>| {
            let params = serde_json::json!({"repo": "r", "function_name": "ПриОткрытии", "language": language});
            let params = serde_json::from_value(params).unwrap();
            let entry = &entry;
            async move {
                let raw = get_callers_ready(entry, params).await;
                let answer: serde_json::Value = serde_json::from_str(&raw).unwrap();
                let rows = answer["result"].as_array().unwrap().clone();
                rows.iter()
                    .map(|r| r["kind"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };
        let both = ["form_event", "callback_registration"];
        assert_eq!(kinds(None).await, both);
        assert_eq!(kinds(Some("bsl")).await, both);
        assert_eq!(kinds(Some("xml_1c")).await, ["form_event"]);

        let storage = Storage::open_in_memory().unwrap();
        let edges = declarative_call_records(&entry, &storage, "ПриОткрытии", None);
        let callers: Vec<&str> = edges.iter().map(|e| e.caller.as_str()).collect();
        assert_eq!(callers, ["Форма: OnOpen"]);

        let hint = |name| declarative_binding_hint(&entry, &storage, name).unwrap();
        assert!(hint("ПослеВопроса").contains("ОписаниеОповещения"));
        assert!(hint("ПриОткрытии").contains("в описании"));
    }

    /// Пропавшие файлы отмечаются все, сколько бы путей ни было в ответе.
    #[test]
    fn every_missing_file_is_marked() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("есть.bsl"), "").unwrap();
        let entry = crate::mcp::RepoEntry {
            root_path: Some(root.path().to_path_buf()),
            ..variables_repo(&[])
        };
        let mut paths: Vec<String> = (0..150).map(|i| format!("нет{i}.bsl")).collect();
        paths.push("есть.bsl".into());
        let mut answer = serde_json::Map::new();
        annotate_missing(&mut answer, &entry, &paths);
        let notes = answer["file_annotations"].as_object().unwrap();
        assert_eq!(notes.len(), 150);
        assert_eq!(notes["нет149.bsl"]["missing_on_disk"], true);
    }

    fn namesake_repo() -> crate::mcp::RepoEntry {
        let storage = Storage::open_in_memory().unwrap();
        for (path, caller, callee, target) in &NAMESAKE_CALLS {
            let conn = storage.conn();
            for file in [path, target].into_iter().filter(|f| !f.is_empty()) {
                conn.execute(
                    "INSERT OR IGNORE INTO files (path, content_hash, language) VALUES (?1, '', 'bsl')",
                    [file],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO calls (file_id, caller, callee, line)
                 VALUES ((SELECT id FROM files WHERE path = ?1), ?2, ?3, 1)",
                rusqlite::params![path, caller, callee],
            )
            .unwrap();
        }
        crate::mcp::RepoEntry {
            processor: Some(std::sync::Arc::new(NamesakeGraph)),
            storage: Some(StoragePool::single(storage)),
            ..variables_repo(&[])
        }
    }

    /// #151: одноимённые процедуры разных модулей — разные узлы дерева. Чужие
    /// вызовы в него не попадают, законный вызов тёзки остаётся, вызов без адреса
    /// остаётся листом, рекурсия не разворачивается.
    #[tokio::test]
    async fn get_call_tree_keeps_namesakes_apart() {
        let entry = namesake_repo();
        let run = |root: &str, direction: &str, depth: i64| {
            let options = CallTreeOptions {
                offset: 0,
                root: root.to_string(),
                direction: Some(direction.to_string()),
                max_depth: Some(depth),
                max_nodes: None,
                language: None,
                max_response_bytes: None,
            };
            let entry = &entry;
            async move {
                let raw = get_call_tree_ready(entry, options, "default").await;
                let answer: serde_json::Value = serde_json::from_str(&raw).unwrap();
                let edges: Vec<String> = answer["result"]["edges"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| {
                        let text = |key: &str| e[key].as_str().unwrap().to_string();
                        let (path, caller, callee) = (text("path"), text("caller"), text("callee"));
                        let target = e.get("callee_path").and_then(|v| v.as_str());
                        let target = target.map(|p| format!(" @{p}")).unwrap_or_default();
                        format!("{} {path}: {caller} -> {callee}{target}", e["depth"])
                    })
                    .collect();
                (edges, answer)
            }
        };

        let (down, answer) = run("Main", "callees", 6).await;
        assert_eq!(
            down,
            [
                "1 Start: Main -> Fill @Goods",
                "2 Goods: Fill -> Fill",
                "2 Goods: Fill -> Load @Prices",
                "3 Prices: Load -> Fill @Foreign",
                "3 Prices: Load -> PricesEnd",
                "4 Foreign: Fill -> Step",
                "4 Prices: PricesEnd -> Notify",
                "5 Foreign: Step -> Main @Start",
            ]
        );
        // Main → Fill (Goods) → Load → Fill (Foreign): вложенное дерево тоже
        // не принимает второй Fill за повтор первого.
        let namesake = &answer["result"]["tree"]["children"][0]["children"][1]["children"][0];
        assert_eq!(namesake["name"], "Fill", "{answer}");
        assert_eq!(namesake["children"][0]["name"], "Step", "{answer}");

        let (up, _) = run("PricesEnd", "callers", 3).await;
        assert_eq!(
            up,
            [
                "1 Prices: Load -> PricesEnd",
                "2 Goods: Fill -> Load @Prices",
                "3 Goods: Fill -> Fill",
                "3 Start: Main -> Fill @Goods",
            ]
        );

        // Два тёзки одного уровня, оба вызова в одной строке: у каждого узла
        // только свои дети, а рёбра различаются файлом определения.
        let branches = |answer: &serde_json::Value| -> Vec<(String, Vec<String>)> {
            let name = |node: &serde_json::Value| node["name"].as_str().unwrap().to_string();
            let children = |node: &serde_json::Value| node["children"].as_array().unwrap().clone();
            children(&answer["result"]["tree"])
                .iter()
                .map(|node| (name(node), children(node).iter().map(name).collect()))
                .collect()
        };
        let branch = |kids: [&str; 2]| ("Check".to_string(), kids.map(String::from).to_vec());

        let (down, answer) = run("Both", "callees", 2).await;
        assert_eq!(
            down,
            [
                "1 Pair: Both -> Check @Goods",
                "1 Pair: Both -> Check @Prices",
                "2 Goods: Check -> End @Shared",
                "2 Prices: Check -> End @Shared",
                "2 Goods: Check -> StepGoods",
                "2 Prices: Check -> StepPrices",
            ]
        );
        assert_eq!(
            branches(&answer),
            [branch(["End", "StepGoods"]), branch(["End", "StepPrices"])],
            "{answer}"
        );

        let (up, answer) = run("End", "callers", 2).await;
        assert_eq!(
            up,
            [
                "1 Goods: Check -> End @Shared",
                "1 Prices: Check -> End @Shared",
                "2 Pair: Both -> Check @Goods",
                "2 Pair: Both -> Check @Prices",
                "2 Pair: OnlyGoods -> Check @Goods",
            ]
        );
        assert_eq!(
            branches(&answer),
            [
                branch(["Both", "OnlyGoods"]),
                ("Check".to_string(), vec!["Both".to_string()])
            ],
            "{answer}"
        );
    }

    /// #177: у 1С путь есть ровно тогда, когда цель встречается в дереве вызовов.
    #[tokio::test]
    async fn find_path_agrees_with_call_tree() {
        let entry = namesake_repo();
        let storage = entry.storage_pool().get().await.unwrap();
        let defined: std::collections::BTreeSet<(&str, &str)> = NAMESAKE_CALLS
            .iter()
            .flat_map(|call| {
                [
                    (call.0, call.1),
                    (call.3, call.2.rsplit('.').next().unwrap()),
                ]
            })
            .filter(|(path, _)| !path.is_empty())
            .collect();
        for (path, name) in defined {
            let sql =
                "INSERT INTO functions (file_id, name) SELECT id, ?2 FROM files WHERE path = ?1";
            storage.conn().execute(sql, [path, name]).unwrap();
        }
        drop(storage);
        let names: std::collections::BTreeSet<&str> = NAMESAKE_CALLS
            .iter()
            .flat_map(|call| [call.1, call.2.rsplit('.').next().unwrap()])
            .collect();
        let mut found = 0;
        for from in &names {
            let options = CallTreeOptions {
                offset: 0,
                root: from.to_string(),
                direction: None,
                max_depth: Some(8),
                max_nodes: None,
                language: None,
                max_response_bytes: None,
            };
            let raw = get_call_tree_ready(&entry, options, "default").await;
            let tree: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let edges = tree["result"]["edges"].as_array().unwrap();
            for to in names.iter().filter(|to| *to != from) {
                let answer = path_between(&entry, from, to).await;
                let expected = edges.iter().any(|e| e["callee"] == **to);
                assert_eq!(answer["found"], expected, "{from} -> {to}: {answer}");
                found += usize::from(expected);
            }
        }
        assert!(found > 20, "{found}");
        // Main вызывает Fill из Goods, а Wrong — Fill из Namesake.
        let glued = path_between(&entry, "Main", "Wrong").await;
        assert_eq!(glued["found"], false, "{glued}");
    }

    #[tokio::test]
    async fn search_hints_distinguish_empty_index_from_empty_results() {
        let empty = variables_repo(&[]);
        let empty = empty.storage_pool().get().await.unwrap();
        let full = variables_repo(&[("src/Module.bsl", "bsl", "Control")]);
        let full = full.storage_pool().get().await.unwrap();
        let glob = "**/missing/**";
        assert_eq!(listed_value(&empty, glob, 3)["hint"], HINT_EMPTY_INDEX);
        assert_eq!(listed_value(&full, glob, 3)["hint"], HINT_LIST_FILES_EMPTY);
        assert!(grep_body_selects_no_files(&empty, Some(glob), None));
        assert_eq!(
            grep_body_no_matches_hint(&empty, Some("bsl"), true, false),
            HINT_EMPTY_INDEX
        );

        for (glob, language, selected) in [
            (Some("**/missing/**"), None, false),
            (None, Some("rust"), false),
            (Some("**/*.bsl"), Some("bsl"), true),
        ] {
            let no_files_selected = grep_body_selects_no_files(&full, glob, language);
            assert_eq!(no_files_selected, !selected);
            let hint = grep_body_no_matches_hint(&full, Some("bsl"), no_files_selected, true);
            assert_eq!(hint.starts_with("Фильтры path_glob/language"), !selected);
            assert_eq!(hint.ends_with(HINT_COMPOSITE_NAME), selected);
        }
    }

    #[tokio::test]
    async fn lookup_hints_distinguish_empty_index_from_empty_results() {
        let empty = variables_repo(&[]);
        let full = variables_repo(&[("src/Module.bsl", "bsl", "Control")]);
        let missing = "Missing";
        let path = "missing.bsl";
        for (entry, is_empty) in [(&empty, true), (&full, false)] {
            let storage = entry.storage_pool().get().await.unwrap();
            for base_hint in [HINT_SEARCH_EMPTY, HINT_SEARCH_TEXT_EMPTY] {
                let extra = search_extra(&storage, base_hint, false, 0, 20, 0).unwrap();
                assert_eq!(extra["hint"] == HINT_EMPTY_INDEX, is_empty);
            }
            let replies = [
                get_function_with(
                    &storage,
                    Path::new("."),
                    missing.into(),
                    None,
                    None,
                    true,
                    None,
                ),
                get_file_summary_with(&storage, path),
                stat_file_with(&storage, path),
                find_symbol_with(entry, storage, missing.into(), None, None),
            ];
            for result in replies {
                let value: serde_json::Value = serde_json::from_str(&result).unwrap();
                assert_eq!(value["hint"] == HINT_EMPTY_INDEX, is_empty, "{value}");
            }
        }
    }

    /// Пути файлов найденных переменных, по алфавиту.
    async fn variable_paths(
        entry: &crate::mcp::RepoEntry,
        name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Vec<String> {
        record_paths(entry, "variables", name, language, path_glob).await
    }

    /// Пути файлов из записей раздела ответа (`variables`, `imports`), по алфавиту.
    async fn record_paths(
        entry: &crate::mcp::RepoEntry,
        section: &str,
        name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Vec<String> {
        let storage = entry.storage_pool().get().await.unwrap();
        let answer: serde_json::Value = serde_json::from_str(&find_symbol_with(
            entry,
            storage,
            name.to_string(),
            language.map(String::from),
            path_glob.map(String::from),
        ))
        .unwrap();
        let mut paths: Vec<String> = answer["result"][section]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["path"].as_str().unwrap_or("<нет пути>").to_string())
            .collect();
        paths.sort();
        paths
    }

    /// Одноимённые переменные разных модулей различимы только по файлу: без
    /// пути записи `{line, name, value}` совпадают, и отбор по `path_glob`
    /// нечем проверить.
    #[tokio::test]
    async fn find_symbol_отдаёт_путь_файла_переменной() {
        let entry = variables_repo(&[
            ("CommonModules/А/Ext/Module.bsl", "bsl", "КэшЗначений"),
            ("CommonModules/Б/Ext/Module.bsl", "bsl", "КэшЗначений"),
        ]);
        assert_eq!(
            variable_paths(&entry, "КэшЗначений", None, None).await,
            [
                "CommonModules/А/Ext/Module.bsl",
                "CommonModules/Б/Ext/Module.bsl"
            ]
        );
        assert_eq!(
            variable_paths(&entry, "КэшЗначений", None, Some("CommonModules/Б/**")).await,
            ["CommonModules/Б/Ext/Module.bsl"]
        );
    }

    /// Запись импорта получает путь файла так же, как запись переменной.
    #[tokio::test]
    async fn find_symbol_отдаёт_путь_файла_импорта() {
        let entry = variables_repo(&[
            ("tools/cache.py", "python", "cache"),
            ("tools/store.py", "python", "store"),
        ]);
        {
            let storage = entry.storage_pool().get().await.unwrap();
            for path in ["tools/cache.py", "tools/store.py"] {
                let file_id = storage
                    .conn()
                    .query_row("SELECT id FROM files WHERE path = ?1", [path], |row| {
                        row.get(0)
                    })
                    .unwrap();
                storage
                    .insert_imports(&[crate::storage::models::ImportRecord {
                        id: None,
                        file_id,
                        module: Some("collections".to_string()),
                        name: Some("OrderedDict".to_string()),
                        alias: None,
                        line: 1,
                        kind: "from".to_string(),
                    }])
                    .unwrap();
            }
        }
        assert_eq!(
            record_paths(&entry, "imports", "OrderedDict", None, None).await,
            ["tools/cache.py", "tools/store.py"]
        );
        assert_eq!(
            record_paths(&entry, "imports", "OrderedDict", None, Some("**/store.py")).await,
            ["tools/store.py"]
        );
    }

    /// #232: строка называет файл, а путь принимается и сам по себе, и вместе с модулем.
    #[tokio::test]
    async fn get_imports_names_the_file_and_takes_a_path() {
        let entry = variables_repo(&[
            ("api/reader.py", "python", "reader"),
            ("web/writer.py", "python", "writer"),
        ]);
        let mut ids = Vec::new();
        {
            let storage = entry.storage_pool().get().await.unwrap();
            for path in ["api/reader.py", "web/writer.py"] {
                let file_id = storage.file_id_by_user_path(path).unwrap().unwrap();
                ids.push(file_id);
                for (line, module) in [(1, "json"), (2, "os")] {
                    storage
                        .insert_imports(&[crate::storage::models::ImportRecord {
                            id: None,
                            file_id,
                            module: Some(module.to_string()),
                            name: None,
                            alias: None,
                            line,
                            kind: "import".to_string(),
                        }])
                        .unwrap();
                }
            }
        }
        let storage = entry.storage_pool().get().await.unwrap();
        let ask = |id: Option<i64>, path: Option<&str>, module: Option<&str>, window: Window| {
            let answer = get_imports_with(&storage, id, path, module, None, window);
            serde_json::from_str::<serde_json::Value>(&answer).unwrap()
        };
        let rows = |answer: &serde_json::Value| -> Vec<(String, String)> {
            let field = |row: &serde_json::Value, key: &str| row[key].as_str().unwrap().to_string();
            answer["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (field(row, "file_path"), field(row, "module")))
                .collect()
        };
        let row = |path: &str, module: &str| (path.to_string(), module.to_string());
        let all = Window::new(None, None);

        let who = ask(None, None, Some("json"), all);
        assert_eq!(
            rows(&who),
            [row("api/reader.py", "json"), row("web/writer.py", "json")]
        );
        let writer = [row("web/writer.py", "json"), row("web/writer.py", "os")];
        for path in ["web/writer.py", "./web/writer.py", "web\\writer.py"] {
            assert_eq!(rows(&ask(None, Some(path), None, all)), writer, "{path}");
        }
        // Прежний вызов по номеру файла отвечает так же, в том числе вместе с module.
        assert_eq!(rows(&ask(Some(ids[1]), None, None, all)), writer);
        assert_eq!(rows(&ask(Some(ids[1]), None, Some("os"), all)), writer);
        assert_eq!(
            rows(&ask(None, Some("api/reader.py"), Some("os"), all)),
            [row("api/reader.py", "os")]
        );
        let next = ask(None, None, Some("json"), Window::new(Some(1), Some(1)));
        assert_eq!(rows(&next), [row("web/writer.py", "json")]);
        let missing = ask(None, Some("api/none.py"), None, all);
        assert!(missing["error"].as_str().unwrap().contains("api/none.py"));
        assert!(ask(None, None, None, all)["error"]
            .as_str()
            .unwrap()
            .contains("path"));
    }

    /// Объект конфигурации описан в XML и находится в любом регистре (#234). Класс
    /// другого языка сравнивается точно, `language = "bsl"` оставляет только модули.
    #[tokio::test]
    async fn find_symbol_finds_configuration_objects_in_any_case() {
        let entry = variables_repo(&[
            ("Roles/Ч.xml", "xml_1c", "а"),
            ("web/r.js", "javascript", "б"),
        ]);
        let pool = entry.storage_pool();
        let storage = pool.get().await.unwrap();
        storage
            .conn()
            .execute_batch(
                "INSERT INTO classes (file_id, name, line_start, line_end, body)
                 SELECT id, 'ЧтениеЗаказов', 1, 2, '' FROM files",
            )
            .unwrap();
        drop(storage);
        for (name, language, count) in [
            ("ЧтениеЗаказов", None, 2),
            ("чтениезаказов", None, 1),
            ("чтениезаказов", Some("bsl".to_string()), 0),
        ] {
            let storage = pool.get().await.unwrap();
            let text = find_symbol_with(&entry, storage, name.to_string(), language, None);
            let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
            let classes = answer["result"]["classes"].as_array().map_or(0, Vec::len);
            assert_eq!(classes, count, "{name}: {answer}");
        }
    }

    /// Имена 1С не различают регистр, и подсказка пустого ответа это обещает:
    /// переменная находится в другом написании в модуле и в метаданных выгрузки.
    /// Файлы других языков сравниваются точно, а `language = "bsl"` оставляет
    /// из запасного поиска только модули. Предел многорепозиторного поиска
    /// действует и на найденное запасным поиском.
    #[tokio::test]
    async fn find_symbol_находит_переменную_1с_в_другом_регистре() {
        use crate::storage::search_support::{search_scope, SearchBudget};
        let entry = variables_repo(&[
            ("Catalogs/В.xml", "xml_1c", "КЭШЗНАЧЕНИЙ"),
            ("Catalogs/В/Ext/ObjectModule.bsl", "bsl", "кэшЗначений"),
            ("CommonModules/А/Ext/Module.bsl", "bsl", "КэшЗначений"),
            ("tools/cache.py", "python", "кэшзначений"),
        ]);
        assert_eq!(
            variable_paths(&entry, "КэшЗначений", None, None).await,
            [
                "Catalogs/В.xml",
                "Catalogs/В/Ext/ObjectModule.bsl",
                "CommonModules/А/Ext/Module.bsl"
            ]
        );
        assert_eq!(
            variable_paths(&entry, "КэшЗначений", Some("bsl"), None).await,
            [
                "Catalogs/В/Ext/ObjectModule.bsl",
                "CommonModules/А/Ext/Module.bsl"
            ]
        );
        let (bounded, _) = search_scope(
            SearchBudget::multi_repo(),
            Duration::from_secs(30),
            2,
            variable_paths(&entry, "КЭШзначений", None, None),
        )
        .await;
        assert_eq!(bounded.len(), 2, "предел поиска: {bounded:?}");
    }
}

#[cfg(test)]
mod call_graph_and_override_tests {
    use super::*;
    use crate::storage::models::{FileRecord, FunctionRecord};
    use crate::storage::Storage;

    fn storage_with(functions: &[(&str, &str, &str)]) -> Storage {
        let storage = Storage::open_in_memory().unwrap();
        for (path, language, name) in functions {
            let file_id = storage
                .upsert_file(&FileRecord {
                    id: None,
                    path: (*path).to_string(),
                    content_hash: (*path).to_string(),
                    language: (*language).to_string(),
                    lines_total: 3,
                    indexed_at: "2026-12-01".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap();
            storage
                .insert_functions(&[FunctionRecord {
                    file_id,
                    name: (*name).to_string(),
                    line_start: 1,
                    line_end: 3,
                    body: format!("Процедура {name}()\nКонецПроцедуры"),
                    node_hash: (*name).to_string(),
                    ..Default::default()
                }])
                .unwrap();
        }
        storage
    }

    #[test]
    fn health_carries_the_serve_config_warning_only_when_set() {
        let brief = serde_json::json!({"mcp": {"status": "ok"}, "daemon": {}});
        assert_eq!(with_config_warning(brief.clone(), None), brief);
        let warned = with_config_warning(brief, Some("w"));
        assert_eq!(warned["mcp"]["config_warning"], "w");
        assert_eq!(warned["mcp"]["status"], "ok");
        let no_mcp = serde_json::json!({"error": "x"});
        assert_eq!(with_config_warning(no_mcp.clone(), Some("w")), no_mcp);
    }

    #[test]
    fn empty_call_graph_reports_whether_the_name_is_defined() {
        let storage = storage_with(&[
            ("base/Module.bsl", "bsl", "БезВызовов"),
            ("src/lib.py", "python", "plain_name"),
        ]);
        let hint = "исходная подсказка";
        let missing = empty_call_graph_extra(&storage, "НетТакойПроцедуры", true, hint);
        assert_eq!(missing["found"], false);
        assert_ne!(missing["hint"], hint);
        let known = empty_call_graph_extra(&storage, "БезВызовов", true, hint);
        assert_eq!(known["found"], true);
        assert_eq!(
            known["hint"], hint,
            "фильтр пути и прежняя подсказка сохраняются"
        );
        // BSL не различает регистр, как find_symbol; другие языки различают.
        assert_eq!(
            empty_call_graph_extra(&storage, "безвызовов", true, hint)["found"],
            true
        );
        assert_eq!(
            empty_call_graph_extra(&storage, "PLAIN_NAME", true, hint)["found"],
            false
        );
        assert_eq!(
            empty_call_graph_extra(&storage, "безвызовов", false, hint)["found"],
            false
        );
        // Квалифицированное написание вызова в индексе определений не ищется.
        let qualified = empty_call_graph_extra(&storage, "Модуль.БезВызовов", true, hint);
        assert!(qualified.get("found").is_none());
        assert_eq!(qualified["hint"], hint);
    }

    struct Overrides(usize);

    impl crate::extension::LanguageProcessor for Overrides {
        fn name(&self) -> &str {
            "bsl"
        }

        fn function_overrides(
            &self,
            _storage: &Storage,
            _name: &str,
            path: &str,
        ) -> Vec<serde_json::Value> {
            if path != "base/A/Module.bsl" {
                return Vec::new();
            }
            (0..self.0)
                .map(|i| {
                    serde_json::json!({
                        "name": format!("Расш_{i}"),
                        "override_type": "Вместо",
                        "path": format!("ext/E{i}/A/Module.bsl"),
                        "line_start": i + 1,
                    })
                })
                .collect()
        }
    }

    fn records(
        storage: &Storage,
        processor: Option<&dyn crate::extension::LanguageProcessor>,
    ) -> Vec<serde_json::Value> {
        let reply = get_function_with(
            storage,
            Path::new("."),
            "Цель".into(),
            None,
            None,
            true,
            processor,
        );
        let value: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let list = value.get("result").unwrap_or(&value);
        let mut list = list.as_array().unwrap().clone();
        list.sort_by_key(|r| r["path"].as_str().unwrap_or_default().to_string());
        list
    }

    /// #138: неполный разбор модуля виден в get_file_summary и get_function,
    /// потерянная процедура не выдаётся за отсутствующую, исправление файла
    /// снимает признак, база без таблицы признаков отвечает как прежде.
    #[test]
    fn incomplete_parse_is_reported_and_cleared() {
        use crate::indexer::{CodeWriteParams, ContentInput, Indexer};
        use crate::parser::LanguageParser;
        let module = |handler: &str| {
            format!(
                "Процедура Первая()\n\tА();\nКонецПроцедуры\n\nПроцедура Вторая()\n\tПопытка\n\t\tБ();\n\
                 {handler}\tКонецПопытки;\nКонецПроцедуры\n\nПроцедура Третья()\n\tВ();\nКонецПроцедуры\n\n\
                 Функция Четвёртая() Экспорт\n\tВозврат 1;\nКонецФункции\n"
            )
        };
        let path = "base/CommonModules/Пример/Ext/Module.bsl";
        let mut storage = Storage::open_in_memory().unwrap();
        let write = |storage: &mut Storage, source: &str, skip_delete: bool| {
            let parsed = crate::parser::bsl::BslParser::new()
                .parse(source, path)
                .unwrap();
            Indexer::new(storage)
                .write_code_to_db(CodeWriteParams {
                    rel_path: path,
                    content_hash: &crate::parser::types::sha256_hex(source),
                    language: "bsl",
                    lines_total: parsed.lines_total,
                    parse_result: &parsed,
                    skip_delete,
                    mtime: None,
                    file_size: None,
                    text_for_fts: None,
                    content: ContentInput::None,
                    marks: Default::default(),
                })
                .unwrap();
            parsed
        };
        let json = |reply: String| -> serde_json::Value { serde_json::from_str(&reply).unwrap() };
        let function = |storage: &Storage, name: &str| {
            json(get_function_with(
                storage,
                Path::new("."),
                name.into(),
                None,
                None,
                true,
                None,
            ))
        };

        let broken = write(&mut storage, &module(""), true);
        let lost = broken.incomplete.clone().expect("признак разбора");
        let kept = broken.functions[0].name.clone();
        let summary = json(get_file_summary_with(&storage, path));
        let summary = summary.get("result").unwrap_or(&summary);
        assert_eq!(
            summary["parse_incomplete"]["missing"],
            serde_json::json!(lost.missing)
        );
        let found = function(&storage, &kept);
        let found = found.get("result").unwrap_or(&found);
        assert_eq!(
            found[0]["parse_incomplete"]["missing"],
            serde_json::json!(lost.missing)
        );
        // Потерянная процедура: файл назван, а не «такой процедуры нет».
        let missing = function(&storage, &lost.missing[0].to_lowercase());
        assert_eq!(missing["hint"], HINT_GET_LOST, "{missing}");
        assert_eq!(missing["parse_incomplete"][0]["path"], path);

        // Исправленный файл снимает признак.
        let fixed = write(&mut storage, &module("\tИсключение\n\t\tВ();\n"), false);
        assert_eq!(fixed.functions.len(), 4);
        let summary = json(get_file_summary_with(&storage, path));
        let summary = summary.get("result").unwrap_or(&summary);
        assert!(summary.get("parse_incomplete").is_none(), "{summary}");
        let found = function(&storage, &lost.missing[0]);
        let found = found.get("result").unwrap_or(&found);
        assert!(found[0].get("parse_incomplete").is_none(), "{found}");

        // База прежней версии без таблицы признаков: ответы без ключа и ошибок.
        write(&mut storage, &module(""), false);
        storage
            .conn()
            .execute_batch("DROP TABLE file_parse_issues;")
            .unwrap();
        let summary = json(get_file_summary_with(&storage, path));
        let summary = summary.get("result").unwrap_or(&summary);
        assert!(summary.get("parse_incomplete").is_none() && summary.get("error").is_none());
        let found = function(&storage, &kept);
        let found = found.get("result").unwrap_or(&found);
        assert!(found[0].get("parse_incomplete").is_none(), "{found}");
        let missing = function(&storage, &lost.missing[0]);
        assert_eq!(missing["hint"], HINT_GET_EMPTY, "{missing}");
    }

    /// Регистр не различает только 1С: подсказка для других языков не обещает
    /// обратного, а get_function, который она называет, такое имя находит.
    #[test]
    fn find_symbol_empty_hint_says_that_case_matters_outside_bsl() {
        let hint = find_symbol_empty_hint(Some("python"));
        assert!(hint.contains("регистр важен"), "{hint}");
        assert!(!hint.contains("игнорируется"), "{hint}");
        assert!(find_symbol_empty_hint(Some("bsl")).contains("регистр игнорируется"));
        let storage = storage_with(&[("src/a.py", "python", "alpha_py")]);
        assert!(storage
            .find_symbol("ALPHA_PY", None)
            .unwrap()
            .functions
            .is_empty());
        let found = functions_by_name(&storage, "ALPHA_PY", false).unwrap();
        assert_eq!(found[0].name, "alpha_py");
    }

    #[test]
    fn get_function_lists_overrides_only_for_the_confirmed_module() {
        let storage = storage_with(&[
            ("base/A/Module.bsl", "bsl", "Цель"),
            ("base/B/Module.bsl", "bsl", "Цель"),
        ]);
        let plain = records(&storage, None);
        assert_eq!(plain.len(), 2);
        assert!(plain.iter().all(|r| r.get("extension_overrides").is_none()));

        let two = Overrides(2);
        let list = records(&storage, Some(&two));
        assert_eq!(list[0]["path"], "base/A/Module.bsl");
        assert_eq!(list[0]["extension_overrides"].as_array().unwrap().len(), 2);
        assert!(list[0].get("extension_overrides_truncated").is_none());
        assert!(
            list[1].get("extension_overrides").is_none(),
            "омоним из другого модуля"
        );

        let many = Overrides(EXTENSION_OVERRIDES_SHOWN + 1);
        let list = records(&storage, Some(&many));
        assert_eq!(
            list[0]["extension_overrides"].as_array().unwrap().len(),
            EXTENSION_OVERRIDES_SHOWN
        );
        assert_eq!(list[0]["extension_overrides_truncated"], true);
    }

    /// Имя в том виде, в каком его отдают `get_callees` (`Объект.Метод`) и
    /// `search_terms` (`путь::Метод`), находит метод нужного модуля.
    #[test]
    fn get_function_accepts_full_names_from_other_tools() {
        let a = "base/CommonModules/A/Ext/Module.bsl";
        let b = "base/CommonModules/B/Ext/Module.bsl";
        let manager = "base/Catalogs/Товары/Ext/ManagerModule.bsl";
        let object = "base/Catalogs/Товары/Ext/ObjectModule.bsl";
        let storage = storage_with(&[
            (a, "bsl", "Цель"),
            (b, "bsl", "ЦЕЛЬ"),
            (manager, "bsl", "Заполнить"),
            (object, "bsl", "Заполнить"),
            ("src/tools/lib.py", "python", "plain_name"),
        ]);
        let reply = |name: &str, glob: Option<&str>| -> serde_json::Value {
            let glob = glob.map(String::from);
            serde_json::from_str(&get_function_with(
                &storage,
                Path::new("."),
                name.into(),
                glob,
                None,
                true,
                None,
            ))
            .unwrap()
        };
        let paths = |name: &str, glob: Option<&str>| -> Vec<String> {
            let value = reply(name, glob);
            let list = value.get("result").unwrap_or(&value);
            let mut paths: Vec<_> = list
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["path"].as_str().unwrap().to_string())
                .collect();
            paths.sort();
            paths
        };

        assert_eq!(paths("Цель", None), [a, b], "короткое имя - как прежде");
        assert_eq!(paths("A.Цель", None), [a]);
        assert_eq!(
            paths("b.Цель", None),
            [b],
            "точное написание в A не мешает B"
        );
        assert_eq!(paths(&format!("{a}::Цель"), None), [a]);
        assert_eq!(paths(&format!("{b}::Цель"), None), [b]);
        for name in ["Товары.Заполнить", "Справочники.Товары.Заполнить"]
        {
            assert_eq!(paths(name, None), [manager, object], "{name}");
            assert_eq!(paths(name, Some("**/ManagerModule.bsl")), [manager]);
        }

        // Точка разбирается только для файлов 1С.
        for name in [
            "НетТакого.Цель",
            "base/CommonModules/C/Ext/Module.bsl::Цель",
            "A.НетТакого",
            "tools.plain_name",
        ] {
            assert!(paths(name, None).is_empty(), "{name}");
            assert_eq!(reply(name, None)["hint"], HINT_GET_EMPTY, "{name}");
        }
    }

    /// `language` отбирает определения, а пустой ответ из-за языка говорит, где имя есть (#210).
    #[test]
    fn get_function_filters_by_language() {
        let storage = storage_with(&[("a.py", "python", "load"), ("A.java", "java", "load")]);
        let reply = |language: Option<&str>| -> serde_json::Value {
            serde_json::from_str(&get_function_with(
                &storage,
                Path::new("."),
                "load".into(),
                None,
                language,
                false,
                None,
            ))
            .unwrap()
        };
        let paths = |value: &serde_json::Value| -> Vec<String> {
            let list = value.get("result").unwrap_or(value).as_array().unwrap();
            list.iter()
                .map(|r| r["path"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(paths(&reply(None)).len(), 2);
        assert_eq!(paths(&reply(Some("java"))), ["A.java"]);
        let other = reply(Some("rust"));
        assert!(paths(&other).is_empty());
        let hint = other["hint"].as_str().unwrap();
        assert!(
            hint.contains("a.py (python)") && hint.contains("A.java (java)"),
            "{hint}"
        );

        assert_eq!(storage.languages_without("java").unwrap(), None);
        assert_eq!(
            storage.languages_without("pyton").unwrap(),
            Some(vec!["java".to_string(), "python".to_string()])
        );
        assert_eq!(
            storage.resolve_user_path("./a.py").unwrap().as_deref(),
            Some("a.py")
        );
    }

    /// `Type::method` и `Class.method` других языков берутся из `qualified_name`,
    /// а не разбираются как путь.
    #[test]
    fn get_function_finds_qualified_names_of_other_languages() {
        let storage = storage_with(&[("src/a.rs", "rust", "new"), ("src/b.py", "python", "run")]);
        for (name, qualified) in [("new", "Storage::new"), ("run", "Worker.run")] {
            storage
                .conn()
                .execute(
                    "UPDATE functions SET qualified_name = ?2 WHERE name = ?1",
                    [name, qualified],
                )
                .unwrap();
        }
        let reply = |name: &str| -> serde_json::Value {
            serde_json::from_str(&get_function_with(
                &storage,
                Path::new("."),
                name.into(),
                None,
                None,
                false,
                None,
            ))
            .unwrap()
        };
        for (name, path) in [("Storage::new", "src/a.rs"), ("Worker.run", "src/b.py")] {
            let value = reply(name);
            let list = value.get("result").unwrap_or(&value);
            assert_eq!(list.as_array().unwrap().len(), 1, "{value}");
            assert_eq!(list[0]["path"], path);
        }
        for name in ["Other::new", "Other.run"] {
            assert_eq!(reply(name)["hint"], HINT_GET_EMPTY, "{name}");
        }
    }
}
